//! Broadcast FM (WFM) receiver, mono and stereo -- outside WDSP.
//!
//! REAL REQUEST (2026-12-14): an RTL-SDR (or similar) covering 88-108 MHz
//! should receive FM broadcast stations, in stereo. WDSP can't: every RXA
//! channel is brought down to its 48 kHz DSP rate before demodulation,
//! and a broadcast station is ~200 kHz wide (+-75 kHz deviation), its
//! stereo multiplex reaching 53 kHz after demodulation. So for Mode::Wfm
//! spectrum.rs hands the receiver's IQ here instead of to fexchange0.
//!
//! The chain, per block of IQ at the receiver's rate:
//! 1. Shift by the CTUN offset exactly as WDSP's xshift does (multiply by
//!    e^(+j*2*pi*offset*t), I from IqSample::i, Q from IqSample::q, as
//!    spectrum.rs feeds fexchange0), so click-to-tune lands on the same
//!    station as in any other mode.
//! 2. Halve the rate with lowpass FIRs until the composite rate (>= 192
//!    kHz, a multiple of 48 kHz) -- the last stage is also the channel
//!    filter.
//! 3. FM discriminator: the phase step between samples, scaled so +-75
//!    kHz deviation is +-1.
//! 4. Mono (L+R): lowpass 15 kHz and decimate to 48 kHz.
//! 5. Stereo: a PLL locks to the 19 kHz pilot (bandpassed first);
//!    multiplying the composite by 2*sin(2*theta) brings L-R down from
//!    38 kHz, through the same 15 kHz lowpass. L = M + S, R = M - S, with
//!    S scaled by a blend that follows whether the pilot is locked, so
//!    a station without a pilot (or losing it) is plain mono.
//! 6. De-emphasis (50 us in Europe, 75 us in the Americas) on each side.

use crate::radio::IqSample;
use std::sync::atomic::AtomicU32;

/// The full-scale IQ sample, as spectrum.rs's IQ_NORM.
const IQ_NORM: f32 = 8_388_608.0;
/// Peak deviation of broadcast FM: the discriminator's +-1.
const DEVIATION_HZ: f64 = 75_000.0;
/// Half the bandwidth of a broadcast station: deviation plus the highest
/// multiplex frequency (Carson).
const STATION_HALF_WIDTH_HZ: f64 = 128_000.0;
/// The lowest composite rate the stereo multiplex (to 53 kHz) fits in.
const MIN_COMPOSITE_RATE: u32 = 192_000;
pub const AUDIO_RATE: u32 = 48_000;
const PILOT_HZ: f64 = 19_000.0;
/// Overall level of the audio, so a station at full deviation is about
/// as loud as other modes at the same AF Gain.
const OUTPUT_GAIN: f32 = 0.5;

/// De-emphasis time constant: Europe and most of the world 50 us, the
/// Americas and South Korea 75 us.
pub const DEEMPHASIS_50_US: u32 = 50;
pub const DEEMPHASIS_75_US: u32 = 75;
/// The de-emphasis in use, every receiver: Settings -> RX, saved in
/// config::UiPrefs (it follows where you are, not the radio).
pub static DEEMPHASIS_US: AtomicU32 = AtomicU32::new(DEEMPHASIS_50_US);

/// Windowed-sinc (Blackman) lowpass taps, cutoff in cycles per sample,
/// normalised to unity gain at DC.
fn lowpass_taps(n: usize, cutoff: f64) -> Vec<f32> {
    let m = (n - 1) as f64 / 2.0;
    let mut taps: Vec<f64> = (0..n)
        .map(|i| {
            let x = i as f64 - m;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x)
            };
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()
                + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = taps.iter().sum();
    taps.iter_mut().for_each(|t| *t /= sum);
    taps.into_iter().map(|t| t as f32).collect()
}

/// A decimating FIR on complex samples (re, im), computing only the
/// outputs it keeps.
struct ComplexDecimator {
    taps: Vec<f32>,
    factor: usize,
    /// The last taps.len()-1 inputs, then this block's.
    buf: Vec<(f32, f32)>,
    /// Where in `buf` the next output's newest input is.
    next: usize,
}

