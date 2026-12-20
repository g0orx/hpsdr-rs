/*
    Frequency calibration -- measuring radio::FREQ_CORRECTION from a
    signal on a known frequency, as Thetis's Setup -> General ->
    Calibration -> Frequency Calibration (console.cs CalibrateFreq).
    REAL REQUEST (2026-12-20).

    Thetis tunes VFO A to the known frequency, averages 10 of its display
    FFTs, takes the strongest bin within +/-2.5 kHz of the middle, and
    sets the factor to 1 - offset / frequency. Here the main receiver's
    IQ is captured instead (SpectrumHandle::iq_capture), about a second
    of it, without retuning: the signal only has to be within the span.
    One long Hann-windowed FFT and interpolating the peak between bins
    measure it to a small fraction of a Hz, where a display bin is
    several Hz wide.

    The IQ's spectrum is that of q + j*i (see radio::IqSample's users:
    reading i + j*q mirrors it).
*/

use std::f64::consts::PI;

/// How far either side of where the known signal should be to look for
/// it, Hz -- Thetis's cal_range.
pub const SEARCH_HZ: f64 = 2_500.0;

/// The strongest bin in the search range has to be this far above the
/// range's median, dB, to count as the signal.
const MIN_SNR_DB: f64 = 15.0;

/// IQ the spectrum thread is asked to keep for a calibration: `skip`
/// samples are let go first (the receiver settling after the click), then
/// `samples` fills to `wanted`.
#[derive(Default)]
pub struct IqCapture {
    pub skip: usize,
    pub wanted: usize,
    /// (i, q), as SpectrumHandle::iq_out.
    pub samples: Vec<(f32, f32)>,
}

impl IqCapture {
    /// Called by the spectrum thread with each block of IQ.
    pub fn feed(&mut self, block: impl Iterator<Item = (f32, f32)>) {
        for s in block {
            if self.skip > 0 {
                self.skip -= 1;
            } else if self.samples.len() < self.wanted {
                self.samples.push(s);
            } else {
                break;
            }
        }
    }

    pub fn done(&self) -> bool {
        self.wanted > 0 && self.skip == 0 && self.samples.len() >= self.wanted
    }
}

