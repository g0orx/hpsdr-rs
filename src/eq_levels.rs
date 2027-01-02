//! The Equalizer page's level bars: how much audio there is in each of
//! the equalizer's bands, from an FFT of the newest audio (REAL REQUEST:
//! received levels while receiving, the microphone's while transmitting).

use crate::spectrum::{EqBandCount, EqualizerParams};

/// Samples analysed: 8192 at 48 kHz is 171 ms, with 5.9 Hz bins, enough
/// to resolve the 32 Hz band (22-45 Hz).
pub const FFT_SIZE: usize = 8192;

/// The bars' floor, dBFS.
pub const LEVEL_FLOOR_DB: f32 = -80.0;

/// How fast a bar falls, dB a second: quick enough to follow speech,
/// slow enough to read.
pub const FALL_DB_PER_S: f32 = 40.0;

/// Each band's frequency range, Hz, in the equalizer's order. A band runs
/// to halfway (geometrically) to its neighbours' centres.
///
/// 10 bands: centres 32 Hz ... 16 kHz (WDSP's SetRXAGrphEQ10 F[] table).
/// 3 bands: WDSP's SetRXAGrphEQ puts Low's gain at 150 and 400 Hz, Mid's
/// at 1500 and High's at 6000, so Low is below 775 Hz, Mid 775-3000, High
/// above.
pub fn band_edges(count: EqBandCount, rate: f32) -> Vec<(f32, f32)> {
    let nyquist = rate / 2.0;
    let centres: &[f32] = match count {
        EqBandCount::Three => &[400.0, 1500.0, 6000.0],
        EqBandCount::Ten => &[32.0, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0],
    };
    let n = centres.len();
    (0..n)
        .map(|i| {
            let low = if i == 0 {
                match count {
                    // Everything below Mid.
                    EqBandCount::Three => 0.0,
                    EqBandCount::Ten => centres[0] / std::f32::consts::SQRT_2,
                }
            } else {
                (centres[i - 1] * centres[i]).sqrt()
            };
            let high = if i + 1 == n {
                match count {
                    EqBandCount::Three => nyquist,
                    EqBandCount::Ten => (centres[i] * std::f32::consts::SQRT_2).min(nyquist),
                }
            } else {
                (centres[i] * centres[i + 1]).sqrt()
            };
            (low, high)
        })
        .collect()
}

/// In-place radix-2 FFT of `re`/`im` (length a power of two).
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -2.0 * std::f64::consts::PI / len as f64;
        let (w_im, w_re) = angle.sin_cos();
        for start in (0..n).step_by(len) {
            let (mut c_re, mut c_im) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (cr, ci) = (c_re as f32, c_im as f32);
                let t_re = re[b] * cr - im[b] * ci;
                let t_im = re[b] * ci + im[b] * cr;
                re[b] = re[a] - t_re;
                im[b] = im[a] - t_im;
                re[a] += t_re;
                im[a] += t_im;
                let next = c_re * w_re - c_im * w_im;
                c_im = c_re * w_im + c_im * w_re;
                c_re = next;
            }
        }
        len <<= 1;
    }
}

/// The gain `eq` gives frequency `f`, dB: its preamp plus the gain of the
/// band `f` is in (0 if it's off). A step at each band edge, where WDSP's
/// curve is smooth between the band centres: near enough for a bar.
pub fn eq_gain(eq: &EqualizerParams, rate: f32) -> impl Fn(f32) -> f32 {
    let edges = band_edges(eq.band_count, rate);
    let gains: Vec<i32> = match eq.band_count {
        EqBandCount::Three => eq.bands_3_db.to_vec(),
        EqBandCount::Ten => eq.bands_10_db.to_vec(),
    };
    let (enabled, preamp) = (eq.enabled, eq.preamp_db);
    move |f| {
        if !enabled {
            return 0.0;
        }
        let band = edges.iter().position(|&(lo, hi)| f >= lo && f < hi).map(|b| gains[b]).unwrap_or(0);
        (preamp + band) as f32
    }
}