impl ComplexDecimator {
    fn new(taps: Vec<f32>, factor: usize) -> Self {
        let hist = taps.len() - 1;
        Self { taps, factor, buf: vec![(0.0, 0.0); hist], next: hist }
    }

    fn process(&mut self, input: &[(f32, f32)], out: &mut Vec<(f32, f32)>) {
        self.buf.extend_from_slice(input);
        let n = self.taps.len();
        while self.next < self.buf.len() {
            let start = self.next + 1 - n;
            let (mut re, mut im) = (0.0f32, 0.0f32);
            for (t, s) in self.taps.iter().zip(&self.buf[start..=self.next]) {
                re += t * s.0;
                im += t * s.1;
            }
            out.push((re, im));
            self.next += self.factor;
        }
        // Keep the history the next block's first output needs.
        let keep_from = self.buf.len() + 1 - n;
        let drop = keep_from.min(self.next + 1 - n);
        self.buf.drain(..drop);
        self.next -= drop;
    }
}

/// The same on real samples, filtering two signals (mono and L-R) with
/// the same taps.
struct PairDecimator {
    taps: Vec<f32>,
    factor: usize,
    buf: Vec<(f32, f32)>,
    next: usize,
}

impl PairDecimator {
    fn new(taps: Vec<f32>, factor: usize) -> Self {
        let hist = taps.len() - 1;
        Self { taps, factor, buf: vec![(0.0, 0.0); hist], next: hist }
    }

    fn push(&mut self, a: f32, b: f32, out: &mut Vec<(f32, f32)>) {
        self.buf.push((a, b));
        let n = self.taps.len();
        if self.next < self.buf.len() {
            let start = self.next + 1 - n;
            let (mut x, mut y) = (0.0f32, 0.0f32);
            for (t, s) in self.taps.iter().zip(&self.buf[start..=self.next]) {
                x += t * s.0;
                y += t * s.1;
            }
            out.push((x, y));
            self.next += self.factor;
            // Trim now and then, keeping what the next output needs.
            if self.buf.len() > 8 * n {
                let drop = self.next + 1 - n;
                self.buf.drain(..drop);
                self.next -= drop;
            }
        }
    }
}