/// How many samples to capture at `rate`: a power of two, about a second
/// (at least 2^14, at most 2^21).
pub fn capture_len(rate: f64) -> usize {
    (rate.max(1.0) as usize).next_power_of_two().clamp(1 << 14, 1 << 21)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Peak {
    /// Where the signal is, Hz from the middle of the IQ.
    pub offset_hz: f64,
    /// How far it is above the search range's median, dB.
    pub snr_db: f64,
}

/// Finds the strongest signal within SEARCH_HZ of `expected_hz` (Hz from
/// the middle of the IQ) in `samples` at `rate`. None if there isn't one
/// clearly above the noise, or the range is off the edge of the IQ.
pub fn find_peak(samples: &[(f32, f32)], rate: f64, expected_hz: f64) -> Result<Peak, String> {
    let n = samples.len();
    if n < 1024 || !n.is_power_of_two() {
        return Err("not enough IQ captured".into());
    }
    let bin_hz = rate / n as f64;
    // Bins as signed offsets from 0 Hz; FFT index = offset mod n.
    let lo = ((expected_hz - SEARCH_HZ) / bin_hz).floor() as i64;
    let hi = ((expected_hz + SEARCH_HZ) / bin_hz).ceil() as i64;
    let half = n as i64 / 2;
    if lo <= -half + 2 || hi >= half - 2 {
        return Err("the signal's frequency is too near the edge of the span".into());
    }

    let mut buf: Vec<(f64, f64)> = samples
        .iter()
        .enumerate()
        .map(|(k, &(i, q))| {
            let w = 0.5 - 0.5 * (2.0 * PI * k as f64 / n as f64).cos();
            (q as f64 * w, i as f64 * w)
        })
        .collect();
    fft(&mut buf);
    let power = |bin: i64| {
        let (re, im) = buf[bin.rem_euclid(n as i64) as usize];
        re * re + im * im
    };

    let (mut best, mut best_p) = (lo, -1.0f64);
    let mut all = Vec::with_capacity((hi - lo + 1) as usize);
    for bin in lo..=hi {
        let p = power(bin);
        all.push(p);
        if p > best_p {
            best_p = p;
            best = bin;
        }
    }
    all.sort_by(|a, b| a.total_cmp(b));
    let median = all[all.len() / 2].max(1e-300);
    let snr_db = 10.0 * (best_p / median).log10();
    if snr_db < MIN_SNR_DB {
        return Err(format!("no clear carrier within {} kHz of it ({snr_db:.0} dB above the noise)", SEARCH_HZ / 1000.0));
    }
    // A Hann window's peak is close to a Gaussian, so a parabola through
    // the log of the three top bins finds the true peak between them.
    let (a, b, c) = (power(best - 1).max(1e-300).ln(), best_p.ln(), power(best + 1).max(1e-300).ln());
    let denom = a - 2.0 * b + c;
    let delta = if denom.abs() > 1e-12 { (0.5 * (a - c) / denom).clamp(-0.5, 0.5) } else { 0.0 };
    Ok(Peak { offset_hz: (best as f64 + delta) * bin_hz, snr_db })
}

/// The new correction factor, from the one in use while measuring
/// (`factor`), the receiver's nominal centre (`centre_hz`, before
/// correction), the known signal's frequency (`known_hz`) and where it
/// was found (`peak_offset_hz` from the centre).
///
/// The radio was sent centre * factor and really tuned to
/// known - peak_offset; so its clock runs at
/// (known - peak_offset) / (centre * factor) of what it should, and the
/// factor that puts the signal where it belongs divides that out.
pub fn new_factor(factor: f64, centre_hz: f64, known_hz: f64, peak_offset_hz: f64) -> f64 {
    factor * centre_hz / (known_hz - peak_offset_hz)
}

/// A factor as parts per million away from 1.
pub fn ppm(factor: f64) -> f64 {
    (factor - 1.0) * 1e6
}

/// In-place iterative radix-2 FFT (forward), f64, with the twiddles
/// worked out directly rather than by repeated multiplication, so a 2^21
/// point transform stays accurate.
fn fft(buf: &mut [(f64, f64)]) {
    let n = buf.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let twiddles: Vec<(f64, f64)> = (0..n / 2)
        .map(|k| {
            let a = -2.0 * PI * k as f64 / n as f64;
            (a.cos(), a.sin())
        })
        .collect();
    let mut len = 2;
    while len <= n {
        let stride = n / len;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (wr, wi) = twiddles[k * stride];
                let (ar, ai) = buf[start + k];
                let (br, bi) = buf[start + k + len / 2];
                let (tr, ti) = (br * wr - bi * wi, br * wi + bi * wr);
                buf[start + k] = (ar + tr, ai + ti);
                buf[start + k + len / 2] = (ar - tr, ai - ti);
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A carrier `offset_hz` from the middle, as (i, q) with the spectrum
    /// of q + j*i, plus a little noise.
    fn tone(n: usize, rate: f64, offset_hz: f64, amp: f64) -> Vec<(f32, f32)> {
        let mut seed = 12345u64;
        let mut noise = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f64 / (1u64 << 31) as f64 - 0.5) * 1e-3
        };
        (0..n)
            .map(|k| {
                let ph = 2.0 * PI * offset_hz * k as f64 / rate;
                // q + j*i = amp * e^(j*ph): q = cos, i = sin.
                ((amp * ph.sin() + noise()) as f32, (amp * ph.cos() + noise()) as f32)
            })
            .collect()
    }

    #[test]
    fn finds_a_carrier_to_a_fraction_of_a_hz() {
        for (rate, offset, expected) in [(192_000.0, 1_234.56, 1_000.0), (48_000.0, -7_012.3, -6_000.0), (384_000.0, 50_000.25, 50_000.0)] {
            let n = capture_len(rate);
            let samples = tone(n, rate, offset, 0.1);
            let peak = find_peak(&samples, rate, expected).unwrap();
            assert!((peak.offset_hz - offset).abs() < 0.05, "rate {rate}: found {} for {offset}", peak.offset_hz);
            assert!(peak.snr_db > 40.0);
        }
    }

    #[test]
    fn nothing_there_is_an_error() {
        let rate = 48_000.0;
        let samples = tone(capture_len(rate), rate, 10_000.0, 0.0);
        assert!(find_peak(&samples, rate, 0.0).is_err());
        // Signal outside the search range: not found either.
        let samples = tone(capture_len(rate), rate, 10_000.0, 0.1);
        assert!(find_peak(&samples, rate, 0.0).is_err());
        // Search range off the edge of the IQ.
        assert!(find_peak(&samples, rate, 23_000.0).is_err());
    }

    #[test]
    fn new_factor_puts_the_signal_where_it_belongs() {
        // A radio 2 ppm fast: asked for f, it tunes f * (1 + 2e-6).
        let err = 1.0 + 2e-6;
        let known = 10_000_000.0;
        let centre = 10_001_000.0;
        // No correction: it tunes centre * err, so the signal shows at
        // known - centre * err from the middle.
        let offset = known - centre * err;
        let f = new_factor(1.0, centre, known, offset);
        assert!((f * err - 1.0).abs() < 1e-12, "factor {f}");
        // Measuring again with that factor in use gives the same factor.
        let offset = known - centre * f * err;
        let f2 = new_factor(f, centre, known, offset);
        assert!((f2 - f).abs() < 1e-15);
        assert!((ppm(f) + 2.0).abs() < 1e-3);
    }

    #[test]
    fn capture_skips_then_keeps() {
        let mut c = IqCapture { skip: 3, wanted: 4, samples: Vec::new() };
        c.feed((0..5).map(|k| (k as f32, 0.0)));
        assert!(!c.done());
        c.feed((5..10).map(|k| (k as f32, 0.0)));
        assert!(c.done());
        assert_eq!(c.samples.iter().map(|s| s.0).collect::<Vec<_>>(), vec![3.0, 4.0, 5.0, 6.0]);
    }
}