/// Each band's level, dBFS, from the newest FFT_SIZE `samples` (fewer are
/// padded with silence), each frequency first given `gain_db(f)`: a
/// full-scale sine in a band reads 0 dB with no gain. Also the level of
/// all of it, for the Preamp column. LEVEL_FLOOR_DB for silence.
pub fn measure(samples: &[f32], rate: f32, count: EqBandCount, gain_db: &dyn Fn(f32) -> f32) -> (Vec<f32>, f32) {
    let edges = band_edges(count, rate);
    let start = samples.len().saturating_sub(FFT_SIZE);
    let recent = &samples[start..];
    let mut re = vec![0.0f32; FFT_SIZE];
    let mut im = vec![0.0f32; FFT_SIZE];
    // Hann window; S2 its sum of squares, for the level's scale.
    let mut s2 = 0.0f64;
    let offset = FFT_SIZE - recent.len();
    for i in 0..FFT_SIZE {
        let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / FFT_SIZE as f64).cos();
        s2 += w * w;
        if i >= offset {
            re[i] = recent[i - offset] * w as f32;
        }
    }
    fft(&mut re, &mut im);
    let bin_hz = rate / FFT_SIZE as f32;
    let mut power = vec![0.0f64; edges.len()];
    let mut total = 0.0f64;
    // DC (bin 0) left out: no band wants it.
    for k in 1..FFT_SIZE / 2 {
        let f = k as f32 * bin_hz;
        let p = ((re[k] as f64).powi(2) + (im[k] as f64).powi(2)) * 10f64.powf(gain_db(f) as f64 / 10.0);
        total += p;
        if let Some(b) = edges.iter().position(|&(lo, hi)| f >= lo && f < hi) {
            power[b] += p;
        }
    }
    // One-sided mean square is 2*sum|X|^2/(N*S2); a sine of amplitude A
    // has mean square A^2/2, so 2x that reads 0 dB at full scale.
    let scale = 4.0 / (FFT_SIZE as f64 * s2);
    let db = |p: f64| {
        let v = p * scale;
        if v > 0.0 { ((10.0 * v.log10()) as f32).max(LEVEL_FLOOR_DB) } else { LEVEL_FLOOR_DB }
    };
    (power.into_iter().map(db).collect(), db(total))
}

/// Bars that rise at once and fall at FALL_DB_PER_S: `shown` holds last
/// frame's, `now` is this frame's measurement, `dt` seconds since.
pub fn fall(shown: &mut Vec<f32>, now: &[f32], dt: f32) {
    if shown.len() != now.len() {
        *shown = now.to_vec();
        return;
    }
    for (s, &n) in shown.iter_mut().zip(now) {
        *s = n.max(*s - FALL_DB_PER_S * dt).max(LEVEL_FLOOR_DB);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amplitude: f32) -> Vec<f32> {
        (0..FFT_SIZE).map(|i| amplitude * (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin()).collect()
    }

    #[test]
    fn full_scale_sine_reads_0_db_in_its_band_only() {
        let (bands, total) = measure(&sine(1000.0, 1.0), 48_000.0, EqBandCount::Ten, &|_| 0.0);
        assert!((bands[5]).abs() < 0.5, "1 kHz band {}", bands[5]);
        assert!(total.abs() < 0.5, "total {total}");
        for (i, &b) in bands.iter().enumerate() {
            if i != 5 {
                assert!(b < -40.0, "band {i} {b}");
            }
        }
    }

    #[test]
    fn half_scale_reads_minus_6_db() {
        let (bands, _) = measure(&sine(1500.0, 0.5), 48_000.0, EqBandCount::Three, &|_| 0.0);
        assert!((bands[1] + 6.0).abs() < 0.5, "Mid {}", bands[1]);
        assert!(bands[0] < -40.0 && bands[2] < -40.0);
    }

    #[test]
    fn bands_are_contiguous_and_three_band_edges_match_wdsp() {
        let e = band_edges(EqBandCount::Three, 48_000.0);
        assert_eq!(e[0].0, 0.0);
        assert!((e[0].1 - 774.6).abs() < 1.0 && (e[1].1 - 3000.0).abs() < 1.0);
        assert_eq!(e[2].1, 24_000.0);
        let e = band_edges(EqBandCount::Ten, 48_000.0);
        for w in e.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
    }

    #[test]
    fn silence_and_short_input() {
        let (bands, total) = measure(&[], 48_000.0, EqBandCount::Ten, &|_| 0.0);
        assert!(bands.iter().all(|&b| b == LEVEL_FLOOR_DB) && total == LEVEL_FLOOR_DB);
        let (bands, _) = measure(&sine(500.0, 1.0)[..1000], 48_000.0, EqBandCount::Ten, &|_| 0.0);
        assert!(bands[4] > -30.0);
    }

    /// After an EQ: its preamp and the band's gain add to the level, in
    /// whatever layout the bars are drawn.
    #[test]
    fn eq_gain_moves_the_band() {
        let mut eq = EqualizerParams { enabled: true, band_count: EqBandCount::Three, ..Default::default() };
        eq.preamp_db = 2;
        eq.bands_3_db = [0, -10, 5];
        let gain = eq_gain(&eq, 48_000.0);
        assert_eq!((gain(300.0), gain(1500.0), gain(6000.0)), (2.0, -8.0, 7.0));
        let (bands, _) = measure(&sine(1000.0, 0.5), 48_000.0, EqBandCount::Ten, &gain);
        assert!((bands[5] + 14.0).abs() < 0.5, "1 kHz band {}", bands[5]);
        eq.enabled = false;
        assert_eq!(eq_gain(&eq, 48_000.0)(1500.0), 0.0);
    }

    #[test]
    fn bars_fall_slowly() {
        let mut shown = vec![0.0, -20.0];
        fall(&mut shown, &[-60.0, -10.0], 0.5);
        assert_eq!(shown, vec![-20.0, -10.0]);
    }
}