/// A second-order bandpass (RBJ, constant 0 dB peak gain, zero phase at
/// the centre), to clean the pilot before the PLL.
struct Bandpass {
    b0: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Bandpass {
    fn new(rate: f64, centre: f64, q: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * centre / rate;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b2: -alpha / a0,
            a1: -2.0 * w0.cos() / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn feed(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// The 19 kHz pilot's PLL: theta follows the pilot's phase, which is
/// A*sin(theta) when locked.
struct PilotPll {
    bandpass: Bandpass,
    theta: f64,
    omega: f64,
    omega_nominal: f64,
    kp: f64,
    ki: f64,
    /// Smoothed in-phase and quadrature pilot amplitude (A, ~0 locked).
    in_phase: f64,
    quadrature: f64,
    smooth: f64,
}

impl PilotPll {
    fn new(rate: f64) -> Self {
        // Natural frequency ~20 Hz, damping 0.707; the phase detector's
        // gain is 1/2 (the error is normalised by the pilot's amplitude).
        let t = 1.0 / rate;
        let wn = 2.0 * std::f64::consts::PI * 20.0;
        let (zeta, kd) = (0.707, 0.5);
        let omega_nominal = 2.0 * std::f64::consts::PI * PILOT_HZ / rate;
        Self {
            bandpass: Bandpass::new(rate, PILOT_HZ, 20.0),
            theta: 0.0,
            omega: omega_nominal,
            omega_nominal,
            kp: 2.0 * zeta * wn * t / kd,
            ki: (wn * t) * (wn * t) / kd,
            in_phase: 0.0,
            quadrature: 0.0,
            // ~20 ms
            smooth: 1.0 - (-1.0 / (0.02 * rate)).exp(),
        }
    }

    /// Feeds one composite sample; returns sin(2*theta), the 38 kHz
    /// reference in phase with L-R.
    fn feed(&mut self, composite: f64) -> f64 {
        let p = self.bandpass.feed(composite);
        // This sample's reference, before theta moves on to the next
        // (a sample late is 71 degrees at 38 kHz and 192 kHz: stereo
        // separation was 6 dB).
        let reference = (2.0 * self.theta).sin();
        let (s, c) = self.theta.sin_cos();
        self.in_phase += self.smooth * (2.0 * p * s - self.in_phase);
        self.quadrature += self.smooth * (2.0 * p * c - self.quadrature);
        let amplitude = self.in_phase.hypot(self.quadrature).max(1e-3);
        let error = (p * c / amplitude).clamp(-1.0, 1.0);
        self.omega += self.ki * error;
        // Keep it near 19 kHz: no pilot must not run away.
        let max_pull = self.omega_nominal * 0.01;
        self.omega = self.omega.clamp(self.omega_nominal - max_pull, self.omega_nominal + max_pull);
        self.theta += self.omega + self.kp * error;
        if self.theta > std::f64::consts::TAU {
            self.theta -= std::f64::consts::TAU;
        }
        reference
    }

    /// Locked to a real pilot: in phase, and strong enough (a pilot is
    /// 8-10% of full deviation).
    fn locked(&self) -> bool {
        self.in_phase > 0.02 && self.quadrature.abs() < 0.5 * self.in_phase
    }
}

/// One de-emphasis filter (single pole at 1/(2*pi*tau)).
struct Deemphasis {
    a: f32,
    y: f32,
}

impl Deemphasis {
    fn new(tau_us: u32) -> Self {
        let a = (-1.0 / (AUDIO_RATE as f64 * tau_us as f64 * 1e-6)).exp() as f32;
        Self { a, y: 0.0 }
    }

    fn feed(&mut self, x: f32) -> f32 {
        self.y = (1.0 - self.a) * x + self.a * self.y;
        self.y
    }
}

pub struct WfmDemod {
    in_rate: u32,
    composite_rate: u32,
    stages: Vec<ComplexDecimator>,
    shift_phase: f64,
    last: (f32, f32),
    discriminator_scale: f64,
    pll: PilotPll,
    audio: PairDecimator,
    deemph_l: Deemphasis,
    deemph_r: Deemphasis,
    /// 0 (mono) .. 1 (full stereo), following PilotPll::locked.
    blend: f32,
    blend_step: f32,
    stereo: bool,
    /// Smoothed channel power, for the S-meter (dB re full scale).
    power: f64,
    // Scratch, reused per block.
    shifted: Vec<(f32, f32)>,
    stage_out: Vec<(f32, f32)>,
    audio_out: Vec<(f32, f32)>,
}

impl WfmDemod {
    /// None if the receiver's rate can't carry broadcast FM: it must be at
    /// least 192 kHz, and halving it some number of times must give a
    /// multiple of 48 kHz at least that high.
    pub fn new(in_rate: u32, deemphasis_us: u32) -> Option<Self> {
        let composite_rate = composite_rate_for(in_rate)?;
        let mut stages = Vec::new();
        let mut rate = in_rate;
        while rate > composite_rate {
            let out_rate = rate / 2;
            // The last halving is the channel filter: as wide as the
            // composite rate allows. Earlier ones must stay flat across
            // the whole station (+-75 kHz deviation plus the multiplex to
            // 53 kHz: +-128 kHz -- an early droop there cost half the
            // stereo separation) and only stop where an alias would land
            // on it, so they cut off at half their output rate with just
            // the taps that transition needs (Blackman: ~5.5/taps wide).
            let (taps, cutoff_hz) = if out_rate == composite_rate {
                (127, 0.49 * composite_rate as f64)
            } else {
                let transition = (out_rate as f64 - 2.0 * STATION_HALF_WIDTH_HZ).max(1.0);
                let taps = ((5.5 * rate as f64 / transition).ceil() as usize) | 1;
                (taps.max(15), out_rate as f64 / 2.0)
            };
            stages.push(ComplexDecimator::new(lowpass_taps(taps, cutoff_hz / rate as f64), 2));
            rate = out_rate;
        }
        let composite = composite_rate as f64;
        Some(Self {
            in_rate,
            composite_rate,
            stages,
            shift_phase: 0.0,
            last: (0.0, 0.0),
            discriminator_scale: composite / (2.0 * std::f64::consts::PI * DEVIATION_HZ),
            pll: PilotPll::new(composite),
            audio: PairDecimator::new(
                lowpass_taps(255, 16_000.0 / composite),
                (composite_rate / AUDIO_RATE) as usize,
            ),
            deemph_l: Deemphasis::new(deemphasis_us),
            deemph_r: Deemphasis::new(deemphasis_us),
            blend: 0.0,
            // Mono to stereo (and back) over ~0.2 s.
            blend_step: 1.0 / (0.2 * AUDIO_RATE as f32),
            stereo: false,
            power: -150.0,
            shifted: Vec::new(),
            stage_out: Vec::new(),
            audio_out: Vec::new(),
        })
    }

    /// Receiving a stereo pilot (and decoding stereo).
    pub fn stereo(&self) -> bool {
        self.stereo
    }

    /// The channel's power in dB re full scale, as WDSP's S-meter reads
    /// IQ power (10*log10 of mean I^2+Q^2).
    pub fn meter_db(&self) -> f64 {
        self.power
    }

    /// Demodulates one block: `samples.len() * 48000 / in_rate` stereo
    /// pairs at 48 kHz. `shift_hz`: the CTUN offset, as WDSP's
    /// SetRXAShiftFreq (0 without CTUN).
    pub fn process(&mut self, samples: &[IqSample], shift_hz: f64) -> Vec<(f32, f32)> {
        // 1. Shift (as WDSP's xshift).
        self.shifted.clear();
        let delta = std::f64::consts::TAU * shift_hz / self.in_rate as f64;
        for s in samples {
            let (re, im) = (s.i as f32 / IQ_NORM, s.q as f32 / IQ_NORM);
            let (sin, cos) = self.shift_phase.sin_cos();
            let (sin, cos) = (sin as f32, cos as f32);
            self.shifted.push((re * cos - im * sin, re * sin + im * cos));
            self.shift_phase += delta;
            if self.shift_phase >= std::f64::consts::TAU {
                self.shift_phase -= std::f64::consts::TAU;
            } else if self.shift_phase < 0.0 {
                self.shift_phase += std::f64::consts::TAU;
            }
        }
        // 2. Down to the composite rate.
        for stage in &mut self.stages {
            self.stage_out.clear();
            stage.process(&self.shifted, &mut self.stage_out);
            std::mem::swap(&mut self.shifted, &mut self.stage_out);
        }
        // S-meter: the channel's power, smoothed (~100 ms).
        if !self.shifted.is_empty() {
            let mean = self.shifted.iter().map(|&(re, im)| (re * re + im * im) as f64).sum::<f64>()
                / self.shifted.len() as f64;
            let db = 10.0 * mean.max(1e-20).log10();
            let k = (self.shifted.len() as f64 / (0.1 * self.composite_rate as f64)).min(1.0);
            self.power += k * (db - self.power);
        }
        // 3-5. Discriminator, pilot, mono and L-R down to 48 kHz.
        self.audio_out.clear();
        for &(re, im) in &self.shifted {
            // z * conj(last)
            let (pr, pi) = self.last;
            let x = re * pr + im * pi;
            let y = im * pr - re * pi;
            self.last = (re, im);
            let composite = (y as f64).atan2(x as f64) * self.discriminator_scale;
            let reference = self.pll.feed(composite);
            let difference = composite * 2.0 * reference;
            self.audio.push(composite as f32, difference as f32, &mut self.audio_out);
        }
        // 5-6. Matrix, blend, de-emphasis.
        self.stereo = self.pll.locked();
        let target = if self.stereo { 1.0 } else { 0.0 };
        let mut out = Vec::with_capacity(self.audio_out.len());
        for &(mono, difference) in &self.audio_out {
            if self.blend < target {
                self.blend = (self.blend + self.blend_step).min(target);
            } else if self.blend > target {
                self.blend = (self.blend - self.blend_step).max(target);
            }
            let s = difference * self.blend;
            let l = self.deemph_l.feed(mono + s) * OUTPUT_GAIN;
            let r = self.deemph_r.feed(mono - s) * OUTPUT_GAIN;
            out.push((l, r));
        }
        out
    }
}

/// The composite rate for a receiver rate: halve it while the result
/// stays at least 192 kHz; None unless that's a multiple of 48 kHz.
pub fn composite_rate_for(in_rate: u32) -> Option<u32> {
    if in_rate < MIN_COMPOSITE_RATE {
        return None;
    }
    let mut rate = in_rate;
    while rate % 2 == 0 && rate / 2 >= MIN_COMPOSITE_RATE {
        rate /= 2;
    }
    (rate % AUDIO_RATE == 0).then_some(rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// IQ of a broadcast FM station at `offset_hz` from the centre: the
    /// multiplex for `left`/`right` audio (functions of time), with a
    /// pilot unless `pilot` is false, at `rate` for `seconds`.
    fn station(
        rate: u32,
        seconds: f64,
        offset_hz: f64,
        pilot: bool,
        left: impl Fn(f64) -> f64,
        right: impl Fn(f64) -> f64,
    ) -> Vec<IqSample> {
        let n = (rate as f64 * seconds) as usize;
        let mut phase = 0.0f64;
        (0..n)
            .map(|k| {
                let t = k as f64 / rate as f64;
                let (l, r) = (left(t), right(t));
                let pilot_phase = TAU * PILOT_HZ * t;
                // 90% programme, 10% pilot, as broadcast.
                let multiplex = 0.45 * (l + r)
                    + if pilot { 0.1 * pilot_phase.sin() + 0.45 * (l - r) * (2.0 * pilot_phase).sin() } else { 0.0 };
                phase += TAU * (offset_hz + DEVIATION_HZ * multiplex) / rate as f64;
                let a = 0.3 * IQ_NORM as f64;
                IqSample { i: (a * phase.cos()) as i32, q: (a * phase.sin()) as i32 }
            })
            .collect()
    }

    fn run(demod: &mut WfmDemod, iq: &[IqSample], shift_hz: f64) -> Vec<(f32, f32)> {
        iq.chunks(1024).flat_map(|c| demod.process(c, shift_hz)).collect()
    }

    /// RMS of a sine of `freq` in `x` (48 kHz), by correlation.
    fn tone(x: &[f32], freq: f64) -> f64 {
        let (mut s, mut c) = (0.0, 0.0);
        for (k, &v) in x.iter().enumerate() {
            let p = TAU * freq * k as f64 / AUDIO_RATE as f64;
            s += v as f64 * p.sin();
            c += v as f64 * p.cos();
        }
        let n = x.len() as f64;
        (2.0 * (s * s + c * c).sqrt() / n) / 2f64.sqrt()
    }

    #[test]
    fn composite_rates() {
        assert_eq!(composite_rate_for(96_000), None);
        assert_eq!(composite_rate_for(192_000), Some(192_000));
        assert_eq!(composite_rate_for(384_000), Some(192_000));
        assert_eq!(composite_rate_for(768_000), Some(192_000));
        assert_eq!(composite_rate_for(1_536_000), Some(192_000));
        assert_eq!(composite_rate_for(240_000), Some(240_000));
        assert_eq!(composite_rate_for(250_000), None);
    }

    /// Every block gives exactly its share of 48 kHz audio.
    #[test]
    fn block_lengths() {
        for rate in [192_000u32, 384_000, 768_000, 1_536_000] {
            let mut d = WfmDemod::new(rate, 50).unwrap();
            let iq = vec![IqSample { i: 1000, q: 0 }; 1024];
            for _ in 0..5 {
                assert_eq!(d.process(&iq, 0.0).len(), 1024 * 48_000 / rate as usize, "{rate}");
            }
        }
    }

    /// Stereo: 1 kHz on the left only, 3 kHz on the right only. Each comes
    /// out on its own side, at least 25 dB below on the other, and the
    /// pilot is found.
    #[test]
    fn stereo_separates_left_and_right() {
        for rate in [192_000u32, 1_536_000] {
            let iq = station(rate, 1.5, 0.0, true, |t| (TAU * 1000.0 * t).sin(), |t| (TAU * 3000.0 * t).sin());
            let mut d = WfmDemod::new(rate, 50).unwrap();
            let out = run(&mut d, &iq, 0.0);
            assert!(d.stereo(), "{rate}: pilot not found");
            let tail = &out[out.len() / 2..];
            let l: Vec<f32> = tail.iter().map(|p| p.0).collect();
            let r: Vec<f32> = tail.iter().map(|p| p.1).collect();
            let (l1, l3, r1, r3) = (tone(&l, 1000.0), tone(&l, 3000.0), tone(&r, 1000.0), tone(&r, 3000.0));
            let db = |a: f64, b: f64| 20.0 * (a / b).log10();
            eprintln!("{rate}: L 1k {l1:.4} 3k {l3:.4}  R 1k {r1:.4} 3k {r3:.4}");
            assert!(db(l1, r1) > 25.0, "{rate}: 1 kHz separation {:.1} dB", db(l1, r1));
            assert!(db(r3, l3) > 25.0, "{rate}: 3 kHz separation {:.1} dB", db(r3, l3));
        }
    }

    /// Without a pilot it stays mono: the same on both sides.
    #[test]
    fn no_pilot_is_mono() {
        let iq = station(384_000, 1.0, 0.0, false, |t| (TAU * 1000.0 * t).sin(), |t| (TAU * 1000.0 * t).sin());
        let mut d = WfmDemod::new(384_000, 50).unwrap();
        let out = run(&mut d, &iq, 0.0);
        assert!(!d.stereo());
        let tail = &out[out.len() / 2..];
        let l: Vec<f32> = tail.iter().map(|p| p.0).collect();
        let r: Vec<f32> = tail.iter().map(|p| p.1).collect();
        assert!(tone(&l, 1000.0) > 0.05);
        assert!((tone(&l, 1000.0) - tone(&r, 1000.0)).abs() < 0.01 * tone(&l, 1000.0));
    }

    /// A station 200 kHz off centre is found by shifting as WDSP does
    /// (offset -200 kHz moves it to the centre), and a second station at
    /// the centre doesn't leak in.
    #[test]
    fn shift_tunes_like_wdsp() {
        let rate = 1_536_000;
        let a = station(rate, 1.0, 200_000.0, false, |t| (TAU * 1000.0 * t).sin(), |t| (TAU * 1000.0 * t).sin());
        let b = station(rate, 1.0, 0.0, false, |t| (TAU * 2500.0 * t).sin(), |t| (TAU * 2500.0 * t).sin());
        let iq: Vec<IqSample> = a.iter().zip(&b).map(|(x, y)| IqSample { i: x.i + y.i / 10, q: x.q + y.q / 10 }).collect();
        let mut d = WfmDemod::new(rate, 50).unwrap();
        let out = run(&mut d, &iq, -200_000.0);
        let l: Vec<f32> = out[out.len() / 2..].iter().map(|p| p.0).collect();
        let (wanted, other) = (tone(&l, 1000.0), tone(&l, 2500.0));
        eprintln!("wanted {wanted:.4} other {other:.6}");
        assert!(wanted > 0.05 && 20.0 * (wanted / other.max(1e-9)).log10() > 40.0);
    }

    /// De-emphasis: 50 us is 3 dB down at 3.18 kHz; a 10 kHz tone comes
    /// out about 10 dB below a 500 Hz one at the same deviation.
    #[test]
    fn deemphasis() {
        let level = |f: f64| {
            let iq = station(192_000, 0.6, 0.0, false, move |t| (TAU * f * t).sin(), move |t| (TAU * f * t).sin());
            let mut d = WfmDemod::new(192_000, 50).unwrap();
            let out = run(&mut d, &iq, 0.0);
            let l: Vec<f32> = out[out.len() / 2..].iter().map(|p| p.0).collect();
            tone(&l, f)
        };
        let drop = 20.0 * (level(500.0) / level(10_000.0)).log10();
        eprintln!("500 Hz vs 10 kHz: {drop:.1} dB");
        assert!((8.0..12.0).contains(&drop), "{drop:.1} dB");
    }
}
