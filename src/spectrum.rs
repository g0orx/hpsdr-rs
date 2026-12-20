/*
    Safe wrapper around the raw WDSP bindings in wdsp_sys, built from
    exact call-site values confirmed against the user's own reference
    code (piHPSDR-derived). One unverified value: WIN_TYPE below --
    flagged inline.
*/

use crate::audio_recorder::AudioRecorder;
use crate::cw_decoder::CwDecoder;
use crate::psk_beacon::{BeaconMonitor, BeaconStatus};
use crate::radio::IqSample;
use crate::wdsp_sys as wdsp;
use std::collections::VecDeque;
use std::ffi::CString;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const BUFFER_SIZE: usize = 1024;

/// How long the demodulator is still fed silence after a transmission
/// ends, except in CW -- see run(), where it's used.
const RX_SILENCE_AFTER_TX_MS: usize = 31;
/// IQ silenced when a receiver's channel opens, after its queue is
/// cleared. REAL TRACE 2026-12-07 (ANAN-8000DLE, P2): changing the
/// sample rate, the radio sends one chunk of IQ at 0.8-0.99 of full
/// scale (noise is ~0.0006) when its DDC switches rate. It came 23 and
/// 133 ms into the new channel's IQ -- in the old-rate backlog that
/// built up while the channel was rebuilt -- and came out as a
/// full-scale click ~10 ms long. Clearing the queue drops it; this
/// covers a switch that arrives just after.
const RX_SILENCE_AT_OPEN_MS: usize = 50;
const RXA_FFT_SIZE: i32 = 2048;
const DSP_RATE: i32 = 48_000;
const OUTPUT_RATE: i32 = 48_000;
const ANALYZER_MAX_SIZE: i32 = 262_144;

// 24-bit signed samples normalized to roughly [-1.0, 1.0] before handing
// to WDSP. Standard convention given fscLin/fscHin (calibration) were
// both left at 0.0 (uncalibrated) in the confirmed SetAnalyzer call.
const IQ_NORM: f64 = 8_388_608.0; // 2^23

const SPECTRUM_WIDTH: i32 = 1024;
const ZOOM: i32 = 1;
/// The analyzer's frame rate when a channel opens: the default spectrum
/// and waterfall rate. run() moves it to the faster of the two rates set
/// in Settings -> Display (see set_display_rates).
const SPECTRUM_FPS: f32 = 10.0;

/// Settings -> Display's Spectrum rate and Waterfall rate: trace frames
/// and waterfall lines a second, for every receiver and the TX spectrum.
/// REAL REQUEST (2026-12-09): one setting for each. Until then both were
/// fixed at SPECTRUM_FPS. The window repaints at about 30 Hz, hence the
/// top of the range.
pub const DEFAULT_DISPLAY_FPS: u32 = SPECTRUM_FPS as u32;
pub const DISPLAY_FPS_RANGE: std::ops::RangeInclusive<u32> = 1..=30;
static SPECTRUM_RATE: AtomicU32 = AtomicU32::new(DEFAULT_DISPLAY_FPS);
static WATERFALL_RATE: AtomicU32 = AtomicU32::new(DEFAULT_DISPLAY_FPS);

/// Sets the spectrum and waterfall rates (see DISPLAY_FPS_RANGE). Every
/// running analyzer picks them up on its next block of samples.
/// WDSP 2.2.0's SetAnalyzer refuses settings outside its ranges and
/// returns why (0 DISPLAY_OK, -1 bad display number, -2 not created,
/// -7 a value out of range), leaving the display as it was -- so a
/// refusal would otherwise show only as a frozen or empty spectrum.
fn log_set_analyzer_refusal(channel: i32, result: c_int, fft_size: i32, pixels: i32) {
    if result != 0 {
        eprintln!(
            "spectrum: SetAnalyzer(channel={channel}, fft={fft_size}, pixels={pixels}) \
             refused with {result} (-1 display number, -2 not created, -7 a value out of range)"
        );
    }
}

pub fn set_display_rates(spectrum_fps: u32, waterfall_fps: u32) {
    let clamp = |v: u32| v.clamp(*DISPLAY_FPS_RANGE.start(), *DISPLAY_FPS_RANGE.end());
    SPECTRUM_RATE.store(clamp(spectrum_fps), Ordering::Relaxed);
    WATERFALL_RATE.store(clamp(waterfall_fps), Ordering::Relaxed);
}

/// (spectrum, waterfall) frames a second -- see set_display_rates.
pub fn display_rates() -> (u32, u32) {
    (SPECTRUM_RATE.load(Ordering::Relaxed), WATERFALL_RATE.load(Ordering::Relaxed))
}

/// Passes on `rate` of every `analyzer_fps` frames a second, spread
/// evenly: the slower of the spectrum and waterfall, when the analyzer
/// runs at the faster one. Counted in frames, not time, so it's steady.
#[derive(Default)]
struct FrameDecimator {
    credit: u32,
}

impl FrameDecimator {
    /// One analyzer frame: whether to keep it.
    fn keep(&mut self, rate: u32, analyzer_fps: u32) -> bool {
        if rate >= analyzer_fps {
            return true;
        }
        self.credit += rate;
        if self.credit >= analyzer_fps {
            self.credit -= analyzer_fps;
            true
        } else {
            false
        }
    }
}
const KEEP_TIME: f32 = 0.1;
// WDSP window-type enum value -- NOT confirmed against your source,
// unlike everything else in this file. 5 is a placeholder guess. If the
// spectrum looks unusually smeared or leaky, this is the first thing to
// check against whatever `self.win_type` actually held in your code.
const WIN_TYPE: i32 = 5;

/// Upper bound on retained waterfall history. main.rs now sizes the
/// actually-DISPLAYED texture to the waterfall pane's real on-screen
/// pixel height (see build_waterfall_image's own doc comment) rather
/// than always stretching a fixed number of rows to fill whatever
/// height the pane happens to be -- a real report: expanding the pane
/// vertically used to just make each row taller (more pixels per row,
/// same ~20s of history visible), not show more time. This constant is
/// now just the ceiling on how tall a pane can usefully get before
/// running out of real history to show (past it, the extra pane height
/// stays black rather than repeating/stretching old rows) -- raised
/// from 200 (~20s) to 1000 (~100s at this analyzer's ~10Hz rate) to
/// give that real headroom. Each row is SPECTRUM_WIDTH*ZOOM f32s (4KB
/// at the default 1024-wide/no-zoom case), so 1000 rows is ~4MB per
/// receiver's waterfall -- negligible on any machine capable of running
/// this app's own wgpu rendering at all.
pub const WATERFALL_HISTORY: usize = 1000;

/// Confirmed against the user's own `Modes` enum -- these numeric values
/// are exactly what WDSP's SetRXAMode expects.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    Lsb = 0,
    Usb = 1,
    Dsb = 2,
    Cwl = 3,
    Cwu = 4,
    Fmn = 5,
    Am = 6,
    Digu = 7,
    Spec = 8,
    Digl = 9,
    Sam = 10,
    Drm = 11,
    /// Broadcast FM, mono and stereo -- not a WDSP mode: demodulated by
    /// wfm.rs (see WfmDemod), never passed to SetRXAMode.
    Wfm = 12,
}

/// What a plain "CW" from a CAT (Kenwood MD3), rigctl ("CW") or TCI
/// ("cw") client means -- set in Settings -> Network and saved with the
/// radio. The other sideband is the "reverse" one (MD7, rigctl "CWR").
/// REAL REQUEST: a G2 tester's logger (DXLog) sends plain CW and wanted
/// CWL. By band (the default) is CWL below 10 MHz and CWU from 10 MHz
/// up, as Thetis's TCI option.
pub const PLAIN_CW_CWU: u8 = 0;
pub const PLAIN_CW_CWL: u8 = 1;
pub const PLAIN_CW_BY_BAND: u8 = 2;
pub static PLAIN_CW: AtomicU8 = AtomicU8::new(PLAIN_CW_BY_BAND);

/// The (plain, reverse) CW modes at `freq_hz` for the `setting`.
pub fn plain_cw_modes_for(setting: u8, freq_hz: u64) -> (Mode, Mode) {
    let cwl = match setting {
        PLAIN_CW_CWU => false,
        PLAIN_CW_CWL => true,
        _ => freq_hz < 10_000_000,
    };
    if cwl { (Mode::Cwl, Mode::Cwu) } else { (Mode::Cwu, Mode::Cwl) }
}

/// plain_cw_modes_for with the current PLAIN_CW setting.
pub fn plain_cw_modes(freq_hz: u64) -> (Mode, Mode) {
    plain_cw_modes_for(PLAIN_CW.load(Ordering::Relaxed), freq_hz)
}

impl Mode {
    /// DIGU/DIGL -- used to force the Speech Processor/CESSB off (see
    /// tx::TxProcessor::process's own compressor/CESSB update): a real
    /// request, since compressing or CESSB-shaping an already-precisely-
    /// tone-encoded digital-mode signal (FT8 and similar) would distort
    /// exactly the amplitude/timing relationships those modes decode,
    /// not just make TX audio "sound different" the way it does on
    /// voice modes.
    pub fn is_digital(self) -> bool {
        matches!(self, Mode::Digu | Mode::Digl)
    }
}

pub const ALL_MODES: [Mode; 13] = [
    Mode::Lsb,
    Mode::Usb,
    Mode::Dsb,
    Mode::Cwl,
    Mode::Cwu,
    Mode::Fmn,
    Mode::Am,
    Mode::Digu,
    Mode::Spec,
    Mode::Digl,
    Mode::Sam,
    Mode::Drm,
    Mode::Wfm,
];

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Lsb => "LSB",
            Mode::Usb => "USB",
            Mode::Dsb => "DSB",
            Mode::Cwl => "CWL",
            Mode::Cwu => "CWU",
            Mode::Fmn => "FM",
            Mode::Am => "AM",
            Mode::Digu => "DIGU",
            Mode::Spec => "SPEC",
            Mode::Digl => "DIGL",
            Mode::Sam => "SAM",
            Mode::Drm => "DRM",
            Mode::Wfm => "WFM",
        }
    }
}

/// CW audio pitch (Hz) that Mode::Cwl/Cwu's passband is centered on --
/// shared with main.rs's click-to-tune handling (see resolve_tune's own
/// doc comment) so a click on the spectrum/waterfall in CW mode lands
/// the clicked signal centered in the filter rather than at the dial
/// frequency itself (which would put it right at the passband's edge).
///
/// Adjustable via Settings -> CW -> CW Pitch (main.rs). A plain global
/// atomic rather than a value threaded through passband_for's own
/// signature: passband_for is called from several places with no
/// common "owner" object to hang a setting off of (this file's own
/// real-time demod thread, tci.rs, tx.rs, main.rs's UI) -- see
/// diversity_gain_db/diversity_phase_deg (radio.rs's RadioSession) for
/// the more typical constructor-injected-Arc<Atomic> pattern this
/// project uses when there IS one common owner. Stored as whole Hz
/// (u32, not a float) since there's no real use for fractional-Hz
/// pitch precision -- default 600Hz matches this project's own
/// historical fixed value, so anyone who's never touched the new
/// setting sees no change.
static CW_PITCH_HZ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(600);

pub fn cw_pitch_hz() -> f64 {
    CW_PITCH_HZ.load(Ordering::Relaxed) as f64
}

/// Clamped to a broad but sane 300-1000Hz range -- outside that isn't a
/// real CW pitch a human would zero-beat to, and passband_for's own
/// math (below) assumes a positive pitch comfortably larger than half
/// the passband width.
pub fn set_cw_pitch_hz(hz: f64) {
    let clamped = hz.round().clamp(300.0, 1000.0) as u32;
    CW_PITCH_HZ.store(clamped, Ordering::Relaxed);
}

/// The CW Audio Peak Filter's (APF) settings, shared by every receiver
/// like the CW pitch above; each receiver only has its own on/off
/// (DemodParams::apf). As Thetis's Settings -> DSP -> Audio -> APF: the
/// filter type, a tune offset from the CW pitch, the bandwidth, and a
/// 0-100 gain that WDSP gets as 10^(gain/200) (0 = unity, 100 = +10 dB).
/// Defaults are Thetis's: Bi-Quad, 150 Hz, no offset, unity gain.
#[derive(Copy, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ApfSettings {
    /// WDSP's SetRXASPCWSelection: 0 Double Pole, 1 Matched, 2 Gaussian,
    /// 3 Bi-Quad.
    pub kind: u8,
    /// Hz from the CW pitch, -250..250.
    pub tune_hz: i32,
    /// Approximate -3 dB bandwidth, 10..150 Hz.
    pub bandwidth_hz: i32,
    /// 0..100, see above.
    pub gain: i32,
}

pub const APF_KINDS: [&str; 4] = ["Double Pole", "Matched", "Gaussian", "Bi-Quad"];

impl ApfSettings {
    pub const DEFAULT: Self = Self { kind: 3, tune_hz: 0, bandwidth_hz: 150, gain: 0 };

    pub fn clamped(self) -> Self {
        Self {
            kind: self.kind.min(3),
            tune_hz: self.tune_hz.clamp(-250, 250),
            bandwidth_hz: self.bandwidth_hz.clamp(10, 150),
            gain: self.gain.clamp(0, 100),
        }
    }
}

impl Default for ApfSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

static APF_SETTINGS: Mutex<ApfSettings> = Mutex::new(ApfSettings::DEFAULT);

pub fn apf_settings() -> ApfSettings {
    *APF_SETTINGS.lock().unwrap()
}

pub fn set_apf_settings(s: ApfSettings) {
    *APF_SETTINGS.lock().unwrap() = s.clamped();
}

/// One manual notch (Thetis's TNF notches): an RF frequency -- what the
/// VFO shows, transverter included -- and a width, both Hz. It stays at
/// that frequency whatever the receiver is tuned to.
#[derive(Copy, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Notch {
    pub frequency_hz: f64,
    pub width_hz: f64,
}

/// The manual notches and TNF, Thetis's master switch for them, shared
/// by every receiver as in Thetis. `generation` moves on every change, so
/// each receiver's thread reloads WDSP's notch list only then.
struct NotchState {
    generation: u64,
    tnf: bool,
    notches: Vec<Notch>,
}

static NOTCHES: Mutex<NotchState> = Mutex::new(NotchState { generation: 0, tnf: false, notches: Vec::new() });

/// Most notches kept -- WDSP's notch list holds 1024; this is plenty.
pub const MAX_NOTCHES: usize = 64;

pub fn notches() -> Vec<Notch> {
    NOTCHES.lock().unwrap().notches.clone()
}

pub fn set_notches(notches: Vec<Notch>) {
    let mut s = NOTCHES.lock().unwrap();
    s.notches = notches;
    s.notches.truncate(MAX_NOTCHES);
    s.generation += 1;
}

pub fn tnf() -> bool {
    NOTCHES.lock().unwrap().tnf
}

pub fn set_tnf(on: bool) {
    let mut s = NOTCHES.lock().unwrap();
    if s.tnf != on {
        s.tnf = on;
        s.generation += 1;
    }
}

/// Auto AGC's offset (Thetis's "Auto AGC" offset, Setup -> AGC/ALC): the
/// AGC threshold is put this many dB above the noise floor. Shared by
/// every receiver, -60..60, default 20 as Thetis's.
static AGC_AUTO_OFFSET_DB: Mutex<f64> = Mutex::new(DEFAULT_AGC_AUTO_OFFSET_DB);
pub const DEFAULT_AGC_AUTO_OFFSET_DB: f64 = 20.0;
pub const AGC_AUTO_OFFSET_RANGE: (f64, f64) = (-60.0, 60.0);

pub fn agc_auto_offset_db() -> f64 {
    *AGC_AUTO_OFFSET_DB.lock().unwrap()
}

pub fn set_agc_auto_offset_db(db: f64) {
    *AGC_AUTO_OFFSET_DB.lock().unwrap() = db.clamp(AGC_AUTO_OFFSET_RANGE.0, AGC_AUTO_OFFSET_RANGE.1);
}

/// The noise floor of a receiver's spectrum, for Auto AGC -- Thetis's
/// display.cs processNoiseFloor: each frame averages (in power) the
/// pixels less than 2 dB above the current estimate, and moves the
/// estimate halfway to that; with too few such pixels (under 15%) the
/// estimate creeps up 1 dB a frame instead. What's reported follows that
/// with a 2 s attack. After a retune it "fast attacks" for a second and
/// reports nothing until that's over.
struct NoiseFloor {
    average_db: f32,
    reported_db: f32,
    fast_until: Option<std::time::Instant>,
}

impl NoiseFloor {
    const ATTACK_S: f32 = 2.0;
    const FAST_ATTACK: Duration = Duration::from_secs(1);

    fn new() -> Self {
        let mut nf = Self { average_db: -200.0, reported_db: -200.0, fast_until: None };
        nf.restart();
        nf
    }

    fn restart(&mut self) {
        self.fast_until = Some(std::time::Instant::now() + Self::FAST_ATTACK);
    }

    /// One spectrum frame, dB per pixel, of `fps` a second. The floor
    /// once it's settled.
    fn update(&mut self, pixels: &[f32], fps: f32) -> Option<f32> {
        // The analyzer's edges roll off; leave them out as the spectrum's
        // own Auto Low does.
        let edge = pixels.len() / 20;
        let body = &pixels[edge..pixels.len() - edge];
        if body.is_empty() {
            return None;
        }
        let fast = match self.fast_until {
            Some(t) if std::time::Instant::now() < t => true,
            Some(_) => {
                self.fast_until = None;
                false
            }
            None => false,
        };
        if fast {
            // Thetis climbs 3 dB a frame from where it was; at this
            // file's 10 frames a second that's too slow to settle within
            // the fast attack, so start from the quietest 15% instead.
            let mut sorted: Vec<f32> = body.iter().copied().filter(|v| v.is_finite()).collect();
            if sorted.is_empty() {
                return None;
            }
            sorted.sort_by(|a, b| a.total_cmp(b));
            let low = &sorted[..(sorted.len() * 3 / 20).max(1)];
            let power = low.iter().map(|v| 10f32.powf(v / 10.0)).sum::<f32>() / low.len() as f32;
            self.average_db = 10.0 * (power + 1e-30).log10();
            self.reported_db = self.average_db;
            return None;
        }
        let limit = self.average_db + 2.0;
        let (mut sum, mut count) = (0f32, 0usize);
        for &v in body {
            if v < limit {
                sum += 10f32.powf(v / 10.0);
                count += 1;
            }
        }
        if count > 0 && count >= body.len() * 3 / 20 {
            let mean = sum / count as f32;
            let old = 10f32.powf(self.average_db / 10.0);
            self.average_db = 10.0 * ((mean + old) * 0.5 + 1e-30).log10();
        } else {
            self.average_db += 1.0;
        }
        self.average_db = self.average_db.clamp(-200.0, 200.0);
        let frames = (fps * Self::ATTACK_S) as i32 + 1;
        self.reported_db -= (self.reported_db - self.average_db) / frames as f32;
        Some(self.reported_db)
    }
}

/// The AGC gain (WDSP's Top, dB) that puts the AGC threshold at
/// `thresh_db`, a spectrum pixel's level -- WDSP's own SetRXAAGCThresh
/// formula (wcpAGC.c), done here because that call overwrites the same
/// max_gain SetRXAAGCTop sets (see SpectrumAnalyzer::demod). Its
/// noise_offset scales a bin's level to the AGC's bandwidth, the
/// passband; this file's pixels are WDSP's per-bin levels plus its
/// NormOneHz term 10*log10(fft_size / (pixels*zoom)) (SetDisplaySampleRate
/// is pixels*zoom), so the FFT size cancels and a pixel's "bin" is
/// sample_rate / (pixels*zoom) wide. Clamped as Thetis's
/// setAGCThresholdPoint, to this file's 0..120.
fn agc_top_for_threshold(thresh_db: f64, passband_hz: f64, pixels_wide: f64, sample_rate: f64, slope_db: i32) -> f64 {
    // create_wcpagc's out_targ 1.0 with n_tau 4 (RXA.c), and
    // SetRXAAGCSlope's var_gain.
    let out_target = (1.0 - (-4.0f64).exp()) * 0.9999;
    let var_gain = 10f64.powf(slope_db as f64 / 200.0);
    let noise_offset = 10.0 * (passband_hz.abs().max(1.0) * pixels_wide / sample_rate).log10();
    (20.0 * (out_target / var_gain).log10() - thresh_db - noise_offset).clamp(0.0, 120.0)
}

/// Computes passband edges (Hz, relative to the tuned/dial frequency)
/// from mode + a single "width" control. This is our own UI convention,
/// not a WDSP requirement -- WDSP just takes whatever edges it's given
/// via RXASetPassband, so these numbers are a design choice, tuned to
/// match roughly what other ham SDR software defaults to.
pub fn passband_for(mode: Mode, width_hz: f64) -> (f64, f64) {
    passband_with_low_cut(mode, width_hz, None)
}

/// The modes whose filter has a low cut of its own (the edge nearest the
/// carrier): the sidebands. AM, FM and DSB are symmetric about the
/// carrier, CW is centred on the pitch.
pub fn has_low_cut(mode: Mode) -> bool {
    matches!(mode, Mode::Lsb | Mode::Usb | Mode::Digl | Mode::Digu)
}

/// The low cut when none is set (DemodParams::low_cut_hz None): 150 Hz
/// for SSB (less for a very narrow filter), 0 for digital modes (real
/// request: the QO-100 high-speed modem uses the whole audio passband).
pub fn default_low_cut_hz(mode: Mode, width_hz: f64) -> f64 {
    match mode {
        Mode::Lsb | Mode::Usb => 150.0_f64.min(width_hz.max(50.0) * 0.1),
        _ => 0.0,
    }
}

/// The narrowest a low cut leaves the filter (Hz): it goes up to this far
/// below the width -- for a narrow digital-mode filter high in the audio
/// passband (REAL REQUEST 2026-12-15; it stopped at 1000 Hz).
pub const LOW_CUT_MIN_WIDTH_HZ: f64 = 100.0;

/// passband_for with a low cut (Hz from the carrier, see has_low_cut):
/// None for the mode's default. Kept at least LOW_CUT_MIN_WIDTH_HZ inside
/// the width.
/// REAL REQUEST (2026-12-15): TCI's rx_filter_band set only the far edge
/// -- Thetis sets both, and ThetisLink expects it to.
pub fn passband_with_low_cut(mode: Mode, width_hz: f64, low_cut_hz: Option<f64>) -> (f64, f64) {
    let width_hz = width_hz.max(50.0);
    let low_cut = low_cut_hz
        .unwrap_or_else(|| default_low_cut_hz(mode, width_hz))
        .clamp(0.0, (width_hz - LOW_CUT_MIN_WIDTH_HZ).max(0.0));
    match mode {
        Mode::Lsb => (-width_hz, -low_cut),
        Mode::Usb => (low_cut, width_hz),
        // RX, TX and the passband shading alike, since they all come
        // from here.
        Mode::Digl => (-width_hz, -low_cut),
        Mode::Digu => (low_cut, width_hz),
        Mode::Dsb | Mode::Am | Mode::Sam | Mode::Drm | Mode::Spec | Mode::Fmn => {
            (-width_hz, width_hz)
        }
        Mode::Cwl => {
            let pitch = cw_pitch_hz();
            (-(pitch + width_hz / 2.0), -(pitch - width_hz / 2.0))
        }
        Mode::Cwu => {
            let pitch = cw_pitch_hz();
            (pitch - width_hz / 2.0, pitch + width_hz / 2.0)
        }
        // A broadcast station's channel, whatever the width control
        // says: wfm.rs filters it, not WDSP.
        Mode::Wfm => (-WFM_HALF_CHANNEL_HZ, WFM_HALF_CHANNEL_HZ),
    }
}

/// Half a broadcast FM channel (Hz): the passband shown for Mode::Wfm.
pub const WFM_HALF_CHANNEL_HZ: f64 = 100_000.0;

/// The TX filter's passband: passband_for's (the RX filter's) with no
/// `filter` of its own -- Settings -> TX -> TX Filter's "Use RX filter" --
/// else that filter's `(low, high)` audio edges, Hz, placed for the mode:
/// as they are for USB and DIGU, mirrored below the carrier for LSB and
/// DIGL, and +/-high for AM, SAM, DSB, FM and DRM (both sidebands; low
/// cut only matters with one). CW keeps the RX filter's: its carrier is
/// generated, not filtered, so there's nothing to shape.
pub fn tx_passband_for(mode: Mode, width_hz: f64, low_cut_hz: Option<f64>, filter: Option<(f64, f64)>) -> (f64, f64) {
    let Some((low, high)) = filter else { return passband_with_low_cut(mode, width_hz, low_cut_hz) };
    let high = high.max(low + 50.0);
    match mode {
        Mode::Usb | Mode::Digu | Mode::Spec => (low, high),
        Mode::Lsb | Mode::Digl => (-high, -low),
        Mode::Dsb | Mode::Am | Mode::Sam | Mode::Drm | Mode::Fmn => (-high, high),
        Mode::Cwl | Mode::Cwu => passband_for(mode, width_hz),
        // Never transmitted: tx.rs sends WFM as FM (see tx_mode).
        Mode::Wfm => passband_for(Mode::Fmn, width_hz.min(max_width_hz(Mode::Fmn))),
    }
}

/// The widest the filter width control goes for `mode` (Hz). FM gets
/// 8 kHz (+/-8 kHz) for wide VHF/UHF FM; everything else stops at 5 kHz
/// so the slider stays fine enough for CW and SSB.
pub fn max_width_hz(mode: Mode) -> f64 {
    match mode {
        Mode::Fmn => 8000.0,
        _ => 5000.0,
    }
}

/// Reasonable default filter width (Hz) per mode, used to initialize the
/// UI's width slider.
pub fn default_width_hz(mode: Mode) -> f64 {
    match mode {
        Mode::Cwl | Mode::Cwu => 200.0,
        Mode::Digu | Mode::Digl => 2400.0,
        Mode::Lsb | Mode::Usb => 2700.0,
        Mode::Fmn => 5000.0,
        Mode::Am | Mode::Dsb | Mode::Sam | Mode::Drm | Mode::Spec => 3000.0,
        Mode::Wfm => 5000.0,
    }
}

#[derive(Default)]
pub struct SpectrumDisplay {
    pub spectrum: Vec<f32>,
    pub waterfall_rows: VecDeque<Vec<f32>>,
    pub meter_db: f64,
    /// Mode::Wfm: receiving a stereo pilot (see wfm::WfmDemod::stereo).
    pub wfm_stereo: bool,
    /// Mode::Wfm at a sample rate it can't use (below 192 kHz): silent.
    pub wfm_rate_too_low: bool,
    /// Bumped every time feed() below produces a fresh spectrum trace --
    /// at the Spectrum rate (see set_display_rates), not once per UI
    /// repaint. waterfall_revision does the same for waterfall_rows. The UI compares this against what it last saw
    /// so it only re-clones waterfall_rows and rebuilds/re-uploads the
    /// waterfall texture when there's actually something new, instead
    /// of doing that (the most expensive per-frame UI cost by far) on
    /// every repaint regardless of whether new data arrived.
    pub revision: u64,
    /// Bumped every time a line is added to waterfall_rows, at the
    /// Waterfall rate. The window rebuilds the waterfall's texture only
    /// when it changes.
    pub waterfall_revision: u64,
}

/// Confirmed against the user's own `AGC` enum.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Agc {
    Off = 0,
    Long = 1,
    Slow = 2,
    Medium = 3,
    Fast = 4,
}

impl Agc {
    pub fn label(self) -> &'static str {
        match self {
            Agc::Off => "AGC Off",
            Agc::Long => "AGC Long",
            Agc::Slow => "AGC Slow",
            Agc::Medium => "AGC Medium",
            Agc::Fast => "AGC Fast",
        }
    }

    pub const ALL: [Self; 5] = [Agc::Off, Agc::Long, Agc::Slow, Agc::Medium, Agc::Fast];

    /// The choice on its own, for the main window's AGC menu.
    pub fn name(self) -> &'static str {
        match self {
            Agc::Off => "Off",
            Agc::Long => "Long",
            Agc::Slow => "Slow",
            Agc::Medium => "Medium",
            Agc::Fast => "Fast",
        }
    }
}

/// Noise blanker state. WDSP's ANB ("NB") and NOB ("NB2") are
/// independent DSP objects and technically could both run at once, but
/// other HPSDR software treats them as mutually exclusive -- a single
/// control cycling Off -> NB -> NB2 -> Off -- rather than two
/// independent toggles, so this does the same.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NoiseBlanker {
    Off,
    Nb,
    Nb2,
}

impl Default for NoiseBlanker {
    fn default() -> Self {
        NoiseBlanker::Off
    }
}

impl NoiseBlanker {
    pub fn next(self) -> Self {
        match self {
            NoiseBlanker::Off => NoiseBlanker::Nb,
            NoiseBlanker::Nb => NoiseBlanker::Nb2,
            NoiseBlanker::Nb2 => NoiseBlanker::Off,
        }
    }

    pub const ALL: [Self; 3] = [NoiseBlanker::Off, NoiseBlanker::Nb, NoiseBlanker::Nb2];

    /// The choice on its own, for the main window's NB menu.
    pub fn name(self) -> &'static str {
        match self {
            NoiseBlanker::Off => "Off",
            NoiseBlanker::Nb => "NB",
            NoiseBlanker::Nb2 => "NB2",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NoiseBlanker::Off => "NB: Off",
            NoiseBlanker::Nb => "NB: NB",
            NoiseBlanker::Nb2 => "NB: NB2",
        }
    }
}

/// Noise reduction state -- same mutually-exclusive cycling treatment
/// as NoiseBlanker above, cycling between WDSP's four RXA noise
/// reduction stages: ANR ("NR"), EMNR ("NR2"), and NNR ("NR3" -- WDSP's
/// built-in neural-net noise reduction stage, `nnr.c`/`nnet.c`, with two
/// compiled-in trained models; no external file or vendored library
/// needed). All three live inside the RXA chain, but the same
/// convention (only one active at a time) applies in other HPSDR
/// software, so it's kept here too.
///
/// Prior to the WDSP 2.10 port (2026-09-07), NR3 and NR4 were two
/// separate externally-backed stages -- RNNR (vendored RNNoise,
/// `librnnoise.a`) and SBNR (vendored libspecbleach,
/// `liblibspecbleach.a`) respectively. WDSP 2.10 removed both in favor
/// of the single NNR stage above, so NR4 no longer exists as a distinct
/// mode -- `#[serde(alias)]` on `Nr3` below lets an old saved config
/// that had NR4 selected land on the new merged mode instead of failing
/// to parse.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NoiseReduction {
    Off,
    Nr,
    Nr2,
    #[serde(alias = "Nr4")]
    Nr3,
}

impl Default for NoiseReduction {
    fn default() -> Self {
        NoiseReduction::Off
    }
}

impl NoiseReduction {
    pub fn next(self) -> Self {
        match self {
            NoiseReduction::Off => NoiseReduction::Nr,
            NoiseReduction::Nr => NoiseReduction::Nr2,
            NoiseReduction::Nr2 => NoiseReduction::Nr3,
            NoiseReduction::Nr3 => NoiseReduction::Off,
        }
    }

    pub const ALL: [Self; 4] = [NoiseReduction::Off, NoiseReduction::Nr, NoiseReduction::Nr2, NoiseReduction::Nr3];

    /// The choice on its own, for the main window's NR menu (NNR: see
    /// label below).
    pub fn name(self) -> &'static str {
        match self {
            NoiseReduction::Off => "Off",
            NoiseReduction::Nr => "NR",
            NoiseReduction::Nr2 => "NR2",
            NoiseReduction::Nr3 => "NNR",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NoiseReduction::Off => "NR: Off",
            NoiseReduction::Nr => "NR: NR",
            NoiseReduction::Nr2 => "NR: NR2",
            // Displayed as "NNR" (not "NR3") -- see this enum's own doc
            // comment: the underlying algorithm is WDSP's neural-net NNR
            // stage, a different thing from the old RNNoise-backed NR3
            // this variant name/value is kept for (config compatibility
            // only, see the #[serde(alias = "Nr4")] above) -- the display
            // text shouldn't imply it's still that.
            NoiseReduction::Nr3 => "NR: NNR",
        }
    }
}

/// WDSP's graphic-EQ stage (`eq.c`) offers two fixed band layouts, both
/// confirmed by reading the source directly: a legacy 3-band EQ (preamp +
/// low/mid/high, corners at 150/400/1500/6000Hz -- `SetRXAGrphEQ`/
/// `SetTXAGrphEQ`) and a 10-band EQ (preamp + 10 bands, 32Hz..16kHz --
/// `SetRXAGrphEQ10`/`SetTXAGrphEQ10`). Same layout on both RXA and TXA, so
/// this one enum/struct pair serves both chains (see EqualizerParams).
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EqBandCount {
    Three,
    Ten,
}

impl Default for EqBandCount {
    fn default() -> Self {
        EqBandCount::Three
    }
}

/// Graphic-EQ settings for one WDSP channel (RXA or TXA -- see
/// EqBandCount's doc comment for why one type covers both). Mirrors
/// piHPSDR's own equalizer_menu.c/radio.c defaults and range exactly:
/// disabled, all-zero (flat) gains, dB values -12..15 (WDSP's own
/// SetXXAGrphEQ[10] take `int*`, so gains are whole dB, not fractional).
/// bands_3_db and bands_10_db are kept as two INDEPENDENT arrays (not one
/// reused buffer) so switching band_count back and forth never clobbers
/// whichever mode isn't currently active.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EqualizerParams {
    pub enabled: bool,
    pub band_count: EqBandCount,
    pub preamp_db: i32,
    /// low, mid, high -- see SetRXAGrphEQ's own doc comment in eq.c: WDSP
    /// internally duplicates the low gain onto two adjacent corner
    /// frequencies, this is its own fixed layout, not something to work
    /// around here.
    pub bands_3_db: [i32; 3],
    /// 32/63/125/250/500/1000/2000/4000/8000/16000 Hz, in that order --
    /// WDSP's own fixed 10-band layout (SetRXAGrphEQ10's F[] table).
    pub bands_10_db: [i32; 10],
}

impl Default for EqualizerParams {
    fn default() -> Self {
        Self {
            enabled: false,
            band_count: EqBandCount::default(),
            preamp_db: 0,
            bands_3_db: [0; 3],
            bands_10_db: [0; 10],
        }
    }
}

/// Which WDSP squelch runs for a mode, and its threshold -- piHPSDR's
/// mapping (receiver.c) of one 0-100 level onto WDSP's three squelches:
/// FM noise squelch (FMSQ, threshold 1.0 -> 0.01, exponential), SSB
/// "voice" squelch (SSQL, 0 -> 0.75, linear) and AM carrier-level
/// squelch (AMSQ, -160 -> 0 dB, linear). CW and the digital modes get
/// none: a squelch there chops weak signals a decoder could still use.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Squelch {
    Off,
    Fm(f64),
    Voice(f64),
    Am(f64),
}

impl Squelch {
    pub fn for_mode(mode: Mode, enabled: bool, level: f32) -> Self {
        if !enabled {
            return Squelch::Off;
        }
        let level = level.clamp(0.0, 100.0) as f64;
        match mode {
            Mode::Fmn => Squelch::Fm(10f64.powf(-2.0 * level / 100.0)),
            Mode::Lsb | Mode::Usb | Mode::Dsb => Squelch::Voice(0.0075 * level),
            Mode::Am | Mode::Sam => Squelch::Am(level / 100.0 * 160.0 - 160.0),
            _ => Squelch::Off,
        }
    }

    /// Whether this mode has a squelch at all (for the UI).
    pub fn available(mode: Mode) -> bool {
        Self::for_mode(mode, true, 0.0) != Squelch::Off
    }

    fn apply(self, channel: c_int) {
        unsafe {
            match self {
                Squelch::Fm(t) => wdsp::SetRXAFMSQThreshold(channel, t),
                Squelch::Voice(t) => {
                    wdsp::SetRXASSQLThreshold(channel, t);
                    wdsp::SetRXASSQLTauMute(channel, 0.1);
                    wdsp::SetRXASSQLTauUnMute(channel, 0.1);
                }
                Squelch::Am(t) => wdsp::SetRXAAMSQThreshold(channel, t),
                Squelch::Off => {}
            }
            wdsp::SetRXAFMSQRun(channel, matches!(self, Squelch::Fm(_)) as c_int);
            wdsp::SetRXASSQLRun(channel, matches!(self, Squelch::Voice(_)) as c_int);
            wdsp::SetRXAAMSQRun(channel, matches!(self, Squelch::Am(_)) as c_int);
        }
    }
}

/// AGC Off's gain, dB: +50 was calibrated on a real S9+20 AM station
/// (see the SetRXAAGCFixed call in SpectrumAnalyzer::new) -- a weaker
/// signal needs more, hence the slider.
pub const DEFAULT_AGC_FIXED_DB: f64 = 50.0;
/// Thetis's Fixed Gain range.
pub const AGC_FIXED_DB_RANGE: (f64, f64) = (-20.0, 120.0);

/// The left and right gains for audio pan `pan` (DemodParams::audio_pan,
/// -1.0 left to 1.0 right): WDSP's SetRXAPanelPan law, constant power --
/// the near side stays at full level, the far side falls away to nothing
/// as sin(), both at 1.0 in the middle.
pub fn pan_gains(pan: f32) -> (f32, f32) {
    let p = (pan.clamp(-1.0, 1.0) + 1.0) / 2.0;
    let far = (p * std::f32::consts::PI).sin();
    if p <= 0.5 { (1.0, far) } else { (far, 1.0) }
}

#[derive(Copy, Clone)]
pub struct DemodParams {
    pub mode: Mode,
    pub width_hz: f64,
    /// The filter's low cut, Hz from the carrier, for the modes that have
    /// one (has_low_cut); None for the mode's default (default_low_cut_hz).
    /// Remembered per mode in main.rs, as the width is.
    pub low_cut_hz: Option<f64>,
    pub gain: f32,
    /// The main window's Mute: the speakers get silence -- the sound card,
    /// and the radio's own audio output when RX audio is sent to it
    /// (REAL REQUEST: with output None, radio only, Mute did nothing) --
    /// while Record and every other tap (TCI, the waveform, the CW
    /// decoder) carry on.
    pub muted: bool,
    pub agc: Agc,
    // Units assumed (not confirmed against your reference): attack/decay/
    // hang in milliseconds, top/slope in dB. Tune by ear/meter.
    pub agc_attack_ms: i32,
    pub agc_decay_ms: i32,
    pub agc_hang_ms: i32,
    pub agc_top_db: f64,
    pub agc_slope_db: i32,
    /// Auto AGC (Thetis's): the receiver's thread keeps agc_top_db at
    /// the gain that puts the AGC threshold agc_auto_offset_db() above
    /// the spectrum's noise floor. SpectrumHandle::set_agc_top_db turns
    /// it off, as moving Thetis's AGC-T slider does.
    pub agc_auto: bool,
    /// The gain with AGC Off (WDSP's SetRXAAGCFixed), dB -- Thetis's
    /// "Fixed Gain", which its AGC-T slider sets while AGC is Fixed, as
    /// the AGC Gain slider does here while AGC is Off. Default
    /// DEFAULT_AGC_FIXED_DB.
    pub agc_fixed_db: f64,
    /// NB (ANB) vs. NB2 (NOB) vs. off -- mutually exclusive, see
    /// NoiseBlanker's doc comment. External to the RXA chain: whichever
    /// stage is active runs on the raw ADC-rate IQ before fexchange0,
    /// via xanbEXT/xnobEXT in SpectrumAnalyzer::demod, not through any
    /// RXA Set* call.
    pub noise_blanker: NoiseBlanker,
    /// Shared threshold for both blanker stages. Units/range not
    /// confirmed against your reference -- 20.0 is the value that was
    /// previously hardcoded at channel-creation time; exposed here as
    /// a starting point to tune by ear, same caveat as WIN_TYPE above.
    pub nb_threshold: f64,
    /// NR (ANR) vs. NR2 (EMNR) vs. off -- mutually exclusive, see
    /// NoiseReduction's doc comment. Unlike the blanker, both live
    /// inside the RXA chain itself, so switching is just a Set*Run
    /// call, no extra buffer plumbing needed.
    pub noise_reduction: NoiseReduction,
    /// NR3 (NNR)'s one documented operator control (WDSP Guide Rev
    /// 2.1.0 5.3.20): how far any frequency bin may be attenuated, i.e.
    /// how much genuine received noise is let through. -10.0 (most
    /// noise passed) to -50.0 (max suppression), matching WDSP's own
    /// documented range; default -25.0. Applied regardless of which NR
    /// mode is active (harmless -- WDSP only reads it while NNR is
    /// actually running), same convention as agc_top_db etc. always
    /// being set even when AGC is Off.
    pub nnr_mask_floor_db: f64,
    /// NR3 (NNR)'s model selector: false = Standard (default, ~10% of
    /// one core), true = Premium (~32%, measurably better) -- all
    /// compiled in and already loaded, switching is immediate (WDSP
    /// Guide 5.3.20). In CWL/CWU this picks the CW Standard/Premium
    /// model instead of the voice one (WDSP 2.11).
    pub nnr_premium: bool,
    /// SNB ("Spectral Noise Blanker", WDSP's SNBA stage) -- unlike
    /// NoiseReduction's NR/NR2/NR3, this is an independent toggle
    /// rather than part of that mutually-exclusive cycle: SNB targets
    /// impulsive/broadband noise (clicks, ignition, etc.) while NR
    /// targets steady-state hiss, and real HPSDR clients (piHPSDR,
    /// Thetis) commonly run both at once. Lives inside the RXA chain
    /// like NR does, so this is likewise just a Set*Run call.
    pub snb: bool,
    /// ANF ("Automatic Notch Filter", WDSP's ANF stage) -- an
    /// independent toggle, just like SNB above (its own Set*Run call,
    /// no mutually-exclusive cycle to fold into). Targets a steady
    /// heterodyne/carrier within the passband, not broadband noise.
    pub anf: bool,
    /// CW Audio Peak Filter on/off; it only runs in CWL/CWU, as Thetis's.
    /// Its settings are shared -- see ApfSettings.
    pub apf: bool,
    /// Squelch: on/off and a 0-100 level (0 = open, 100 = tightest),
    /// mapped per mode onto WDSP's three squelches -- see Squelch.
    pub squelch_enabled: bool,
    pub squelch_level: f32,
    /// Binaural ("phasing") RX audio -- when true, RXA's PatchPanel
    /// output stage is left in WDSP's own default mode, producing
    /// genuinely different L/R audio (an intentional SDR stereo-
    /// listening effect) instead of a single duplicated mono channel.
    /// See open()'s own SetRXAPanelBinaural doc comment for the history
    /// of why this defaulted off, and demod()'s for how this is
    /// actually applied. radio-audio-to-radio downmixes to mono
    /// regardless of this setting -- see run()'s own doc comment.
    pub binaural: bool,
    /// Audio pan (balance), -1.0 (left only) to 1.0 (right only), 0.0 the
    /// middle -- the same constant-power law as WDSP's SetRXAPanelPan
    /// (pan_gains), applied in run() to the speakers, Record and TCI, as
    /// Thetis pans its TCI audio too. Not in WDSP itself: the mono taps
    /// (CW decoder, waveform, audio to the radio) take (L+R)/2 and would
    /// lose 6 dB at either end.
    pub audio_pan: f32,
    /// CTUN ("Click to Tune"): when true, the hardware/LO frequency
    /// (lo_frequency_hz below) stays fixed and ctun_offset_hz shifts the
    /// RXA demod chain instead, so the user can pick a different listen
    /// frequency within the same spectrum window without retuning the
    /// radio. Confirmed against a working reference (rustyHPSDR).
    pub ctun: bool,
    /// Offset (Hz) from lo_frequency_hz to the CTUN'd listen frequency.
    /// Only meaningful while ctun is true; ignored (and reset to 0 on
    /// the wire) while false.
    pub ctun_offset_hz: f64,
    /// The actual hardware-tuned (LO) frequency as RF -- the transverter
    /// offset added, as the VFO shows it -- mirrored here every frame
    /// from main.rs's RadioSession/ExtraReceiver state purely so demod()
    /// can pass it to RXANBPSetTuneFrequency, which places the manual
    /// notches (Notch) -- radio.rs/main.rs own the real value, this is
    /// just a read-only copy for the analyzer thread.
    pub lo_frequency_hz: f64,
    /// See EqualizerParams's doc comment. One instance per receiver --
    /// every extra receiver window has its own DemodParams (and thus its
    /// own independent EQ), same as it already has its own AGC/NB/NR.
    pub eq: EqualizerParams,
    /// Spectrum/waterfall zoom (1 = full sample-rate span, higher =
    /// narrower, higher-resolution window) and pan (-1.0 = lowest
    /// frequency the current zoom can reach, +1.0 = highest, 0.0 =
    /// centered on the dial) -- see SpectrumAnalyzer's zoom/pan
    /// reconfigure method for how this actually grows the real FFT size
    /// (not just a visual crop/stretch of a fixed-resolution trace) --
    /// confirmed against piHPSDR/rustyHPSDR's own zoom implementations,
    /// both of which do the same: WDSP itself computes a bigger FFT and
    /// clips/rebins it down to a fixed pixel count, rather than the UI
    /// stretching a fixed-resolution trace.
    pub zoom: i32,
    pub pan: f32,
    /// S-meter/spectrum calibration offset (dB), added directly to
    /// WDSP's own `GetRXAMeter` reading (see SpectrumHandle::start's own
    /// run loop, where this is applied to meter_db) AND to every pixel
    /// of the spectrum/waterfall trace (`GetPixels`, a separate WDSP
    /// readout from the meter -- applied in that same run loop, right
    /// where spectrum/waterfall are read) -- real request, one shared
    /// value for both rather than two independent ones (piHPSDR itself
    /// has a slightly different `display_calibration` alongside its
    /// `meter_calibration`, suggesting the two paths CAN genuinely
    /// differ by a small amount, but this project's own operator chose
    /// the simpler single-control tradeoff).
    ///
    /// A controlled real-hardware test (Elecraft XG2 signal generator,
    /// known 50uV/-73dBm/S9 reference) measured a consistent, real-world
    /// offset on a genuine ANAN-8000DLE, not anything RX-888-specific.
    /// Confirmed this isn't something to guess a default for -- piHPSDR
    /// itself has an identical `meter_calibration` global (radio.c/
    /// receiver.c: `rx->meter=GetRXAMeter(...)+meter_calibration`), with
    /// only ABANDONED, commented-out per-device attempts at hardcoded
    /// values (e.g. "ORION2: +3.0dB", all disabled in its own shipped
    /// defaults) and no exposed UI control to set it at all -- even the
    /// reference project never solved this with a good default. 0.0 (no
    /// correction) here too; a real, live, persisted control (unlike
    /// piHPSDR's) is the actual fix, letting each operator zero it
    /// against their own known reference exactly once, same real-world
    /// methodology as any other S-meter calibration.
    pub meter_calibration_db: f64,
    /// Charly25's own two +18dB gain stages (see RadioSession::
    /// charly25_preamp1/2's doc comments) -- confirmed against
    /// piHPSDR's meter.c/rx_panadapter.c: both subtract a further 18dB
    /// from the displayed level per active stage, ON TOP OF the normal
    /// attenuation-based correction every board already gets, so the
    /// S-meter/spectrum/waterfall read the true antenna-referenced
    /// level regardless of which stage is switched in. Kept as its own
    /// additive field rather than folded into meter_calibration_db
    /// above so toggling a Charly25 stage never alters that slider's
    /// own persisted, user-set value -- same "live-computed, never
    /// written back into any saved calibration number" approach as the
    /// reference itself (recomputed from the live checkboxes every
    /// draw, never persisted as a combined number). Only ever set true
    /// on the MAIN receiver (RadioSession::filter_board/charly25_*'s
    /// own doc comments -- a board-wide ADC0 property, not a per-extra-
    /// receiver one); every extra receiver's own DemodParams keeps
    /// these false.
    pub charly25_preamp1: bool,
    pub charly25_preamp2: bool,
    /// Added to the spectrum/waterfall and S-meter, like the Charly25
    /// offset above, so they read the same whatever the front end's gain:
    /// on a Pluto -(RF Gain - pluto::DEFAULT_GAIN_DB), set by main.rs
    /// (pluto_rf_gain_offset_db). 0 elsewhere.
    pub rf_gain_offset_db: f64,
}

impl DemodParams {
    /// This receiver's filter edges, Hz from the carrier.
    pub fn passband(&self) -> (f64, f64) {
        passband_with_low_cut(self.mode, self.width_hz, self.low_cut_hz)
    }
}

impl Default for DemodParams {
    fn default() -> Self {
        let mode = Mode::Usb;
        Self {
            mode,
            width_hz: default_width_hz(mode),
            low_cut_hz: None,
            // WDSP's RXA output is much hotter than typical audio-app
            // expectations (e.g. WSJT-X) -- starting well below unity.
            gain: 0.3,
            muted: false,
            // Off by default: AGC pumping works against the steady
            // levels digital-mode decoders like WSJT-X expect.
            agc: Agc::Off,
            agc_attack_ms: 2,
            agc_decay_ms: 250,
            agc_hang_ms: 500,
            // ROOT CAUSE FIX for a real report: AGC ON produced heavily
            // clipped audio (WAV analysis: 40-92% of samples pinned at
            // full scale) -- confirmed via controlled recordings to be
            // board-AGNOSTIC (reproduced identically on a real HL2 with
            // the same FT8 signal, not just RX-888), so the bug wasn't
            // in either board's own IQ scaling -- it was this default.
            // 100.0 was NEVER actually matching the reference this
            // control's own doc comment (main.rs's "AGC Gain" slider)
            // claims to mirror: piHPSDR's receiver.c initializes
            // `rx->agc_gain` to 80.0, not 100.0 -- 20dB (10x) less
            // maximum AGC gain. Corrected to match that reference
            // exactly rather than the untraceable 100.0 this project
            // had been carrying.
            agc_top_db: 80.0,
            agc_slope_db: 35,
            agc_auto: false,
            agc_fixed_db: DEFAULT_AGC_FIXED_DB,
            // NB/NR off by default, same reasoning as AGC above --
            // these reshape the signal in ways that can surprise a
            // user who didn't ask for them; opt-in from the main panel.
            noise_blanker: NoiseBlanker::Off,
            nb_threshold: 20.0,
            noise_reduction: NoiseReduction::Off,
            nnr_mask_floor_db: -25.0,
            nnr_premium: false,
            snb: false,
            anf: false,
            apf: false,
            squelch_enabled: false,
            squelch_level: 30.0,
            binaural: false,
            audio_pan: 0.0,
            ctun: false,
            ctun_offset_hz: 0.0,
            lo_frequency_hz: 0.0,
            eq: EqualizerParams::default(),
            zoom: 1,
            pan: 0.0,
            meter_calibration_db: 0.0,
            charly25_preamp1: false,
            charly25_preamp2: false,
            rf_gain_offset_db: 0.0,
        }
    }
}

// ~1 second of 48kHz stereo audio -- generous enough to absorb jitter
// between the demod thread and the audio callback without much latency.
// Deliberately small (~150ms of interleaved stereo at 48kHz) -- same
// reasoning as IQ_BUFFER_CAPACITY in radio.rs: this FIFO has no
// catch-up mechanism, so any backlog becomes permanent added latency
// between what's on screen and what's heard, rather than self-
// correcting. A small cap bounds worst-case audio delay directly.
const AUDIO_BUFFER_CAPACITY: usize = 14_400;

/// Audio for the radio's own audio output: (left, right) pairs at 48 kHz,
/// as the speakers get them -- Audio Pan and binaural included (REAL
/// REPORT: Pan did nothing there while this was mono). Both P1 and P2
/// carry a left and a right sample.
pub type RadioAudioQueue = Arc<Mutex<VecDeque<(f32, f32)>>>;

/// Extra receivers' audio for the radio's own audio output (REAL
/// REQUEST): the radio takes one stream, RadioSession::rx_audio_to_radio,
/// which the main receiver fills; it mixes in the audio of each extra
/// receiver whose "Send audio to radio" is on. Each extra receiver fills
/// its own queue as the main one does (its own Audio Gain, Mute and
/// lowpass), at the same 48 kHz from the same radio clock, but on its own
/// thread, so a little is kept in hand (RADIO_MIX_PRIME) to ride over the
/// two threads' chunks arriving at different moments, and anything beyond
/// RADIO_MIX_MAX is dropped so it can't fall behind. Shared through
/// RadioSession::radio_audio_mix.
#[derive(Default)]
pub struct RadioAudioMix {
    sources: Mutex<Vec<RadioAudioSource>>,
}

struct RadioAudioSource {
    id: usize,
    queue: RadioAudioQueue,
    enabled: Arc<AtomicBool>,
    /// Holding RADIO_MIX_PRIME and playing; cleared when it runs dry or
    /// is switched off, so it fills up again before playing.
    primed: bool,
}

/// 50 ms at 48 kHz.
const RADIO_MIX_PRIME: usize = 2_400;
/// 150 ms: more than this queued is trimmed back to RADIO_MIX_PRIME.
const RADIO_MIX_MAX: usize = 7_200;

/// Takes an extra receiver out of RadioAudioMix when it closes.
pub struct RadioAudioMixEntry {
    mix: Arc<RadioAudioMix>,
    id: usize,
}

impl Drop for RadioAudioMixEntry {
    fn drop(&mut self) {
        self.mix.sources.lock().unwrap().retain(|s| s.id != self.id);
    }
}

impl RadioAudioMix {
    /// Adds receiver `id`'s queue, mixed in while `enabled`; it stays in
    /// until the returned entry is dropped.
    pub fn add(self: &Arc<Self>, id: usize, queue: RadioAudioQueue, enabled: Arc<AtomicBool>) -> RadioAudioMixEntry {
        let mut sources = self.sources.lock().unwrap();
        sources.retain(|s| s.id != id);
        sources.push(RadioAudioSource { id, queue, enabled, primed: false });
        RadioAudioMixEntry { mix: Arc::clone(self), id }
    }

    /// Adds the next `out.len()` samples of every playing source into
    /// `out`, clamped.
    fn mix_into(&self, out: &mut [(f32, f32)]) {
        let mut sources = self.sources.lock().unwrap();
        if sources.is_empty() {
            return;
        }
        for src in sources.iter_mut() {
            if !src.enabled.load(Ordering::Relaxed) {
                src.primed = false;
                continue;
            }
            let mut q = src.queue.lock().unwrap();
            if !src.primed && q.len() < RADIO_MIX_PRIME {
                continue;
            }
            if !src.primed || q.len() > RADIO_MIX_MAX {
                let excess = q.len() - RADIO_MIX_PRIME;
                q.drain(..excess);
                src.primed = true;
            }
            for s in out.iter_mut() {
                match q.pop_front() {
                    Some((l, r)) => {
                        s.0 += l;
                        s.1 += r;
                    }
                    None => {
                        src.primed = false;
                        break;
                    }
                }
            }
        }
        for s in out.iter_mut() {
            *s = (s.0.clamp(-1.0, 1.0), s.1.clamp(-1.0, 1.0));
        }
    }
}

/// Capacity for waveform_out specifically -- NOT shared with
/// AUDIO_BUFFER_CAPACITY above, deliberately: that constant is sized
/// small on purpose (its own doc comment: backlog there is real added
/// playback latency), but waveform_out is a display-only, never-drained
/// peek tap where a longer window is purely cosmetic (a real report:
/// the default ~200ms window felt too fast/frantic; longer shows more
/// history per frame so it reads as calmer without changing anything
/// about actual audio latency). ~750ms at 48kHz -- must be at least
/// main.rs's WAVEFORM_WINDOW_SAMPLES.
const WAVEFORM_TAP_CAPACITY: usize = 36_000;

/// Two cascaded single-pole lowpass stages (~12dB/octave) -- see run()'s
/// doc comment on radio_audio_lpf for why this exists at all and how the
/// 4kHz cutoff was chosen/verified. `feed` is called once per audio
/// sample; state persists across calls (owned by run()'s loop for the
/// life of the SpectrumHandle).
struct RxAudioLowpass {
    alpha: f32,
    y1: f32,
    y2: f32,
}

impl RxAudioLowpass {
    const CUTOFF_HZ: f32 = 4_000.0;

    fn new(sample_rate_hz: f32) -> Self {
        let alpha = 1.0 - (-2.0 * std::f32::consts::PI * Self::CUTOFF_HZ / sample_rate_hz).exp();
        Self { alpha, y1: 0.0, y2: 0.0 }
    }

    fn feed(&mut self, x: f32) -> f32 {
        self.y1 += self.alpha * (x - self.y1);
        self.y2 += self.alpha * (self.y1 - self.y2);
        self.y2
    }
}

/// ROOT CAUSE FIX (2026-09-21): WDSP's plain AM detector (`amd.c` mode 0)
/// is a literal envelope, `sqrt(I^2+Q^2)` -- inherently unipolar (never
/// negative) and never DC-corrected anywhere in RXA's own chain (traced
/// through WDSP's `xrxa` -- no DC-removal stage exists between `xamd`
/// and the final output). A real recording proved this isn't just a
/// gain-scaling problem: even after fixing AGC-Off's hidden fixed gain
/// (see SetRXAAGCFixed's own doc comment above) so the level LOOKED
/// reasonable on paper (~-13 to -15dBFS RMS, no clipping), the user
/// still heard it as "very quiet" on real headphones. FFT on that exact
/// "clean" segment showed why: ~84M of RMS-squared energy sat in the
/// 0-20Hz band alone, vs. ~1.8M total across the entire 300-3000Hz voice
/// band -- the segment's overall RMS (~6000-7200) was almost entirely
/// the constant carrier-level DC pedestal (segment mean ~5763, nearly
/// identical to its RMS), not audible content. Headphones/speakers can't
/// reproduce true DC at all, so a human listener only ever heard the
/// small leftover AC sliver riding on top of a very loud-on-paper, but
/// silent-in-reality, DC level -- meanwhile that same DC pedestal was
/// eating most of the headroom budget before the app's own
/// `.clamp(-1.0, 1.0)`, making the signal look far closer to clipping
/// than the real audio content ever justified.
///
/// A gentle one-pole DC blocker (`y[n] = x[n] - x[n-1] + R*y[n-1]`)
/// removes exactly that pedestal (cutoff ~(1-R)*fs/2*pi, a few Hz at
/// R=0.9995) while leaving normal audio content untouched -- standard
/// practice in any audio chain that might carry a DC offset. Applied
/// generically to every mode (not just AM) since it's a no-op on modes
/// that are already zero-mean (SSB/CW/digital), and applied to the RAW
/// l/r samples right out of WDSP -- upstream of Audio Gain, the clamp,
/// and every consumer tap (waveform/CW decoder/local speaker/TCI/
/// radio-audio) -- so none of them keep seeing this non-audio DC
/// component eating their own headroom or amplitude budget.
struct DcBlocker {
    r: f32,
    x1: f32,
    y1: f32,
}

impl DcBlocker {
    const R: f32 = 0.9995;

    fn new() -> Self {
        Self { r: Self::R, x1: 0.0, y1: 0.0 }
    }

    fn feed(&mut self, x: f32) -> f32 {
        let y = x - self.x1 + self.r * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

// Same "small, bounded, drop-oldest" reasoning as AUDIO_BUFFER_CAPACITY
// above -- a TCI client that isn't draining fast enough (or isn't
// streaming at all) shouldn't cause unbounded growth here. Sized more
// generously than the audio buffer since this carries raw wideband IQ,
// which can be at a much higher rate than the fixed 48kHz audio output
// (up to whatever the receiver's actual sample rate is).
const IQ_OUT_CAPACITY: usize = 200_000;

struct SpectrumAnalyzer {
    channel: i32,
    iq_scratch: Vec<f64>,
    spectrum_pixels: Vec<f32>,
    waterfall_pixels: Vec<f32>,
    demod_iq_scratch: Vec<f64>,
    /// Second IQ-rate scratch buffer, used to ping-pong the two noise
    /// blanker stages (xanbEXT/xnobEXT) ahead of fexchange0, rather
    /// than calling either in-place -- their in-place behavior isn't
    /// confirmed, so this avoids relying on it (see demod() below).
    nb_scratch: Vec<f64>,
    demod_audio_scratch: Vec<f64>,
    last_mode: Option<Mode>,
    last_passband: Option<(f64, f64)>,
    last_agc: Option<Agc>,
    last_agc_params: Option<(i32, i32, i32, f64, i32)>,
    last_agc_fixed_db: Option<f64>,
    last_nb_enabled: Option<NoiseBlanker>,
    last_nb_threshold: Option<f64>,
    last_nr_enabled: Option<NoiseReduction>,
    last_nnr_params: Option<(f64, c_int)>,
    last_snb_enabled: Option<bool>,
    last_anf_enabled: Option<bool>,
    /// What the APF was last set to: run, (kind, centre Hz, bandwidth,
    /// gain) -- see ApfSettings.
    last_apf: Option<(bool, u8, f64, f64, f64)>,
    /// NotchState::generation last loaded into WDSP.
    last_notch_generation: Option<u64>,
    last_squelch: Option<Squelch>,
    last_binaural: Option<bool>,
    last_ctun: Option<bool>,
    last_ctun_offset: Option<f64>,
    last_lo_frequency: Option<f64>,
    last_eq: Option<EqualizerParams>,
    /// Edge-triggered diagnostic state for fexchange0's error out-param
    /// -- see its doc comment in demod() for why this exists and why
    /// it's edge- rather than every-call-triggered.
    last_fexchange_error: Option<bool>,
    /// See set_zoom_pan's doc comment. Initialized to Some(1)/Some(0.0)
    /// (matching what open()'s own SetAnalyzer call already configures),
    /// not None, so the very first set_zoom_pan(1, 0.0, ..) call from
    /// run()'s loop is correctly seen as a no-op rather than redundantly
    /// reconfiguring the analyzer to the same values it already has.
    last_zoom: Option<i32>,
    last_pan: Option<f32>,
    /// The analyzer's frame rate, as last set up (see set_zoom_pan).
    last_fps: Option<u32>,
    /// The receiver's sample rate, for Mode::Wfm's own demodulator.
    sample_rate: i32,
    /// Mode::Wfm's demodulator (wfm.rs), made for the de-emphasis in
    /// `wfm_deemphasis_us`; None there means the rate can't carry WFM.
    wfm: Option<crate::wfm::WfmDemod>,
    wfm_deemphasis_us: Option<u32>,
    /// The last block went through wfm.rs, not WDSP (meter_db).
    wfm_active: bool,
}

impl SpectrumAnalyzer {
    fn open(channel: i32, sample_rate: i32) -> Self {
        // Acquired BEFORE the wisdom-generation pass below, not just
        // around OpenChannel -- see wdsp_sys::SETUP_LOCK's doc comment.
        // Wisdom generation on a fresh machine/config can itself run
        // long enough for a concurrent TXA channel's own OpenChannel
        // call (tx.rs's TxProcessor::open, started unconditionally
        // alongside RX at initial connect) to land in the middle of it
        // if this guard were taken any later, which is exactly what
        // produced a real "double free or corruption (!prev)" crash on
        // first launch.
        let _setup_guard = wdsp::SETUP_LOCK.lock().unwrap();

        static WISDOM_LOADED: std::sync::Once = std::sync::Once::new();
        WISDOM_LOADED.call_once(|| {
            // FFTW plan computation for large transforms (our analyzer
            // goes up to 262144 points) can be genuinely slow unless
            // it's loading cached "wisdom" instead of measuring fresh.
            // This is likely the real cause of the slow startup/restart
            // -- called once per process, before any OpenChannel, using
            // a persistent (not temp) directory so the cache built up
            // on one run actually speeds up the next one too. First run
            // ever on a given machine may still be slow while wisdom is
            // first computed; subsequent runs should be much faster.
            // See config::settings_dir's doc comment -- shared, platform-
            // correct settings directory logic (this used to duplicate
            // an $HOME/.config-only version of the same thing here).
            if let Some(settings) = crate::config::settings_dir() {
                let dir = settings.join("wdsp_wisdom");
                if std::fs::create_dir_all(&dir).is_ok() {
                    // WDSPwisdom appends "wdspWisdom01" straight onto the
                    // string with no separator, so it needs a trailing one
                    // (join("") adds '/' or '\' per platform). Without it
                    // the file landed beside the folder as
                    // "wdsp_wisdomwdspWisdom01". Move any such file into
                    // the folder so existing users don't re-plan FFTs.
                    let stray = settings.join("wdsp_wisdomwdspWisdom01");
                    let wanted = dir.join("wdspWisdom01");
                    if stray.is_file() && !wanted.exists() {
                        let _ = std::fs::rename(&stray, &wanted);
                    }
                    let dir = dir.join("");
                    if let Ok(cstring) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) {
                        // WDSP 2.11: -1 means the path was rejected and no
                        // wisdom was loaded or built.
                        if unsafe { wdsp::WDSPwisdom(cstring.as_ptr()) } < 0 {
                            eprintln!("WDSPwisdom: path rejected, no FFTW wisdom loaded");
                        }
                    }
                }
            }
        });

        // _setup_guard (acquired above, before the wisdom pass) stays
        // held through this whole OpenChannel/SetAnalyzer/SetDisplay*
        // sequence too, until this function returns -- see its
        // acquisition above for why. Each channel's own steady-state
        // feed()/demod() loop afterward is untouched by this lock and
        // continues to run fully concurrently, matching the fact that
        // multiple receivers work fine together once they're all past
        // this one-time setup.

        unsafe {
            wdsp::OpenChannel(
                channel,
                BUFFER_SIZE as i32,
                RXA_FFT_SIZE,
                sample_rate,
                DSP_RATE,
                OUTPUT_RATE,
                0, // type: RXA
                1, // state: running
                0.010,
                0.025,
                0.0,
                0.010,
                // bfo: fexchange0 waits for WDSP's worker thread, as
                // Thetis and piHPSDR do. With 0 a late worker meant a
                // block of zeros and the real audio block lost.
                1,
            );
            // Belt-and-suspenders: OpenChannel's input_samplerate param
            // may only be initial setup, with the resampler itself not
            // actually (re)configured until this explicit call. Without
            // it, audio at any rate other than 48kHz (where no
            // resampling is needed anyway) came out distorted --
            // consistent with the resampler running uninitialized.
            wdsp::SetInputSamplerate(channel, sample_rate);

            // ROOT CAUSE FIX: RXA's PatchPanel output stage defaults to
            // "binaural" mode (confirmed via the WDSP Guide: fexchange0's
            // "out" buffer is documented as interleaved I/Q even for
            // audio, and SetRXAPanelCopy/SetRXAPanelBinaural's own
            // documented default is copy=0/bin=1, i.e. binaural -- I and
            // Q are genuinely DIFFERENT audio content by design, an
            // intentional SDR "phasing" stereo-listening effect, not a
            // duplicated mono signal). demod()'s output was previously
            // read assuming I and Q were interchangeable/duplicate mono
            // -- confirmed via a real packet capture of the RX-audio-to-
            // radio feature that they are not (a strong near-Nyquist
            // artifact from treating two genuinely different interleaved
            // channels as one flat stream), and averaging them (a first
            // attempted fix) also sounded wrong, since averaging two
            // signals with a real phase/content relationship isn't the
            // same as them being identical. At the time this project had
            // no UI for binaural listening, and every consumer (local
            // playback, TCI, radio-audio) expected a single real mono
            // channel -- forcing monaural mode at the source (copy I to
            // Q) was the fix.
            //
            // UPDATE: binaural listening is now a real, user-toggleable
            // feature (DemodParams::binaural) -- see demod()'s own
            // per-frame SetRXAPanelBinaural call (mirrors every other
            // dynamic Set*Run toggle in this file) for where it's
            // actually controlled now. This call just establishes the
            // same off-by-default startup state DemodParams::binaural's
            // own Default already implies, before the first demod() call
            // takes over -- radio-audio (the one consumer that still
            // always wants mono, on purpose -- see run()'s own handling)
            // downmixes L+R regardless of this setting, so that consumer
            // was never actually dependent on RXA itself staying
            // monaural, only demod()'s OWN interpretation of the buffer
            // was (now fixed to read both slots for real).
            wdsp::SetRXAPanelBinaural(channel, 0);

            // RXA PatchPanel's own gain1 also defaults to 4.0 (per the
            // WDSP Guide's SetRXAPanelGain1 doc: "[default = 4.0]"),
            // i.e. WDSP itself already amplifies the audio 4x before it
            // ever reaches this project's own Audio Gain slider (0.0 to
            // 1.5). Confirmed as a real usability problem via a live
            // report: even the slider's smallest practical values
            // (0.05, 0.01 -- both far below its 0.05 step granularity's
            // natural range) still drove WSJT-X's own level meter to
            // 30-60dB (uncomfortably hot for its recommended ~30-40dB
            // range). Resetting WDSP's own gain to unity here means the
            // Audio Gain slider's already-existing 0.0-1.5 range now
            // covers the actually-useful levels, instead of everything
            // being 4x hotter than the slider implies.
            wdsp::SetRXAPanelGain1(channel, 1.0);

            // Same category of bug as SetRXAPanelGain1 above, for AGC's
            // "Off" mode specifically: create_wcpagc's own default
            // fixed_gain is 1000.0 (+60dB!), applied by WDSP's AGC stage
            // whenever this app's AGC is set to Off/None (WDSP's mode 0
            // is a fixed manual gain, not zero gain -- see wcpAGC.c's
            // mode==0 branch, a plain `out = fixed_gain * in`, no
            // limiting at all). That's applied AFTER the demodulator
            // (xamd runs before xwcpagc in RXA's chain) and BEFORE this
            // app's own Audio Gain slider, so a strong signal with AGC
            // Off got hit with a hidden 60dB boost no UI control here
            // exposes -- confirmed via a real recording on an S9+20
            // broadcast AM station with AGC None: clean audio at Audio
            // Gain -20dB, but the plain AM detector's output (WDSP's
            // amd.c literal `sqrt(I^2+Q^2)`, unipolar/DC-biased with no
            // DC removal in that path) rammed into this app's downstream
            // `.clamp(-1.0, 1.0)` and pinned at positive full-scale for
            // 97-99% of samples at Audio Gain 0dB, not a symmetric
            // clipped waveform -- exactly the "turning gain up gives
            // hardly any audio" symptom, since almost the entire
            // waveform became a flat DC ceiling with only a sliver of
            // real modulation surviving below it.
            //
            // FIRST ATTEMPT reset this to 0dB (unity) -- eliminated the
            // clipping, but a follow-up real recording on the SAME S9+20
            // station at Audio Gain's own maximum (+30dB) measured only
            // ~1100-1200 RMS out of a 32767 full scale (~-28dBFS) --
            // "audio out through the speaker is very low", confirmed by
            // the user. Unity throws out too much: WDSP's own default
            // was oversized for this one exceptionally strong signal,
            // but raw (unity-gain) demod amplitude is genuinely quiet in
            // this app's own I/Q scaling, and Audio Gain's own ceiling
            // (+30dB, see its scroll_slider_f32_db call site) can't make
            // up a full 60dB shortfall -- weaker, more ordinary signals
            // would be far less audible still.
            //
            // +40dB (100x) looked like a reasonable data-driven middle
            // ground at the time (comfortable RMS, no clipping, on the
            // same S9+20 station) -- but a THIRD real report shot that
            // down too: even at that "clean-looking" level, the user
            // still heard it as very quiet on real headphones. That
            // pointed straight back at the DC-biased-envelope root cause
            // itself, not the gain: see DcBlocker's own doc comment for
            // the FFT that proved almost all of that "clean" segment's
            // RMS was actually the inaudible DC pedestal, not real audio
            // -- ~84M of energy in 0-20Hz vs. ~1.8M across the entire
            // 300-3000Hz voice band. Once DcBlocker strips that pedestal
            // (now wired in below, upstream of everything), the true
            // AC-only content in that exact recording (same channel,
            // same 100x total gain) simulates out to only ~1260 RMS /
            // ~7800 peak -- i.e. the REAL signal was always ~14dB
            // quieter than the old DC-inclusive measurements implied,
            // and needs real additional gain to compensate, not less.
            //
            // +50dB (316x) is the recalibration: applied to that same
            // simulated DC-blocked data, it projects to ~-18dBFS RMS /
            // ~2.5dB of peak headroom at Audio Gain 0dB on this same
            // S9+20 station -- comfortably audible without clipping,
            // using the DC-blocked signal's own measured crest factor
            // (~6.2x, much peakier than the old DC-polluted ~2.4x, which
            // makes sense once a flat DC pedestal no longer masks real
            // dynamic range). Simulated from real recorded data, not yet
            // confirmed against the actual DC-blocked+regained pipeline
            // on real hardware -- revisit with a fresh recording (Audio
            // Gain swept low-to-high on the same or another station) if
            // it's still off in either direction.
            // The starting point: DemodParams::agc_fixed_db (the AGC
            // Gain slider while AGC is Off) sets it from the first
            // demod() call.
            wdsp::SetRXAAGCFixed(channel, DEFAULT_AGC_FIXED_DB);

            // Creates the noise blanker DSP objects themselves -- must
            // happen before the Set*Samplerate calls below, since those
            // configure an object that has to exist first. Parameters
            // confirmed from a working reference implementation, not
            // guessed. Created with run=0 (off) since DemodParams
            // defaults both stages off too -- the first demod() call
            // syncs the real enabled/disabled state via
            // SetEXTANBRun/SetEXTNOBRun regardless, this is just the
            // safe starting point before that first call.
            wdsp::create_anbEXT(
                channel,
                0, // run
                BUFFER_SIZE as i32,
                sample_rate as f64,
                0.0001, // tau
                0.0001, // hangtime
                0.0001, // advtime
                0.05,   // backtau
                20.0,   // threshold
            );
            wdsp::create_nobEXT(
                channel,
                0, // run
                0, // mode
                BUFFER_SIZE as i32,
                sample_rate as f64,
                0.0001, // slewtime
                0.0001, // hangtime
                0.0001, // advtime
                0.05,   // backtau
                20.0,   // threshold
            );

            wdsp::SetEXTANBSamplerate(channel, sample_rate);
            wdsp::SetEXTNOBSamplerate(channel, sample_rate);

            let mut success: c_int = 0;
            let wisdom_dir = std::env::temp_dir().join("wdsp");
            let _ = std::fs::create_dir_all(&wisdom_dir);
            let path_cstring = CString::new(wisdom_dir.to_string_lossy().as_bytes())
                .unwrap_or_else(|_| CString::new("/tmp").unwrap());
            wdsp::XCreateAnalyzer(
                channel,
                &mut success,
                ANALYZER_MAX_SIZE,
                1,
                1,
                path_cstring.as_ptr() as *mut std::os::raw::c_char,
            );
            // success's out-param convention isn't documented here, but
            // every other WDSP error out-param in this file (fexchange0's
            // `error`) is 0 = ok, so treat nonzero the same way. Added
            // while chasing a report that receivers beyond the 4th
            // (channel index 3) show no spectrum/waterfall at all --
            // this is the one place WDSP itself can report "I refused to
            // create channel N" rather than just silently producing no
            // data, so surfacing it is the fastest way to tell a WDSP-
            // side channel limit apart from an IQ-data-never-arrives
            // problem upstream (radio/network) of WDSP entirely.
            if success != 0 {
                eprintln!(
                    "spectrum: XCreateAnalyzer(channel={channel}) returned success={success} \
                     (nonzero -- WDSP likely refused to create this channel's analyzer; if this \
                     is a higher-numbered extra receiver, that spectrum/waterfall will stay empty)"
                );
            }

            let pixels = SPECTRUM_WIDTH * ZOOM;
            // a_fft_size must be large enough for two independent
            // reasons: enough bins for the requested pixel width, AND
            // enough samples that sample_rate/FPS of them arrive within
            // one window (otherwise `overlap` below can't compensate --
            // it can't go negative -- and updates fire faster than the
            // target FPS at high sample rates instead of staying fixed).
            let min_for_rate = (sample_rate as f32 / SPECTRUM_FPS).ceil() as i32;
            let required = pixels.max(min_for_rate);
            let a_fft_size = if required <= 16384 {
                16384
            } else if required <= 32768 {
                32768
            } else if required <= 65536 {
                65536
            } else if required <= 131072 {
                131072
            } else {
                262144
            };

            let overlap = std::cmp::max(
                0,
                (a_fft_size as f32 - sample_rate as f32 / SPECTRUM_FPS).ceil() as i32,
            );
            // See set_zoom_pan's max_w.
            let max_w = a_fft_size
                + std::cmp::min(
                    (KEEP_TIME * sample_rate as f32) as i32,
                    (KEEP_TIME * a_fft_size as f32 * SPECTRUM_FPS) as i32,
                );

            let mut flp = [0i32];
            let refused = wdsp::SetAnalyzer(
                channel,
                2, // n_pixout: spectrum + waterfall
                1, // n_fft: not using spur elimination
                1, // typ: complex samples
                flp.as_mut_ptr(),
                a_fft_size,
                BUFFER_SIZE as i32,
                WIN_TYPE,
                14.0, // "pi" param -- confirmed literal from source, not actually pi
                overlap,
                0,   // clp
                0.0, // fscLin
                0.0, // fscHin
                pixels,
                1, // n_stch
                0, // calset
                0.0,
                0.0,
                max_w,
            );
            log_set_analyzer_refusal(channel, refused, a_fft_size, pixels);

            wdsp::SetDisplayDetectorMode(channel, 0, wdsp::DETECTOR_MODE_AVERAGE as c_int);
            wdsp::SetDisplayAverageMode(channel, 0, wdsp::AVERAGE_MODE_LOG_RECURSIVE as c_int);
            wdsp::SetDisplayDetectorMode(channel, 1, wdsp::DETECTOR_MODE_AVERAGE as c_int);
            wdsp::SetDisplayAverageMode(channel, 1, wdsp::AVERAGE_MODE_LOG_RECURSIVE as c_int);
            wdsp::SetDisplayNormOneHz(channel, 0, 1);
            wdsp::SetDisplaySampleRate(channel, pixels); // matches confirmed source verbatim

            // WDSP's RXA output frame count shrinks with the decimation
            // ratio down to the fixed 48kHz DSP/output rate -- confirmed
            // from a working reference implementation. Previously this
            // was always BUFFER_SIZE, meaning at anything above 2:1
            // decimation most of the "output" was stale/uninitialized
            // data past what WDSP actually wrote, which is exactly what
            // was heard as distortion.
            let ratio = (sample_rate / DSP_RATE).max(1) as usize;
            let output_samples = BUFFER_SIZE / ratio;

            SpectrumAnalyzer {
                channel,
                iq_scratch: vec![0.0; BUFFER_SIZE * 2],
                spectrum_pixels: vec![0.0; pixels as usize],
                waterfall_pixels: vec![0.0; pixels as usize],
                demod_iq_scratch: vec![0.0; BUFFER_SIZE * 2],
                nb_scratch: vec![0.0; BUFFER_SIZE * 2],
                demod_audio_scratch: vec![0.0; output_samples * 2],
                last_mode: None,
                last_passband: None,
                last_agc: None,
                last_agc_params: None,
                last_agc_fixed_db: None,
                last_nb_enabled: None,
                last_nb_threshold: None,
                last_nr_enabled: None,
                last_nnr_params: None,
                last_snb_enabled: None,
                last_anf_enabled: None,
                last_apf: None,
                last_notch_generation: None,
                last_squelch: None,
                last_binaural: None,
                last_ctun: None,
                last_ctun_offset: None,
                last_lo_frequency: None,
                last_eq: None,
                last_fexchange_error: None,
                last_zoom: Some(1),
                last_pan: Some(0.0),
                last_fps: Some(SPECTRUM_FPS as u32),
                sample_rate,
                wfm: None,
                wfm_deemphasis_us: None,
                wfm_active: false,
            }
        }
    }

    /// Live analyzer reconfigure for Zoom/Pan -- ROOT CAUSE FIX for a
    /// real report: the previous zoom implementation just cropped/
    /// stretched the SAME fixed-resolution (SPECTRUM_WIDTH-bin) trace
    /// across the display, a purely cosmetic zoom with no real gain in
    /// spectral detail. Confirmed against piHPSDR (receiver.c's
    /// rx_set_analyzer) and rustyHPSDR (receiver/mod.rs's
    /// init_analyzer) that both instead grow the actual FFT size
    /// (afft_size) with zoom, so a zoomed-in view genuinely resolves
    /// finer detail, not just bigger pixels of the same coarse data.
    ///
    /// This follows piHPSDR's specific variant (rather than
    /// rustyHPSDR's): the OUTPUT pixel count stays fixed at
    /// SPECTRUM_WIDTH regardless of zoom -- only the underlying FFT
    /// size grows, with WDSP itself (via the fscLin/fscHin clip
    /// parameters below) discarding everything outside the
    /// zoomed+panned sub-band and rebinning just that portion down to
    /// SPECTRUM_WIDTH pixels. That means the pixel arrays this project
    /// already allocates at a fixed size (spectrum_pixels/
    /// waterfall_pixels above, and every consumer downstream --
    /// build_waterfall_image, the spectrum trace's bin-to-x mapping in
    /// main.rs) need no resizing when zoom changes: WDSP returns
    /// already-cropped-to-the-visible-window data, so main.rs's trace/
    /// waterfall rendering can go back to a plain full-width mapping --
    /// only the frequency-axis labels/overlays need to know the
    /// current visible window's bounds (unchanged from the previous
    /// implementation's visible_half_span_hz/pan_offset_hz math).
    ///
    /// `zoom` is clamped to >= 1 (1 = no zoom, full span, matches
    /// open()'s own initial configuration). `pan` is -1.0 (view the
    /// lowest frequency the current zoom can reach) to +1.0 (highest),
    /// same convention as piHPSDR's pan slider (-100..100) just
    /// rescaled -- confirmed identical by comparing the pl/pr formula
    /// below against receiver.c's rx_set_analyzer.
    /// Also the analyzer's frame rate, `fps` (see set_display_rates).
    fn set_zoom_pan(&mut self, zoom: i32, pan: f32, fps: u32, sample_rate: i32) {
        let zoom = zoom.max(1);
        let pan = pan.clamp(-1.0, 1.0);
        let fps = fps.max(1);
        if self.last_zoom == Some(zoom) && self.last_pan == Some(pan) && self.last_fps == Some(fps) {
            return;
        }
        self.last_zoom = Some(zoom);
        self.last_pan = Some(pan);
        self.last_fps = Some(fps);
        let frame_rate = fps as f32;

        // Same tiered afft_size ladder as open()'s own initial
        // SetAnalyzer call (there hardcoded to zoom=1's degenerate
        // case, SPECTRUM_WIDTH * 1) -- confirmed against both
        // piHPSDR's and rustyHPSDR's identical tier thresholds.
        let pixels = SPECTRUM_WIDTH;
        let min_for_rate = (sample_rate as f32 / frame_rate).ceil() as i32;
        let required = (pixels * zoom).max(min_for_rate);
        let a_fft_size = if required <= 16384 {
            16384
        } else if required <= 32768 {
            32768
        } else if required <= 65536 {
            65536
        } else if required <= 131072 {
            131072
        } else {
            262144
        };

        // Bins to clip from the low/high end of the full afft_size-point
        // FFT so only the zoomed+panned sub-band remains -- ported
        // directly from piHPSDR's receiver.c (rx_set_analyzer): zz is
        // the total bin count to discard; pl/pr split that between the
        // low and high ends according to pan (pan=-1.0 -> pl=0.0, all
        // discarded from the high end, i.e. the visible window sits at
        // the LOW end of the full span; pan=+1.0 -> the reverse).
        // Zero at zoom=1 automatically (zz=0), matching open()'s own
        // hardcoded 0.0/0.0 for that case with no special-casing needed.
        let zz = a_fft_size as f64 * (1.0 - 1.0 / zoom as f64);
        let pl = 0.5 * (pan as f64 + 1.0);
        let pr = 1.0 - pl;
        let fsc_lin = pl * zz;
        let fsc_hin = pr * zz;

        let overlap = std::cmp::max(
            0,
            (a_fft_size as f32 - sample_rate as f32 / frame_rate).ceil() as i32,
        );
        // How far the analyzer's input may run ahead of its FFTs before it
        // skips samples: KEEP_TIME of samples, as Thetis (PanDisplay.cs)
        // and deskHPSDR have it. BUG FIX (2026-12-09): this was KEEP_TIME
        // x the frame rate, i.e. 1 sample (as in rustyHPSDR, where it was
        // ported from), so every block beyond one FFT's worth was cut
        // short and a frame only came out on a whole number of
        // BUFFER_SIZE blocks: at 48 kHz, 9.4 frames a second for 10,
        // 15.6 for 20, 23.4 for 30. Measured through the real analyzer
        // (main.rs's display_rates test) while adding the rate settings.
        let max_w = a_fft_size
            + std::cmp::min(
                (KEEP_TIME * sample_rate as f32) as i32,
                (KEEP_TIME * a_fft_size as f32 * frame_rate) as i32,
            );

        let mut flp = [0i32];
        unsafe {
            let refused = wdsp::SetAnalyzer(
                self.channel,
                2, // n_pixout: spectrum + waterfall
                1, // n_fft
                1, // typ: complex samples
                flp.as_mut_ptr(),
                a_fft_size,
                BUFFER_SIZE as i32,
                WIN_TYPE,
                14.0, // "pi" param -- see open()'s identical call
                overlap,
                0, // clp
                fsc_lin,
                fsc_hin,
                pixels,
                1, // n_stch
                0, // calset
                0.0,
                0.0,
                max_w,
            );
            log_set_analyzer_refusal(self.channel, refused, a_fft_size, pixels);
            wdsp::SetDisplayDetectorMode(self.channel, 0, wdsp::DETECTOR_MODE_AVERAGE as c_int);
            wdsp::SetDisplayAverageMode(self.channel, 0, wdsp::AVERAGE_MODE_LOG_RECURSIVE as c_int);
            wdsp::SetDisplayDetectorMode(self.channel, 1, wdsp::DETECTOR_MODE_AVERAGE as c_int);
            wdsp::SetDisplayAverageMode(self.channel, 1, wdsp::AVERAGE_MODE_LOG_RECURSIVE as c_int);
            wdsp::SetDisplayNormOneHz(self.channel, 0, 1);
            // width*zoom (the UNSNAPPED value, not a_fft_size) -- matches
            // piHPSDR's SetDisplaySampleRate(rx->id, rx->width*rx->zoom)
            // exactly; this normalizes for the per-pixel resolution
            // actually represented at this zoom level, not the
            // (possibly much larger, tier-snapped) FFT size.
            wdsp::SetDisplaySampleRate(self.channel, pixels * zoom);
        }
    }

    /// Feed exactly BUFFER_SIZE IQ samples in. Returns (spectrum_row,
    /// waterfall_row) whenever WDSP reports fresh pixel data for that
    /// stream via its flag out-param.
    fn feed(&mut self, samples: &[IqSample]) -> (Option<Vec<f32>>, Option<Vec<f32>>) {
        debug_assert_eq!(samples.len(), BUFFER_SIZE);
        for (i, s) in samples.iter().enumerate() {
            self.iq_scratch[i * 2] = s.i as f64 / IQ_NORM;
            self.iq_scratch[i * 2 + 1] = s.q as f64 / IQ_NORM;
        }

        unsafe {
            wdsp::Spectrum0(1, self.channel, 0, 0, self.iq_scratch.as_mut_ptr());

            let mut spectrum_flag: c_int = 0;
            wdsp::GetPixels(
                self.channel,
                0,
                self.spectrum_pixels.as_mut_ptr(),
                &mut spectrum_flag,
            );

            let mut waterfall_flag: c_int = 0;
            wdsp::GetPixels(
                self.channel,
                1,
                self.waterfall_pixels.as_mut_ptr(),
                &mut waterfall_flag,
            );

            let spectrum = (spectrum_flag != 0).then(|| self.spectrum_pixels.clone());
            let waterfall = (waterfall_flag != 0).then(|| self.waterfall_pixels.clone());
            (spectrum, waterfall)
        }
    }

    /// Runs the actual RXA demodulator chain (mode + filter + AGC +
    /// noise blanker/reduction etc.) on exactly BUFFER_SIZE IQ samples
    /// and returns interleaved stereo f32 audio at the fixed 48kHz
    /// DSP/output rate. Uses its own scratch buffers, separate from
    /// feed()'s, since it's not confirmed whether Spectrum0/fexchange0
    /// mutate their input buffers in place.
    fn demod(&mut self, samples: &[IqSample], params: DemodParams, passband: (f64, f64)) -> Vec<(f32, f32)> {
        debug_assert_eq!(samples.len(), BUFFER_SIZE);

        self.wfm_active = params.mode == Mode::Wfm;
        if self.wfm_active {
            return self.demod_wfm(samples, params);
        }

        if self.last_mode != Some(params.mode) {
            unsafe {
                wdsp::SetRXAMode(self.channel, params.mode as c_int);
            }
            self.last_mode = Some(params.mode);
        }
        if self.last_passband != Some(passband) {
            unsafe {
                wdsp::RXASetPassband(self.channel, passband.0, passband.1);
                // SNBA's own analysis bandwidth -- same (low, high) as
                // the demod passband above, so its noise estimate
                // tracks whatever's actually being listened to rather
                // than a stale/independent range.
                wdsp::SetRXASNBAOutputBandwidth(self.channel, passband.0, passband.1);
            }
            self.last_passband = Some(passband);
        }
        if self.last_agc != Some(params.agc) {
            unsafe {
                wdsp::SetRXAAGCMode(self.channel, params.agc as c_int);
                // MED and FAST have no hang: threshold 100 turns it off,
                // whatever the Hang setting (applied below, all modes).
                // WDSP 2.11's SetRXAAGCMode did this itself; 2.2.0 leaves
                // the threshold alone, so without it our 500 ms Hang
                // started acting in MED and FAST. LONG and SLOW get the
                // threshold a new receiver starts with (25) -- in 2.11 a
                // visit to MED/FAST left their hang off too. Same as
                // deskHPSDR's rx_set_agc.
                match params.agc {
                    Agc::Medium | Agc::Fast => wdsp::SetRXAAGCHangThreshold(self.channel, 100),
                    Agc::Long | Agc::Slow => wdsp::SetRXAAGCHangThreshold(self.channel, 25),
                    Agc::Off => {}
                }
            }
            self.last_agc = Some(params.agc);
        }
        let agc_params = (
            params.agc_attack_ms,
            params.agc_decay_ms,
            params.agc_hang_ms,
            params.agc_top_db,
            params.agc_slope_db,
        );
        if self.last_agc_params != Some(agc_params) {
            let (attack_ms, decay_ms, hang_ms, top_db, slope_db) = agc_params;
            unsafe {
                wdsp::SetRXAAGCAttack(self.channel, attack_ms);
                wdsp::SetRXAAGCDecay(self.channel, decay_ms);
                wdsp::SetRXAAGCHang(self.channel, hang_ms);
                wdsp::SetRXAAGCTop(self.channel, top_db);
                wdsp::SetRXAAGCSlope(self.channel, slope_db);
                // Deliberately NOT calling SetRXAAGCThresh here (it used
                // to be, bundled with the rest of this tuple): it writes
                // to the exact same internal agc.p->max_gain field as
                // SetRXAAGCTop, via a completely different (threshold +
                // noise_offset -based) formula, unconditionally
                // clobbering whatever SetRXAAGCTop had just set two
                // lines above -- since this whole tuple is edge-detected
                // as one unit, that clobber fired on every AGC-params
                // change, including changes to Top itself, making the
                // "AGC Gain" slider have no perceptible effect. Neither
                // piHPSDR's (receiver.c) nor rustyHPSDR's AGC code calls
                // SetRXAAGCThresh at all -- only SetRXAAGCTop -- so this
                // matches the reference behavior.
            }
            self.last_agc_params = Some(agc_params);
        }
        if self.last_agc_fixed_db != Some(params.agc_fixed_db) {
            unsafe {
                wdsp::SetRXAAGCFixed(self.channel, params.agc_fixed_db);
            }
            self.last_agc_fixed_db = Some(params.agc_fixed_db);
        }

        // Noise blanker: NB (ANB) and NB2 (NOB) are mutually exclusive
        // (see NoiseBlanker's doc comment), so setting one's Run flag
        // always means clearing the other's -- both objects already
        // exist (created in open()), this just keeps their enabled
        // state and shared threshold in sync with DemodParams.
        if self.last_nb_enabled != Some(params.noise_blanker) {
            let (nb_run, nb2_run) = match params.noise_blanker {
                NoiseBlanker::Off => (0, 0),
                NoiseBlanker::Nb => (1, 0),
                NoiseBlanker::Nb2 => (0, 1),
            };
            unsafe {
                wdsp::SetEXTANBRun(self.channel, nb_run);
                wdsp::SetEXTNOBRun(self.channel, nb2_run);
            }
            self.last_nb_enabled = Some(params.noise_blanker);
        }
        if self.last_nb_threshold != Some(params.nb_threshold) {
            unsafe {
                wdsp::SetEXTANBThreshold(self.channel, params.nb_threshold);
                wdsp::SetEXTNOBThreshold(self.channel, params.nb_threshold);
            }
            self.last_nb_threshold = Some(params.nb_threshold);
        }

        // Noise reduction: NR (ANR), NR2 (EMNR), and NR3 (NNR) are all
        // mutually exclusive. All three live inside the RXA chain
        // itself, so switching is just a set of Set*Run calls --
        // fexchange0 below picks them up with no extra buffer plumbing
        // needed.
        if self.last_nr_enabled != Some(params.noise_reduction) {
            let (nr_run, nr2_run, nr3_run) = match params.noise_reduction {
                NoiseReduction::Off => (0, 0, 0),
                NoiseReduction::Nr => (1, 0, 0),
                NoiseReduction::Nr2 => (0, 1, 0),
                NoiseReduction::Nr3 => (0, 0, 1),
            };
            unsafe {
                wdsp::SetRXAANRRun(self.channel, nr_run);
                wdsp::SetRXAEMNRRun(self.channel, nr2_run);
                wdsp::SetRXANNRRun(self.channel, nr3_run);
            }
            self.last_nr_enabled = Some(params.noise_reduction);
        }

        // WDSP 2.11 slots: 0/1 = Standard/Premium voice, 2/3 =
        // Standard/Premium CW. The guide (5.3.20) has the console pick
        // voice or CW by mode -- the voice models were trained to remove
        // CW -- so the operator only chooses Standard or Premium.
        let cw = matches!(params.mode, Mode::Cwl | Mode::Cwu);
        let nnr_slot = params.nnr_premium as c_int + if cw { 2 } else { 0 };
        let nnr_params = (params.nnr_mask_floor_db, nnr_slot);
        if self.last_nnr_params != Some(nnr_params) {
            unsafe {
                wdsp::SetRXANNRMaskFloor(self.channel, params.nnr_mask_floor_db);
                wdsp::SetRXANNRModel(self.channel, nnr_slot);
            }
            self.last_nnr_params = Some(nnr_params);
        }

        // SNB ("Spectral Noise Blanker", WDSP's SNBA stage) -- see
        // DemodParams::snb's doc comment for why this is independent
        // of the NoiseReduction mutex above rather than folded into it.
        if self.last_snb_enabled != Some(params.snb) {
            unsafe {
                wdsp::SetRXASNBARun(self.channel, params.snb as c_int);
            }
            self.last_snb_enabled = Some(params.snb);
        }

        // ANF ("Automatic Notch Filter", WDSP's ANF stage) -- see
        // DemodParams::anf's doc comment. Same independent-toggle
        // treatment as SNB just above.
        if self.last_anf_enabled != Some(params.anf) {
            unsafe {
                wdsp::SetRXAANFRun(self.channel, params.anf as c_int);
            }
            self.last_anf_enabled = Some(params.anf);
        }

        // APF -- see ApfSettings. As Thetis (setup.cs
        // chkDSPRX1APFEnable_CheckedChanged): runs only in CW, centred on
        // the CW pitch plus the tune offset, the gain as 10^(gain/200).
        let apf = apf_settings();
        let apf_now = (
            params.apf && matches!(params.mode, Mode::Cwl | Mode::Cwu),
            apf.kind,
            cw_pitch_hz() + apf.tune_hz as f64,
            apf.bandwidth_hz as f64,
            10f64.powf(apf.gain as f64 / 200.0),
        );
        if self.last_apf != Some(apf_now) {
            let (run, kind, freq, bandwidth, gain) = apf_now;
            unsafe {
                wdsp::SetRXASPCWFreq(self.channel, freq);
                wdsp::SetRXASPCWBandwidth(self.channel, bandwidth);
                wdsp::SetRXASPCWGain(self.channel, gain);
                wdsp::SetRXASPCWSelection(self.channel, kind as c_int);
                wdsp::SetRXASPCWRun(self.channel, run as c_int);
            }
            self.last_apf = Some(apf_now);
        }

        // Manual notches and TNF -- see NotchState. WDSP's list is
        // reloaded whole on any change; the notches are RF frequencies,
        // placed through RXANBPSetTuneFrequency below.
        let notch_update = {
            let s = NOTCHES.lock().unwrap();
            (self.last_notch_generation != Some(s.generation)).then(|| (s.generation, s.tnf, s.notches.clone()))
        };
        if let Some((generation, tnf, notches)) = notch_update {
            unsafe {
                let mut n: c_int = 0;
                wdsp::RXANBPGetNumNotches(self.channel, &mut n);
                for _ in 0..n {
                    wdsp::RXANBPDeleteNotch(self.channel, 0);
                }
                for (i, notch) in notches.iter().enumerate() {
                    wdsp::RXANBPAddNotch(self.channel, i as c_int, notch.frequency_hz, notch.width_hz, 1);
                }
                wdsp::RXANBPSetNotchesRun(self.channel, tnf as c_int);
            }
            self.last_notch_generation = Some(generation);
        }

        // Squelch -- see Squelch. Exactly one of WDSP's three runs (or
        // none), re-sent whenever the mode, level or on/off changes.
        let squelch = Squelch::for_mode(params.mode, params.squelch_enabled, params.squelch_level);
        if self.last_squelch != Some(squelch) {
            squelch.apply(self.channel);
            self.last_squelch = Some(squelch);
        }

        // Binaural ("phasing") RX audio -- see DemodParams::binaural's
        // doc comment. Same edge-detected Set*-call pattern as every
        // other toggle above; off by default matches open()'s own
        // startup call, this just takes over from there.
        if self.last_binaural != Some(params.binaural) {
            unsafe {
                wdsp::SetRXAPanelBinaural(self.channel, params.binaural as c_int);
            }
            self.last_binaural = Some(params.binaural);
        }

        // Graphic EQ -- see EqualizerParams's doc comment for the two
        // band layouts. Matches piHPSDR's own init sequence
        // (receiver.c/transmitter.c): coefficients first, Run flag
        // second, every time ANYTHING changes (enable, band count, or
        // any single slider) -- all folded into one cheap outer compare
        // (self.last_eq != Some(params.eq)) same as last_agc_params.
        if self.last_eq != Some(params.eq) {
            unsafe {
                match params.eq.band_count {
                    EqBandCount::Three => {
                        let mut coeffs = [
                            params.eq.preamp_db,
                            params.eq.bands_3_db[0],
                            params.eq.bands_3_db[1],
                            params.eq.bands_3_db[2],
                        ];
                        wdsp::SetRXAGrphEQ(self.channel, coeffs.as_mut_ptr());
                    }
                    EqBandCount::Ten => {
                        let mut coeffs = [0i32; 11];
                        coeffs[0] = params.eq.preamp_db;
                        coeffs[1..11].copy_from_slice(&params.eq.bands_10_db);
                        wdsp::SetRXAGrphEQ10(self.channel, coeffs.as_mut_ptr());
                    }
                }
                wdsp::SetRXAEQRun(self.channel, params.eq.enabled as c_int);
            }
            self.last_eq = Some(params.eq);
        }

        // CTUN ("Click to Tune"): confirmed against a working reference
        // (rustyHPSDR). SetRXAShiftFreq shifts the IQ into the RXA
        // demod chain so the passband tracks the CTUN'd frequency
        // without retuning the radio; RXANBPSetShiftFrequency keeps the
        // notch filter's own frequency reference in sync with that same
        // shift. RXANBPSetTuneFrequency below is sent either way: WDSP
        // places the manual notches at tune frequency + shift, and
        // Thetis sets both (console.cs, radio.cs RXOsc).
        if params.ctun {
            if self.last_ctun != Some(true) {
                unsafe {
                    wdsp::SetRXAShiftRun(self.channel, 1);
                }
                self.last_ctun = Some(true);
            }
            if self.last_ctun_offset != Some(params.ctun_offset_hz) {
                unsafe {
                    wdsp::SetRXAShiftFreq(self.channel, params.ctun_offset_hz);
                    wdsp::RXANBPSetShiftFrequency(self.channel, params.ctun_offset_hz);
                }
                self.last_ctun_offset = Some(params.ctun_offset_hz);
            }
        } else {
            if self.last_ctun != Some(false) {
                unsafe {
                    wdsp::SetRXAShiftFreq(self.channel, 0.0);
                    wdsp::SetRXAShiftRun(self.channel, 0);
                    wdsp::RXANBPSetShiftFrequency(self.channel, 0.0);
                }
                self.last_ctun = Some(false);
                self.last_ctun_offset = Some(0.0);
            }
        }
        if self.last_lo_frequency != Some(params.lo_frequency_hz) {
            unsafe {
                wdsp::RXANBPSetTuneFrequency(self.channel, params.lo_frequency_hz);
            }
            self.last_lo_frequency = Some(params.lo_frequency_hz);
        }

        for (i, s) in samples.iter().enumerate() {
            self.demod_iq_scratch[i * 2] = s.i as f64 / IQ_NORM;
            self.demod_iq_scratch[i * 2 + 1] = s.q as f64 / IQ_NORM;
        }

        // ANB/NOB are external pre-filters that run on the raw
        // ADC-rate IQ *before* it enters the RXA chain (unlike NR,
        // which lives inside fexchange0) -- so they need an explicit
        // call here rather than just a Set*Run flag. Ping-ponged
        // through nb_scratch rather than called in-place, since
        // xanbEXT/xnobEXT's in-place behavior isn't confirmed. Both
        // are called unconditionally and rely on their own Run flag
        // (set just above) to no-op when disabled, same convention as
        // every other WDSP Set*Run flag in this file.
        unsafe {
            wdsp::xanbEXT(self.channel, self.demod_iq_scratch.as_mut_ptr(), self.nb_scratch.as_mut_ptr());
            wdsp::xnobEXT(self.channel, self.nb_scratch.as_mut_ptr(), self.demod_iq_scratch.as_mut_ptr());
        }

        let mut error: c_int = 0;
        unsafe {
            wdsp::fexchange0(
                self.channel,
                self.demod_iq_scratch.as_mut_ptr(),
                self.demod_audio_scratch.as_mut_ptr(),
                &mut error,
            );
        }
        // Edge-triggered (not every call, which would fire ~47 times/sec
        // per channel) -- added alongside XCreateAnalyzer's success
        // check above while chasing a report that higher-numbered extra
        // receivers (channel index 4+) show no spectrum/waterfall.
        // fexchange0's error isn't documented here either, but pairs
        // with the same "0 = ok" convention as everything else in this
        // file that reports one.
        let now_erroring = error != 0;
        if self.last_fexchange_error != Some(now_erroring) {
            if now_erroring {
                eprintln!("spectrum: fexchange0(channel={}) reporting error={error}", self.channel);
            }
            self.last_fexchange_error = Some(now_erroring);
        }

        // fexchange0 writes interleaved I/Q (WDSP's generic complex
        // buffer convention, per the WDSP Guide -- used even for a real
        // audio signal, not a true I-Q signal) into demod_audio_scratch,
        // confirmed by its own allocation above (`output_samples * 2`).
        // Read BOTH elements of each pair as (L, R) now that binaural is
        // a real, dynamically-toggled setting (see DemodParams::
        // binaural's doc comment) -- when it's off, SetRXAPanelBinaural
        // above already makes WDSP copy I to Q at the source, so L==R
        // and this is a strict superset of the old (I-only) behavior,
        // not a change for that case. The near-Nyquist artifact this
        // file's history refers to came from treating the two slots as
        // interchangeable/duplicate while binaural was WDSP's own
        // default-on state and nothing here accounted for that -- this
        // reads them honestly as a real stereo pair either way now.
        self.demod_audio_scratch
            .chunks_exact(2)
            .map(|p| (p[0] as f32, p[1] as f32))
            .collect()
    }

    /// Reads the RXA S-meter (averaged). Must be called from the same
    /// thread as every other WDSP call on this channel -- WDSP isn't
    /// confirmed thread-safe for concurrent access from multiple
    /// threads, so this can't be polled directly from the UI thread.
    fn meter_db(&self) -> f64 {
        if self.wfm_active {
            return self.wfm.as_ref().map_or(-150.0, |w| w.meter_db());
        }
        unsafe { wdsp::GetRXAMeter(self.channel, wdsp::rxaMeterType_RXA_S_AV as c_int) }
    }

    /// Mode::Wfm: wfm.rs instead of WDSP, which can't (see wfm.rs). WDSP's
    /// own settings (mode, AGC, noise reduction) are left as they were,
    /// for when another mode is chosen. Silence of the right length if the
    /// rate is too low.
    fn demod_wfm(&mut self, samples: &[IqSample], params: DemodParams) -> Vec<(f32, f32)> {
        let deemphasis_us = crate::wfm::DEEMPHASIS_US.load(Ordering::Relaxed);
        if self.wfm_deemphasis_us != Some(deemphasis_us) {
            self.wfm = crate::wfm::WfmDemod::new(self.sample_rate.max(0) as u32, deemphasis_us);
            self.wfm_deemphasis_us = Some(deemphasis_us);
        }
        let shift_hz = if params.ctun { params.ctun_offset_hz } else { 0.0 };
        match &mut self.wfm {
            Some(wfm) => wfm.process(samples, shift_hz),
            None => vec![(0.0, 0.0); samples.len() * OUTPUT_RATE as usize / self.sample_rate.max(1) as usize],
        }
    }

    /// (stereo, rate too low) while on Mode::Wfm; both false otherwise.
    fn wfm_status(&self) -> (bool, bool) {
        if !self.wfm_active {
            return (false, false);
        }
        match &self.wfm {
            Some(wfm) => (wfm.stereo(), false),
            None => (false, true),
        }
    }
}

impl Drop for SpectrumAnalyzer {
    fn drop(&mut self) {
        // Same lock SpectrumAnalyzer::open takes around OpenChannel --
        // see wdsp_sys::SETUP_LOCK's doc comment. ROOT CAUSE FIX for a
        // real report: CloseChannel/DestroyAnalyzer touch the same
        // FFTW-planner-adjacent global state OpenChannel does, and were
        // NEVER covered by this lock -- only setup was. Two channels
        // (e.g. this RX channel and a TX channel, each on its own
        // background thread -- see tx.rs's TxProcessor::drop, which has
        // the identical fix) tearing down at close to the same moment
        // on disconnect could race and corrupt FFTW's shared state,
        // surfacing as a glibc "double free or corruption" abort --
        // sometimes much later, inside an unrelated allocation (a real
        // trace showed it detected inside WDSP's own SNB cleanup, not
        // at the point of corruption). Confirmed via a real gdb
        // backtrace landing in CloseChannel with no lock held anywhere
        // on the stack, and by two other fixes (consolidating this
        // project's own USB threading, and moving the RX-888 DDC's
        // reported sample rate onto an exact 48kHz multiple) NOT
        // resolving it -- ruling both out and pointing back at this
        // exact gap.
        // WDSP 2.11: turn the channel off and wait for its flush
        // (dmode 1) before CloseChannel, as the release notes require.
        // Outside the lock, so a flush wait never stalls another
        // channel's setup.
        unsafe {
            wdsp::SetChannelState(self.channel, 0, 1);
        }
        let _guard = wdsp::SETUP_LOCK.lock().unwrap();
        unsafe {
            wdsp::DestroyAnalyzer(self.channel);
            wdsp::CloseChannel(self.channel);
        }
    }
}

fn run(
    channel: i32,
    iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
    sample_rate: i32,
    display: Arc<Mutex<SpectrumDisplay>>,
    demod_params: Arc<Mutex<DemodParams>>,
    audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    tci_audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    waveform_out: Arc<Mutex<VecDeque<f32>>>,
    iq_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    iq_capture: Arc<Mutex<crate::freq_cal::IqCapture>>,
    // Decoded-text output for the built-in CW decoder (see cw_decoder.rs)
    // -- fed from the same mono downmix as waveform_out below, but only
    // while params.mode is actually Cwl/Cwu AND cw_decode_enabled below
    // is true.
    cw_text: Arc<Mutex<String>>,
    // UI-side "CW Decode" toggle (see main.rs's button next to CTUN) --
    // pushed here every frame regardless of change, same pattern as
    // set_ctun/set_mode etc. below. A real report: hiding the panel
    // alone (the UI-only toggle this started as) wasn't enough --
    // decoding continued in the background, so re-enabling dumped
    // whatever had accumulated while hidden instead of resuming
    // cleanly. Stopping process_sample() calls here (not just hiding
    // the panel in main.rs) fixes that: no new text while disabled, so
    // there's nothing to dump when it's turned back on.
    cw_decode_enabled: Arc<AtomicBool>,
    // QO-100 beacon monitor (see psk_beacon.rs) -- fed this receiver's
    // wideband IQ, independent of its own mode and CTUN tuning, while
    // psk_beacon_offset (where the beacon is expected relative to the
    // IQ's centre, set by main.rs every frame) is Some.
    psk_status: Arc<Mutex<BeaconStatus>>,
    psk_beacon_offset: Arc<Mutex<Option<f64>>>,
    // WAV-recording tap for main.rs's "Record" toolbar toggle -- see
    // audio_recorder.rs. Written from the SAME post-Audio-Gain (l, r)
    // frame as the local speaker's own audio_out push below (matching
    // what's actually heard), inside the same `if !mute_local` guard,
    // so recording behaves like a second local speaker: muted the same
    // way, unaffected by TCI. Cheap no-op when not currently recording.
    recorder: AudioRecorder,
    rx_audio_to_radio: Option<RadioAudioQueue>,
    // Muted (not pushed to any of the four audio outputs above) while
    // MOX is active -- see SpectrumHandle::start's doc comment on why.
    mox: Arc<AtomicBool>,
    // See SpectrumHandle::start.
    radio_keyed: Arc<AtomicBool>,
    // Duplex: while MOX is active, only the TCI stream is muted -- see
    // SpectrumHandle::set_duplex.
    duplex: Arc<AtomicBool>,
    // Mutes ONLY the local speaker tap (audio_out) while true --
    // tci_audio_out/waveform_out/rx_audio_to_radio are untouched. See
    // SpectrumHandle::start's doc comment.
    mute_local_for_tci: Arc<AtomicBool>,
    // Main receiver: extra receivers' audio to mix into rx_audio_to_radio
    // -- see RadioAudioMix and SpectrumHandle::set_radio_audio_mix.
    radio_mix: Arc<Mutex<Option<Arc<RadioAudioMix>>>>,
    stop: Arc<AtomicBool>,
) {
    let mut analyzer = SpectrumAnalyzer::open(channel, sample_rate);
    let mut chunk = Vec::with_capacity(BUFFER_SIZE);
    let mut cw_decoder = CwDecoder::new(Arc::clone(&cw_text));
    let mut beacon_monitor = BeaconMonitor::new(Arc::clone(&psk_status));
    // Anti-aliasing lowpass for rx_audio_to_radio only -- confirmed via a
    // real packet capture (radio.rs's RX-audio-to-radio feature) that
    // WDSP's raw 48kHz RXA output carries a large, persistent near-
    // Nyquist component (~22-23kHz, comparable in amplitude to the real
    // demodulated tone itself) that's audible as static/scratchiness --
    // and, riding right next to a narrow tone like FT8's, throws off its
    // perceived pitch too. The local AudioOutput/cpal path and TCI don't
    // exhibit this audibly, almost certainly because the OS audio stack's
    // own sample-rate-conversion to the sound card's native rate applies
    // a proper reconstruction filter along the way; the radio's own local
    // audio DAC, fed these raw samples directly over the network with no
    // such filtering, has nothing to remove it. Two cascaded single-pole
    // stages (RxAudioLowpass::feed, ~12dB/octave) at a 4kHz cutoff --
    // generous headroom above any voice/digital-mode passband, verified
    // against the actual captured samples to fully remove the ~22-23kHz
    // component while leaving a real ~1.3kHz tone untouched.
    let mut radio_audio_lpf = RxAudioLowpass::new(OUTPUT_RATE as f32);
    let mut radio_audio_lpf_r = RxAudioLowpass::new(OUTPUT_RATE as f32);
    // See DcBlocker's own doc comment -- strips WDSP's plain-AM-detector
    // DC pedestal (and any other mode's residual DC) before ANY consumer
    // (waveform/CW decoder/gain/clamp/speaker/TCI/radio-audio) sees it.
    // One instance per channel so L/R stay independent for binaural.
    let mut dc_block_l = DcBlocker::new();
    let mut dc_block_r = DcBlocker::new();
    let mut noise_floor = NoiseFloor::new();
    // See FrameDecimator.
    let mut spectrum_decimator = FrameDecimator::default();
    let mut waterfall_decimator = FrameDecimator::default();
    // (the LO at the last restart, (zoom, pan, agc_auto)).
    let mut nf_view: Option<(f64, (i32, u32, bool))> = None;
    // IQ samples still to be silenced after TX -- see where it's set.
    // Starts with RX_SILENCE_AT_OPEN_MS, after clearing what queued up
    // while the channel was (re)built: see there.
    let mut rx_silence_left: usize = sample_rate.max(0) as usize * RX_SILENCE_AT_OPEN_MS / 1000;
    iq_buffer.lock().unwrap().clear();
    // radio.rs's tx_end_trace: muted last chunk, and samples still to trace.
    // Also the first 0.6 s after the channel opens (a sample rate change
    // reopens it): see RX_SILENCE_AT_OPEN_MS.
    let (mut was_muting, mut trace_left) = (false, sample_rate.max(0) as usize * 6 / 10);
    crate::radio::tx_end_trace(|| format!("rx: channel {channel} opened at {sample_rate} Hz"));

    while !stop.load(Ordering::Relaxed) {
        chunk.clear();
        {
            let mut buf = iq_buffer.lock().unwrap();
            if buf.len() >= BUFFER_SIZE {
                chunk.extend(buf.drain(..BUFFER_SIZE));
            }
        }

        if chunk.len() < BUFFER_SIZE {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        // Raw wideband IQ tap for TCI's iq_start streaming -- a
        // dedicated copy, not a second reader of iq_buffer (which
        // this loop already drains via .drain() above; a second
        // consumer popping the same queue would steal samples from
        // this one instead of getting its own copy). Same
        // normalization already used elsewhere in this file (IQ_NORM
        // = 2^23).
        {
            let mut out = iq_out.lock().unwrap();
            for s in &chunk {
                if out.len() >= IQ_OUT_CAPACITY {
                    out.pop_front();
                }
                out.push_back((s.i as f32 / IQ_NORM as f32, s.q as f32 / IQ_NORM as f32));
            }
        }
        // Frequency calibration's capture (see freq_cal.rs), its own copy
        // like iq_out's, only while one is asked for.
        {
            let mut cap = iq_capture.lock().unwrap();
            if cap.wanted > 0 && !cap.done() {
                cap.feed(chunk.iter().map(|s| (s.i as f32 / IQ_NORM as f32, s.q as f32 / IQ_NORM as f32)));
            }
        }

        let beacon_offset = *psk_beacon_offset.lock().unwrap();
        beacon_monitor.process(&chunk, sample_rate as f64, beacon_offset);

        // Loaded before feed() (not just before demod() further down,
        // where this used to be read) so set_zoom_pan can reconfigure
        // the analyzer -- a rare, edge-detected event, see its own doc
        // comment -- ahead of this iteration's Spectrum0/GetPixels call.
        let params = *demod_params.lock().unwrap();
        // The analyzer runs at the faster of the two display rates; the
        // slower one takes its share of the frames (see FrameDecimator).
        let (spectrum_fps, waterfall_fps) = display_rates();
        let analyzer_fps = spectrum_fps.max(waterfall_fps);
        analyzer.set_zoom_pan(params.zoom, params.pan, analyzer_fps, sample_rate);

        // See DemodParams::charly25_preamp1/2's own doc comment --
        // additive, independent of meter_calibration_db below. Computed
        // once here since both the spectrum/waterfall correction below
        // and the S-meter correction further down need the same value.
        // The RF Gain offset (DemodParams::rf_gain_offset_db) rides along
        // with it.
        let charly25_offset_db = -18.0 * (params.charly25_preamp1 as i32 + params.charly25_preamp2 as i32) as f64
            + params.rf_gain_offset_db;

        let (spectrum, waterfall) = analyzer.feed(&chunk);

        // Auto AGC -- see DemodParams::agc_auto. The floor is taken from
        // the raw pixels (before the calibration below), as Thetis takes
        // its calibration back off before setting the threshold. Not
        // while transmitting, and started afresh after a retune.
        // A retune restarts it only once the view has moved by more than
        // 2% of its span: the QO-100 LNB lock nudges the LO by a few Hz
        // all the time, and restarting on each of those kept it from
        // ever settling.
        // Transmitting: MOX, or the radio still sending the end of the
        // over (radio.rs's TxEnd).
        let mox_now = mox.load(Ordering::Relaxed) || radio_keyed.load(Ordering::Relaxed);
        let view = (params.zoom, params.pan.to_bits(), params.agc_auto);
        let span_hz = sample_rate as f64 / params.zoom.max(1) as f64;
        let moved = match nf_view {
            Some((lo, v)) => v != view || (params.lo_frequency_hz - lo).abs() > span_hz * 0.02,
            None => true,
        };
        if !params.agc_auto || mox_now || moved {
            noise_floor.restart();
            nf_view = Some((params.lo_frequency_hz, view));
        }
        if let Some(s) = &spectrum {
            if params.agc_auto && !mox_now && params.agc != Agc::Off {
                if let Some(floor_db) = noise_floor.update(s, analyzer_fps as f32) {
                    let (lo, hi) = params.passband();
                    let top = agc_top_for_threshold(
                        floor_db as f64 + agc_auto_offset_db(),
                        hi - lo,
                        (SPECTRUM_WIDTH * params.zoom.max(1)) as f64,
                        sample_rate as f64,
                        params.agc_slope_db,
                    )
                    .round();
                    let mut p = demod_params.lock().unwrap();
                    // Checked again under the lock: the slider may have
                    // just turned it off.
                    if p.agc_auto && p.agc_top_db != top {
                        p.agc_top_db = top;
                    }
                }
            }
        }

        let spectrum = spectrum.filter(|_| spectrum_decimator.keep(spectrum_fps, analyzer_fps));
        let waterfall = waterfall.filter(|_| waterfall_decimator.keep(waterfall_fps, analyzer_fps));
        if spectrum.is_some() || waterfall.is_some() {
            // Same correction as the S-meter (real request -- one
            // shared control rather than a second independent one, see
            // DemodParams::meter_calibration_db's own doc comment) --
            // GetPixels is WDSP's own SEPARATE spectrum/waterfall
            // readout (distinct from GetRXAMeter), so it needs this
            // applied here too, not just where meter_db is computed
            // below.
            let cal = (params.meter_calibration_db + charly25_offset_db) as f32;
            let mut d = display.lock().unwrap();
            if let Some(mut s) = spectrum {
                if cal != 0.0 {
                    for v in &mut s {
                        *v += cal;
                    }
                }
                d.spectrum = s;
                d.revision = d.revision.wrapping_add(1);
            }
            if let Some(mut w) = waterfall {
                if cal != 0.0 {
                    for v in &mut w {
                        *v += cal;
                    }
                }
                d.waterfall_rows.push_front(w);
                if d.waterfall_rows.len() > WATERFALL_HISTORY {
                    d.waterfall_rows.pop_back();
                }
                d.waterfall_revision = d.waterfall_revision.wrapping_add(1);
            }
        }

        // While transmitting (not Duplex), and for a short holdoff after,
        // the demodulator is fed silence instead of the receiver's IQ;
        // the spectrum above and every IQ tap still get the real
        // samples. REAL REPORT 2026-12-02: ending Tune played a short
        // burst of the Tune carrier. The audio outputs below are muted
        // only while `mox` is set, but the carrier leaking back through
        // the T/R relay was still in WDSP's filters and in iq_buffer
        // when it dropped, and came out as soon as the mute lifted; it
        // also pumped the AGC down for the whole transmission. The
        // holdoff covers IQ captured during TX that arrives after `mox`
        // drops, and the relay's own tail: deskhpsdr silences the first
        // 31 ms of RX IQ after TX on the HL2, Hermes and Red Pitaya for
        // the same reason, but not in CW, where break-in wants the
        // fastest turnaround.
        let muting = mox_now && !duplex.load(Ordering::Relaxed);
        if was_muting && !muting {
            let backlog = iq_buffer.lock().unwrap().len();
            crate::radio::tx_end_trace(|| {
                format!(
                    "rx: unmuted, {backlog} IQ samples ({:.1} ms) queued behind this chunk, rate {sample_rate}",
                    backlog as f64 * 1000.0 / sample_rate.max(1) as f64
                )
            });
            trace_left = sample_rate.max(0) as usize / 2;
        }
        was_muting = muting;
        let raw_peak = chunk.iter().map(|s| s.i.unsigned_abs().max(s.q.unsigned_abs())).max().unwrap_or(0) as f64
            / IQ_NORM as f64;
        let silence_before = rx_silence_left;
        if mox_now && !duplex.load(Ordering::Relaxed) {
            rx_silence_left = if matches!(params.mode, Mode::Cwl | Mode::Cwu) {
                0
            } else {
                sample_rate.max(0) as usize * RX_SILENCE_AFTER_TX_MS / 1000
            };
            chunk.fill(IqSample { i: 0, q: 0 });
        } else if rx_silence_left > 0 {
            let n = rx_silence_left.min(chunk.len());
            chunk[..n].fill(IqSample { i: 0, q: 0 });
            rx_silence_left -= n;
        }

        let passband = params.passband();
        let audio = analyzer.demod(&chunk, params, passband);
        if trace_left > 0 {
            let silenced = silence_before.min(chunk.len());
            let audio_peak = audio.iter().fold(0.0f32, |m, (l, r)| m.max(l.abs()).max(r.abs()));
            crate::radio::tx_end_trace(|| {
                format!(
                    "rx: chunk raw IQ peak {raw_peak:.4}, {silenced}/{} silenced, audio peak {audio_peak:.3}",
                    chunk.len()
                )
            });
            trace_left = trace_left.saturating_sub(chunk.len());
        }
        // See DemodParams::meter_calibration_db's own doc comment.
        let meter_db = analyzer.meter_db() + params.meter_calibration_db + charly25_offset_db;
        let (wfm_stereo, wfm_rate_too_low) = analyzer.wfm_status();
        {
            let mut d = display.lock().unwrap();
            d.meter_db = meter_db;
            d.wfm_stereo = wfm_stereo;
            d.wfm_rate_too_low = wfm_rate_too_low;
        }
        let cw_mode = matches!(params.mode, Mode::Cwl | Mode::Cwu);
        let cw_active = cw_mode && cw_decode_enabled.load(Ordering::Relaxed);
        if !cw_active {
            cw_decoder.reset();
        }
        {
            let mut out = audio_out.lock().unwrap();
            // Dedicated tap for TCI's audio_start streaming -- same
            // reasoning as iq_out above: audio_out is already drained
            // by the local AudioOutput speaker playback, so TCI needs
            // its own copy rather than a second reader of that same
            // queue (which would steal samples from local playback).
            let mut tci_out = tci_audio_out.lock().unwrap();
            // Dedicated tap for the small audio-waveform display (see
            // main.rs's draw_audio_waveform) -- same "own copy, not a
            // second reader" reasoning as tci_out, and never drained by
            // anything except its own drop-oldest-on-overflow below, so
            // the UI can safely peek the most recent samples without
            // popping. Fed from the RAW pre-gain sample below (not
            // out/tci_out's Audio Gain-scaled one) so the display's
            // amplitude reflects the actual signal, not the speaker
            // volume control -- see the push site's own doc comment.
            let mut waveform_out = waveform_out.lock().unwrap();
            // Third dedicated tap, main receiver only (see
            // RadioSession::rx_audio_to_radio's doc comment) -- radio.rs
            // streams this back to the radio's own local audio output
            // when send_rx_audio_to_radio is on. Same "own copy, not a
            // second reader" reasoning as tci_out.
            let mut radio_out = rx_audio_to_radio.as_ref().map(|q| q.lock().unwrap());
            // ROOT CAUSE FIX: RX audio (all three taps -- local speaker,
            // TCI, and the radio's own local output) used to keep
            // flowing completely unmuted through TX, same as the RX ADC
            // itself genuinely does (PureSignal's feedback receiver
            // relies on that continuing) -- but unlike PureSignal's
            // feedback, which goes through a dedicated, deliberately
            // attenuated path, this is the MAIN receiver's normal,
            // full-gain audio output picking up whatever the antenna/T-R
            // relay leaks back from your own transmission. A real report
            // confirmed this as an actual acoustic feedback loop using
            // TCI Remote (an Android app) for TX: the phone's speaker
            // played this leaked audio back into its own mic while
            // transmitting. TCI Remote's own log confirmed it never asks
            // for RX audio to be gated during TX at all (only iq_stop/
            // iq_start around PTT, no audio_stop -- matching this
            // project's TCI server, which (see this file's own doc
            // comment on tci_audio_out) streams audio unconditionally
            // with no audio_start/audio_stop gate, mirroring rustyHPSDR's
            // confirmed-working reference behavior) -- so muting has to
            // happen here, at the source, not by expecting any TCI
            // client to ask for it. Spectrum/waterfall display and
            // PureSignal's own feedback path are untouched -- this only
            // gates the post-demod AUDIO taps below.
            let mox_active = mox.load(Ordering::Relaxed) || radio_keyed.load(Ordering::Relaxed);
            // Duplex (main.rs's ConnectedState::duplex): the operator is
            // listening to their own downlink while transmitting, so MOX
            // only mutes TCI's stream -- the feedback case above.
            let mute_all = mox_active && !duplex.load(Ordering::Relaxed);
            // See this function's own mute_local_for_tci param doc
            // comment -- read once per chunk, not per-sample, same as
            // mox_active above.
            let mute_local = mute_local_for_tci.load(Ordering::Relaxed);
            // This chunk's audio for the radio, extra receivers mixed in
            // below before it's queued.
            let mut radio_chunk: Vec<(f32, f32)> = Vec::new();
            for (l, r) in audio {
                if mute_all {
                    // Silence on the TCI tap rather than nothing, so its
                    // stream stays fed: REAL REPORT (ThetisLink): tci.rs
                    // sends only whole messages, so the part-filled one
                    // from before PTT (up to a message of band audio) went
                    // out after the transmission, a click every time.
                    if tci_out.len() >= AUDIO_BUFFER_CAPACITY {
                        tci_out.pop_front();
                    }
                    tci_out.push_back((0.0, 0.0));
                    continue;
                }
                // See DcBlocker's own doc comment -- strips the raw
                // demod output's DC/near-DC pedestal before anything
                // else (mono downmix, waveform tap, CW decoder, Audio
                // Gain, the clamp below, every output tap) sees it.
                let (l, r) = (dc_block_l.feed(l), dc_block_r.feed(r));
                // Waveform tap and radio-audio-to-radio both stay a
                // plain mono downmix regardless of DemodParams::binaural
                // -- see that field's own doc comment: neither is a
                // "listening" consumer binaural panning matters for, and
                // downstream both still expect single f32 samples
                // (radio.rs's RX-audio-payload filler, main.rs's
                // waveform-drawing code). Fed from the RAW (pre-gain)
                // downmix, not the Audio Gain-scaled one below -- a real
                // report: tapping post-gain meant the display's
                // amplitude tracked the speaker volume control, not the
                // actual signal, so a normal listening gain showed a
                // flat line and only cranking Audio Gain to an
                // uncomfortably loud level made anything visible.
                let mono = (l + r) * 0.5;
                if waveform_out.len() >= WAVEFORM_TAP_CAPACITY {
                    waveform_out.pop_front();
                }
                waveform_out.push_back(mono.clamp(-1.0, 1.0));
                if cw_active {
                    cw_decoder.process_sample(mono);
                }
                // Local speaker playback and TCI's RX audio stream carry
                // the real (l, r) pair -- identical (l==r) when binaural
                // is off, same as every consumer effectively saw before
                // this was ever a stereo pair at all.
                let (pan_l, pan_r) = pan_gains(params.audio_pan);
                let (l, r) = (
                    (l * params.gain * pan_l).clamp(-1.0, 1.0),
                    (r * params.gain * pan_r).clamp(-1.0, 1.0),
                );
                if !mute_local {
                    if out.len() >= AUDIO_BUFFER_CAPACITY {
                        out.pop_front();
                    }
                    // Muted: silence rather than nothing, so the sound
                    // card stays fed and unmuting doesn't start with a
                    // glitch; the recording still gets the audio.
                    out.push_back(if params.muted { (0.0, 0.0) } else { (l, r) });
                    recorder.write_frame(l, r);
                }
                // Silence while transmitting (Duplex), as with mute_all.
                if tci_out.len() >= AUDIO_BUFFER_CAPACITY {
                    tci_out.pop_front();
                }
                tci_out.push_back(if mox_active { (0.0, 0.0) } else { (l, r) });
                // Not while transmitting (Duplex aside): the radio then
                // gets the TX monitor through this queue, or silence.
                // REAL REPORT (G2, TX monitor): this went on adding the
                // muted receiver's silence alongside the monitor, twice
                // the rate the radio plays, so the queue sat full -- 0.3 s
                // behind -- and dropped audio.
                if radio_out.is_some() && !mute_all {
                    // Muted: silence, as the sound card gets, so the
                    // radio stays fed at the same rate; through the
                    // lowpass, so muting doesn't click.
                    // As the speakers get it (l, r above: Audio Gain,
                    // Pan, binaural).
                    let (rl, rr) = if params.muted { (0.0, 0.0) } else { (l, r) };
                    radio_chunk.push((radio_audio_lpf.feed(rl), radio_audio_lpf_r.feed(rr)));
                }
            }
            if let Some(radio_out) = radio_out.as_mut().filter(|_| !radio_chunk.is_empty()) {
                if let Some(mix) = radio_mix.lock().unwrap().as_ref() {
                    mix.mix_into(&mut radio_chunk);
                }
                for sample in radio_chunk {
                    if radio_out.len() >= AUDIO_BUFFER_CAPACITY {
                        radio_out.pop_front();
                    }
                    radio_out.push_back(sample);
                }
            }
        }
    }
}

/// Owns the background analyzer thread and the shared display state the
/// UI reads from each frame, plus the demodulator's audio output buffer
/// that the audio module consumes from.
pub struct SpectrumHandle {
    pub display: Arc<Mutex<SpectrumDisplay>>,
    /// (L, R) pairs -- identical when DemodParams::binaural is off
    /// (the common case), genuinely different when it's on. See that
    /// field's own doc comment and run()'s for how this gets filled.
    pub audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    /// Dedicated audio tap for TCI's audio_start streaming -- NOT the
    /// same queue as audio_out (which the local AudioOutput speaker
    /// playback already drains); see run()'s doc comment on why a
    /// second consumer of that same queue would glitch both. Same
    /// (L, R) pair shape as audio_out.
    pub tci_audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    /// Recent-history tap for the small audio-waveform display (see
    /// main.rs's draw_audio_waveform) -- never drained by anything but
    /// its own drop-oldest-on-overflow, so the UI thread can peek the
    /// tail of it each frame without disturbing audio_out/tci_audio_out's
    /// real consumers. Fed from the raw, pre-Audio-Gain sample (unlike
    /// audio_out/tci_audio_out), so the display's amplitude reflects the
    /// actual demodulated signal rather than the speaker volume control.
    /// Same ~300ms capacity as tx.rs's tx_audio_monitor, which the TX
    /// side of the same display reads from directly.
    pub waveform_out: Arc<Mutex<VecDeque<f32>>>,
    /// Raw wideband IQ tap for TCI's iq_start streaming, normalized
    /// the same way this file normalizes IQ elsewhere (IQ_NORM).
    pub iq_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    /// Frequency calibration's IQ capture (see freq_cal.rs).
    pub iq_capture: Arc<Mutex<crate::freq_cal::IqCapture>>,
    /// Decoded text from the built-in CW decoder (see cw_decoder.rs) --
    /// only actually written to while params.mode is Cwl/Cwu AND
    /// cw_decode_enabled below is true; read via the
    /// cw_text()/clear_cw_text() accessors below rather than directly,
    /// same as demod_params.
    cw_text: Arc<Mutex<String>>,
    /// UI-side "CW Decode" toggle -- see run()'s own doc comment on
    /// this same field for why the decoder itself needs to know about
    /// it, not just main.rs's panel-visibility check. Defaults true
    /// (matches this project's other "existing behavior unchanged"
    /// toggles) via set_cw_decode_enabled's own call site.
    cw_decode_enabled: Arc<AtomicBool>,
    /// See set_duplex.
    duplex: Arc<AtomicBool>,
    /// QO-100 beacon monitor output, and where it should look -- see
    /// psk_beacon.rs and run()'s doc comment on these same fields. Idle
    /// (None) by default (set_psk_beacon_offset).
    psk_status: Arc<Mutex<BeaconStatus>>,
    psk_beacon_offset: Arc<Mutex<Option<f64>>>,
    /// WAV-recording control for main.rs's "Record" toolbar toggle --
    /// see audio_recorder.rs. `AudioRecorder` is itself already a
    /// cheap `Clone`-able handle (like this whole struct's other
    /// pieces), so this is `pub` rather than needing its own
    /// start()/stop() forwarding methods here.
    pub recorder: AudioRecorder,
    demod_params: Arc<Mutex<DemodParams>>,
    /// The IQ input queue run()'s analyzer thread consumes from -- kept
    /// here too (not just inside that thread) so clear_display can drain
    /// it. BUG FIX (2026-09-17, real report on tx_spectrum): clearing
    /// `display` alone left a backlog of already-queued-but-not-yet-FFT'd
    /// IQ samples from the *previous* transmission sitting in this queue;
    /// run()'s loop is a plain FIFO consumer with no notion of "a fresh
    /// PTT happened, discard anything older than this", so it kept
    /// processing that stale backlog for a few more frames after
    /// clear_display() reset `display` -- visible on WSJT-X's Tune as a
    /// brief flash of the OLD tune signal, a blank gap while clear_display
    /// won that race, then the NEW signal starting a moment later once
    /// the backlog finally drained. Clearing this queue alongside
    /// `display` removes the backlog outright instead of waiting for it
    /// to drain.
    iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
    /// WDSP analyzer channel this handle's run() thread opened -- kept
    /// here too (not just inside that thread) so clear_display can
    /// reach the same WDSP display state from the UI thread. Analyzer
    /// setters are confirmed thread-safe from the C source itself
    /// (EnterCriticalSection/LeaveCriticalSection around every mode
    /// change in analyzer.c), so calling them from a different thread
    /// than the one that opened the channel is fine.
    channel: i32,
    /// See set_radio_audio_mix.
    radio_mix: Arc<Mutex<Option<Arc<RadioAudioMix>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SpectrumHandle {
    /// `rx_audio_to_radio`: the main receiver's is RadioSession::
    /// rx_audio_to_radio, the stream the radio plays; an extra receiver's
    /// is its own queue, mixed into that one (see RadioAudioMix). `None`
    /// for the TX spectrum tap.
    ///
    /// `mox`: this handle's three audio outputs (audio_out, tci_audio_out,
    /// and rx_audio_to_radio if present) are muted while it's true -- see
    /// run()'s doc comment for why. Always the session's real mox flag in
    /// practice (every call site has one -- MOX is a whole-session
    /// concept, not per-receiver), even for extra receivers/the TX
    /// spectrum tap, where muting is harmless (their audio_out/
    /// tci_audio_out aren't wired to anything that plays them back) --
    /// simpler than threading an Option through just to skip it there.
    ///
    /// `mute_local_for_tci`: same "always pass, harmless where unused"
    /// reasoning as `mox` -- see RadioSession::mute_local_audio_for_tci's
    /// doc comment for what this actually gates (ONLY the local speaker
    /// tap, not TCI's own audio stream).
    pub fn start(
        channel: i32,
        iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
        sample_rate: i32,
        rx_audio_to_radio: Option<RadioAudioQueue>,
        mox: Arc<AtomicBool>,
        // radio.rs's TxEnd::radio_keyed: the radio still sending the end
        // of an over after `mox` drops. Muted the same as MOX.
        radio_keyed: Arc<AtomicBool>,
        mute_local_for_tci: Arc<AtomicBool>,
    ) -> Self {
        Self::start_with_recorder(
            channel,
            iq_buffer,
            sample_rate,
            rx_audio_to_radio,
            mox,
            radio_keyed,
            mute_local_for_tci,
            AudioRecorder::new(),
        )
    }

    /// As start, but writing into `recorder`: a rebuild (sample rate
    /// change) passes the old receiver's, so a recording carries on
    /// through it into the same file.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_recorder(
        channel: i32,
        iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
        sample_rate: i32,
        rx_audio_to_radio: Option<RadioAudioQueue>,
        mox: Arc<AtomicBool>,
        radio_keyed: Arc<AtomicBool>,
        mute_local_for_tci: Arc<AtomicBool>,
        recorder: AudioRecorder,
    ) -> Self {
        let display = Arc::new(Mutex::new(SpectrumDisplay::default()));
        let demod_params = Arc::new(Mutex::new(DemodParams::default()));
        let audio_out: Arc<Mutex<VecDeque<(f32, f32)>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(AUDIO_BUFFER_CAPACITY)));
        let tci_audio_out: Arc<Mutex<VecDeque<(f32, f32)>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(AUDIO_BUFFER_CAPACITY)));
        let waveform_out = Arc::new(Mutex::new(VecDeque::with_capacity(WAVEFORM_TAP_CAPACITY)));
        let iq_out = Arc::new(Mutex::new(VecDeque::with_capacity(IQ_OUT_CAPACITY)));
        let iq_capture = Arc::new(Mutex::new(crate::freq_cal::IqCapture::default()));
        let cw_text = Arc::new(Mutex::new(String::new()));
        let cw_decode_enabled = Arc::new(AtomicBool::new(true));
        let duplex = Arc::new(AtomicBool::new(false));
        let psk_status = Arc::new(Mutex::new(BeaconStatus::default()));
        let psk_beacon_offset = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let iq_buffer_for_clear = Arc::clone(&iq_buffer);
        let radio_mix = Arc::new(Mutex::new(None));
        let radio_mix_for_handle = Arc::clone(&radio_mix);
        let thread = {
            let duplex = Arc::clone(&duplex);
            let display = Arc::clone(&display);
            let demod_params = Arc::clone(&demod_params);
            let audio_out = Arc::clone(&audio_out);
            let tci_audio_out = Arc::clone(&tci_audio_out);
            let waveform_out = Arc::clone(&waveform_out);
            let iq_out = Arc::clone(&iq_out);
            let iq_capture = Arc::clone(&iq_capture);
            let cw_text = Arc::clone(&cw_text);
            let cw_decode_enabled = Arc::clone(&cw_decode_enabled);
            let psk_status = Arc::clone(&psk_status);
            let psk_beacon_offset = Arc::clone(&psk_beacon_offset);
            let recorder = recorder.clone();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                run(
                    channel,
                    iq_buffer,
                    sample_rate,
                    display,
                    demod_params,
                    audio_out,
                    tci_audio_out,
                    waveform_out,
                    iq_out,
                    iq_capture,
                    cw_text,
                    cw_decode_enabled,
                    psk_status,
                    psk_beacon_offset,
                    recorder,
                    rx_audio_to_radio,
                    mox,
                    radio_keyed,
                    duplex,
                    mute_local_for_tci,
                    radio_mix,
                    stop,
                )
            })
        };
        Self {
            display,
            audio_out,
            tci_audio_out,
            waveform_out,
            iq_out,
            iq_capture,
            cw_text,
            cw_decode_enabled,
            duplex,
            psk_status,
            psk_beacon_offset,
            recorder,
            demod_params,
            iq_buffer: iq_buffer_for_clear,
            channel,
            radio_mix: radio_mix_for_handle,
            stop,
            thread: Some(thread),
        }
    }

    /// Main receiver: mix the extra receivers' audio sent to the radio
    /// into this one's rx_audio_to_radio -- see RadioAudioMix.
    pub fn set_radio_audio_mix(&self, mix: Arc<RadioAudioMix>) {
        *self.radio_mix.lock().unwrap() = Some(mix);
    }

    /// Clears accumulated spectrum/waterfall history and WDSP's own
    /// internal recursive-average state -- see the call site's doc
    /// comment (main.rs, tx_spectrum on a fresh PTT) for why this
    /// exists: a long-lived tx_spectrum handle otherwise keeps
    /// blending/scrolling in whatever a *previous*, possibly very
    /// different transmission looked like for many seconds after a
    /// new one starts, since neither the Rust-side waterfall_rows
    /// history (up to WATERFALL_HISTORY rows retained, ~10Hz analyzer
    /// rate -- see that constant's own doc comment) nor WDSP's own
    /// AVERAGE_MODE_LOG_RECURSIVE
    /// accumulator get reset just because a new PTT began.
    ///
    /// BUG FIX (2026-09-17, real report): this used to toggle
    /// SetDisplayAverageMode away to AVERAGE_MODE_NONE and back (its own
    /// C source only resets av_sum when the mode value actually
    /// *changes*) instead of calling a dedicated reset. That only ever
    /// reset the pixel-averaging accumulator, not WDSP's raw-sample
    /// accumulation state (have_samples/IQin_index/IQout_index/
    /// buff_ready in analyzer.c) that the next FFT window gets built
    /// from -- so even with `iq_buffer` cleared above, WDSP's analyzer
    /// could still have some of the ending transmission's raw samples
    /// already latched into its in-progress FFT window, producing one
    /// or two more frames that were part old/part new before genuinely
    /// fresh samples fully displaced them. Confirmed real: clearing
    /// iq_buffer (this fix) plus clearing tx_spectrum_iq in tx.rs's own
    /// mox-off handling (see run()'s doc comment there) both landed and
    /// the stale-signal flash was STILL visible. `ResetPixelBuffers`
    /// (WDSP 2.10.2, see wdsp_sys::ResetPixelBuffers's own doc comment)
    /// is the real, dedicated reset for exactly this: pixel/average
    /// buffers AND the raw-sample accumulation state together, in one
    /// call, with no toggle trick needed.
    pub fn clear_display(&self) {
        *self.display.lock().unwrap() = SpectrumDisplay::default();
        self.iq_buffer.lock().unwrap().clear();
        unsafe {
            wdsp::ResetPixelBuffers(self.channel);
        }
    }

    /// Empties the waterfall, leaving the spectrum trace and meter as
    /// they are -- on a band change, where the old band's rows would be
    /// coloured with the new band's levels.
    pub fn clear_waterfall(&self) {
        let mut d = self.display.lock().unwrap();
        d.waterfall_rows.clear();
        d.waterfall_revision = d.waterfall_revision.wrapping_add(1);
    }

    pub fn mode(&self) -> Mode {
        self.demod_params.lock().unwrap().mode
    }

    /// Current decoded text from the built-in CW decoder -- cloned, not
    /// a reference, since the UI reads this once per frame and the
    /// caller doesn't need to hold the lock any longer than that.
    pub fn cw_text(&self) -> String {
        self.cw_text.lock().unwrap().clone()
    }

    pub fn clear_cw_text(&self) {
        self.cw_text.lock().unwrap().clear();
    }

    /// Pushed from main.rs every frame regardless of change (same
    /// pattern as set_ctun/set_mode etc. below) -- see run()'s own doc
    /// comment on cw_decode_enabled for why the decoder itself needs to
    /// know about the UI's "CW Decode" toggle, not just whether its
    /// panel is being drawn.
    pub fn set_cw_decode_enabled(&self, enabled: bool) {
        self.cw_decode_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Duplex (main.rs's ConnectedState::duplex, pushed every frame):
    /// keep the receiver's audio (speaker, recording, waveform, CW
    /// decoder) going while transmitting. TCI's stream stays muted
    /// during TX either way.
    pub fn set_duplex(&self, duplex: bool) {
        self.duplex.store(duplex, Ordering::Relaxed);
    }

    /// Snapshot of the beacon monitor's measurement, frame counts and
    /// decoded pages (see psk_beacon.rs).
    pub fn psk_status(&self) -> BeaconStatus {
        self.psk_status.lock().unwrap().clone()
    }

    /// Clears the decoded pages and frame counts (not the measurement).
    pub fn clear_psk_status(&self) {
        let mut st = self.psk_status.lock().unwrap();
        st.pages.clear();
        st.frames_ok = 0;
        st.frames_bad = 0;
    }

    /// Where the beacon is expected relative to this receiver's IQ
    /// centre (Hz), or None to idle the monitor.
    pub fn set_psk_beacon_offset(&self, offset_hz: Option<f64>) {
        *self.psk_beacon_offset.lock().unwrap() = offset_hz;
    }

    pub fn width_hz(&self) -> f64 {
        self.demod_params.lock().unwrap().width_hz
    }

    pub fn set_mode(&self, mode: Mode) {
        let mut p = self.demod_params.lock().unwrap();
        p.mode = mode;
    }

    /// See DemodParams::low_cut_hz.
    pub fn low_cut_hz(&self) -> Option<f64> {
        self.demod_params.lock().unwrap().low_cut_hz
    }

    pub fn set_low_cut_hz(&self, low_cut_hz: Option<f64>) {
        self.demod_params.lock().unwrap().low_cut_hz = low_cut_hz;
    }

    /// This receiver's filter edges (DemodParams::passband).
    pub fn passband(&self) -> (f64, f64) {
        self.demod_params.lock().unwrap().passband()
    }

    pub fn set_width_hz(&self, width_hz: f64) {
        let mut p = self.demod_params.lock().unwrap();
        p.width_hz = width_hz;
    }

    pub fn gain(&self) -> f32 {
        self.demod_params.lock().unwrap().gain
    }

    pub fn set_gain(&self, gain: f32) {
        let mut p = self.demod_params.lock().unwrap();
        p.gain = gain.max(0.0);
    }

    pub fn muted(&self) -> bool {
        self.demod_params.lock().unwrap().muted
    }

    /// See DemodParams::muted.
    pub fn set_muted(&self, muted: bool) {
        self.demod_params.lock().unwrap().muted = muted;
    }

    pub fn agc(&self) -> Agc {
        self.demod_params.lock().unwrap().agc
    }

    pub fn set_agc(&self, agc: Agc) {
        let mut p = self.demod_params.lock().unwrap();
        p.agc = agc;
    }

    pub fn agc_params(&self) -> DemodParams {
        *self.demod_params.lock().unwrap()
    }

    /// 1-10 ms: WDSP 2.2.0 keeps the AGC attack in that range (below 1 ms
    /// it left the AGC no look-ahead), so a saved value outside it -- the
    /// slider went 0-20 before -- is brought in here.
    pub fn set_agc_attack_ms(&self, v: i32) {
        self.demod_params.lock().unwrap().agc_attack_ms = v.clamp(1, 10);
    }
    pub fn set_agc_decay_ms(&self, v: i32) {
        self.demod_params.lock().unwrap().agc_decay_ms = v.max(0);
    }
    pub fn set_agc_hang_ms(&self, v: i32) {
        self.demod_params.lock().unwrap().agc_hang_ms = v.max(0);
    }
    /// Also turns Auto AGC off, as moving Thetis's AGC-T slider does -- so
    /// a restore must set agc_auto after this.
    pub fn set_agc_top_db(&self, v: f64) {
        let mut p = self.demod_params.lock().unwrap();
        p.agc_top_db = v;
        p.agc_auto = false;
    }
    pub fn set_agc_auto(&self, v: bool) {
        self.demod_params.lock().unwrap().agc_auto = v;
    }
    pub fn set_agc_fixed_db(&self, v: f64) {
        self.demod_params.lock().unwrap().agc_fixed_db = v.clamp(AGC_FIXED_DB_RANGE.0, AGC_FIXED_DB_RANGE.1);
    }
    pub fn set_agc_slope_db(&self, v: i32) {
        self.demod_params.lock().unwrap().agc_slope_db = v.max(0);
    }
    pub fn set_meter_calibration_db(&self, v: f64) {
        self.demod_params.lock().unwrap().meter_calibration_db = v;
    }

    /// See DemodParams::charly25_preamp1/2's own doc comments.
    pub fn set_charly25_preamp1(&self, v: bool) {
        self.demod_params.lock().unwrap().charly25_preamp1 = v;
    }
    pub fn set_charly25_preamp2(&self, v: bool) {
        self.demod_params.lock().unwrap().charly25_preamp2 = v;
    }

    /// See DemodParams::rf_gain_offset_db.
    pub fn set_rf_gain_offset_db(&self, v: f64) {
        self.demod_params.lock().unwrap().rf_gain_offset_db = v;
    }

    pub fn noise_blanker(&self) -> NoiseBlanker {
        self.demod_params.lock().unwrap().noise_blanker
    }
    pub fn set_noise_blanker(&self, v: NoiseBlanker) {
        self.demod_params.lock().unwrap().noise_blanker = v;
    }

    pub fn nb_threshold(&self) -> f64 {
        self.demod_params.lock().unwrap().nb_threshold
    }
    pub fn set_nb_threshold(&self, v: f64) {
        self.demod_params.lock().unwrap().nb_threshold = v;
    }

    pub fn noise_reduction(&self) -> NoiseReduction {
        self.demod_params.lock().unwrap().noise_reduction
    }
    pub fn set_noise_reduction(&self, v: NoiseReduction) {
        self.demod_params.lock().unwrap().noise_reduction = v;
    }
    pub fn set_nnr_mask_floor_db(&self, v: f64) {
        self.demod_params.lock().unwrap().nnr_mask_floor_db = v.clamp(-50.0, -10.0);
    }
    pub fn set_nnr_premium(&self, v: bool) {
        self.demod_params.lock().unwrap().nnr_premium = v;
    }

    pub fn snb(&self) -> bool {
        self.demod_params.lock().unwrap().snb
    }
    pub fn set_snb(&self, v: bool) {
        self.demod_params.lock().unwrap().snb = v;
    }

    pub fn anf(&self) -> bool {
        self.demod_params.lock().unwrap().anf
    }
    pub fn set_anf(&self, v: bool) {
        self.demod_params.lock().unwrap().anf = v;
    }
    pub fn apf(&self) -> bool {
        self.demod_params.lock().unwrap().apf
    }
    pub fn set_apf(&self, v: bool) {
        self.demod_params.lock().unwrap().apf = v;
    }

    pub fn squelch_enabled(&self) -> bool {
        self.demod_params.lock().unwrap().squelch_enabled
    }
    pub fn set_squelch_enabled(&self, v: bool) {
        self.demod_params.lock().unwrap().squelch_enabled = v;
    }
    pub fn squelch_level(&self) -> f32 {
        self.demod_params.lock().unwrap().squelch_level
    }
    pub fn set_squelch_level(&self, v: f32) {
        self.demod_params.lock().unwrap().squelch_level = v.clamp(0.0, 100.0);
    }

    pub fn binaural(&self) -> bool {
        self.demod_params.lock().unwrap().binaural
    }
    pub fn set_binaural(&self, v: bool) {
        self.demod_params.lock().unwrap().binaural = v;
    }

    /// See DemodParams::audio_pan.
    pub fn audio_pan(&self) -> f32 {
        self.demod_params.lock().unwrap().audio_pan
    }
    pub fn set_audio_pan(&self, v: f32) {
        self.demod_params.lock().unwrap().audio_pan = v.clamp(-1.0, 1.0);
    }

    pub fn eq(&self) -> EqualizerParams {
        self.demod_params.lock().unwrap().eq
    }
    pub fn set_eq(&self, eq: EqualizerParams) {
        self.demod_params.lock().unwrap().eq = eq;
    }

    /// Enables/disables CTUN and sets the current offset (Hz) from the
    /// hardware/LO frequency to the CTUN'd listen frequency. Callers
    /// should pass offset_hz: 0.0 when disabling.
    pub fn set_ctun(&self, ctun: bool, offset_hz: f64) {
        let mut p = self.demod_params.lock().unwrap();
        p.ctun = ctun;
        p.ctun_offset_hz = offset_hz;
    }

    /// See DemodParams::zoom/pan's doc comment. Picked up by the
    /// analyzer thread's next iteration (SpectrumAnalyzer::set_zoom_pan,
    /// edge-detected there -- cheap to call every frame regardless of
    /// whether either value actually changed, same convention as
    /// set_ctun/set_lo_frequency_hz below).
    pub fn set_zoom_pan(&self, zoom: i32, pan: f32) {
        let mut p = self.demod_params.lock().unwrap();
        p.zoom = zoom.max(1);
        p.pan = pan.clamp(-1.0, 1.0);
    }

    /// Mirrors the actual hardware/LO frequency into the analyzer thread
    /// -- see DemodParams::lo_frequency_hz's doc comment for why.
    pub fn set_lo_frequency_hz(&self, hz: f64) {
        self.demod_params.lock().unwrap().lo_frequency_hz = hz;
    }

    /// Clone of the shared DemodParams handle, for other consumers
    /// (e.g. a rigctl server) that need to read/write mode and filter
    /// width directly rather than through SpectrumHandle's own methods.
    /// Same underlying Mutex, so changes are visible everywhere either
    /// way.
    pub fn demod_params_handle(&self) -> Arc<Mutex<DemodParams>> {
        Arc::clone(&self.demod_params)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for SpectrumHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod squelch_tests {
    use super::*;

    #[test]
    fn frame_decimator_spreads_the_slower_rate() {
        // 30 analyzer frames a second; a 7 /s waterfall gets 7 of them,
        // never two in a row, and the faster rate gets them all.
        let mut d = FrameDecimator::default();
        let kept: Vec<bool> = (0..30).map(|_| d.keep(7, 30)).collect();
        assert_eq!(kept.iter().filter(|&&k| k).count(), 7);
        assert!(!kept.windows(2).any(|w| w[0] && w[1]));
        let mut d = FrameDecimator::default();
        assert!((0..30).all(|_| d.keep(30, 30)));
        // Over a long run the rate is exact.
        let mut d = FrameDecimator::default();
        assert_eq!((0..3000).filter(|_| d.keep(10, 30)).count(), 1000);
    }

    #[test]
    fn tx_filter_is_placed_for_the_mode() {
        let f = Some((200.0, 2600.0));
        assert_eq!(tx_passband_for(Mode::Usb, 2700.0, None, None), passband_for(Mode::Usb, 2700.0), "follows RX");
        assert_eq!(tx_passband_for(Mode::Usb, 2700.0, None, f), (200.0, 2600.0));
        assert_eq!(tx_passband_for(Mode::Digu, 2700.0, None, f), (200.0, 2600.0));
        assert_eq!(tx_passband_for(Mode::Lsb, 2700.0, None, f), (-2600.0, -200.0));
        assert_eq!(tx_passband_for(Mode::Digl, 2700.0, None, f), (-2600.0, -200.0));
        assert_eq!(tx_passband_for(Mode::Am, 2700.0, None, f), (-2600.0, 2600.0));
        assert_eq!(tx_passband_for(Mode::Fmn, 2700.0, None, f), (-2600.0, 2600.0));
        assert_eq!(tx_passband_for(Mode::Cwu, 500.0, None, f), passband_for(Mode::Cwu, 500.0), "CW keeps RX's");
    }

    #[test]
    fn pan_follows_wdsps_law() {
        assert_eq!(pan_gains(0.0), (1.0, 1.0));
        let (l, r) = pan_gains(-1.0);
        assert_eq!(l, 1.0);
        assert!(r.abs() < 1e-6, "left only: {r}");
        let (l, r) = pan_gains(1.0);
        assert!(l.abs() < 1e-6 && r == 1.0, "right only: {l}");
        // Halfway right: WDSP's pan 0.75, sin(0.75 pi) on the left.
        let (l, r) = pan_gains(0.5);
        assert!((l - 0.70710677).abs() < 1e-6 && r == 1.0, "{l}");
    }

    #[test]
    fn digital_modes_start_at_0_hz() {
        assert_eq!(passband_for(Mode::Digu, 2800.0), (0.0, 2800.0));
        assert_eq!(passband_for(Mode::Digl, 2800.0), (-2800.0, 0.0));
        // SSB keeps its 150 Hz low cut.
        assert_eq!(passband_for(Mode::Usb, 2700.0), (150.0, 2700.0));
        // A low cut of its own (TCI's rx_filter_band, the Low cut control).
        assert_eq!(passband_with_low_cut(Mode::Usb, 2700.0, Some(300.0)), (300.0, 2700.0));
        assert_eq!(passband_with_low_cut(Mode::Lsb, 2700.0, Some(300.0)), (-2700.0, -300.0));
        assert_eq!(passband_with_low_cut(Mode::Digu, 2800.0, Some(200.0)), (200.0, 2800.0));
        assert_eq!(passband_with_low_cut(Mode::Digl, 2800.0, Some(200.0)), (-2800.0, -200.0));
        assert_eq!(passband_with_low_cut(Mode::Usb, 500.0, Some(1000.0)), (400.0, 500.0), "100 Hz inside");
        assert_eq!(passband_with_low_cut(Mode::Digu, 3000.0, Some(2000.0)), (2000.0, 3000.0), "above 1000 Hz");
        assert_eq!(passband_with_low_cut(Mode::Am, 3000.0, Some(300.0)), (-3000.0, 3000.0), "no low cut");
        assert_eq!(tx_passband_for(Mode::Usb, 2700.0, Some(300.0), None), (300.0, 2700.0), "TX follows it");
        assert_eq!(passband_for(Mode::Lsb, 2700.0), (-2700.0, -150.0));
    }

    #[test]
    fn squelch_maps_level_per_mode() {
        assert_eq!(Squelch::for_mode(Mode::Fmn, false, 50.0), Squelch::Off);
        assert_eq!(Squelch::for_mode(Mode::Fmn, true, 0.0), Squelch::Fm(1.0));
        assert_eq!(Squelch::for_mode(Mode::Fmn, true, 100.0), Squelch::Fm(0.01));
        assert_eq!(Squelch::for_mode(Mode::Usb, true, 100.0), Squelch::Voice(0.75));
        assert_eq!(Squelch::for_mode(Mode::Am, true, 0.0), Squelch::Am(-160.0));
        assert_eq!(Squelch::for_mode(Mode::Cwu, true, 50.0), Squelch::Off);
        assert!(!Squelch::available(Mode::Digu));
        assert!(Squelch::available(Mode::Lsb));
    }
}

#[cfg(test)]
mod level_tests {
    use super::*;

    /// RMS of the left channel after settling, for a carrier `make(n)`.
    fn level(ch: i32, mode: Mode, agc: Agc, make: &dyn Fn(usize) -> (f64, f64)) -> f64 {
        let mut a = SpectrumAnalyzer::open(ch, 48_000);
        let params = DemodParams { mode, width_hz: default_width_hz(mode), agc, ..DemodParams::default() };
        let pb = passband_for(mode, params.width_hz);
        let (mut sum, mut count) = (0.0, 0usize);
        for b in 0..300 {
            let iq: Vec<IqSample> = (0..BUFFER_SIZE)
                .map(|k| {
                    let (re, im) = make(b * BUFFER_SIZE + k);
                    IqSample { i: (re * IQ_NORM) as i32, q: (im * IQ_NORM) as i32 }
                })
                .collect();
            let out = a.demod(&iq, params, pb);
            if b >= 150 {
                for (l, _) in out {
                    sum += (l as f64) * (l as f64);
                    count += 1;
                }
            }
        }
        (sum / count as f64).sqrt()
    }

    /// As level(), with any DemodParams (lo_frequency_hz, CTUN, APF...).
    fn level_with(ch: i32, params: DemodParams, make: &dyn Fn(usize) -> (f64, f64)) -> f64 {
        let mut a = SpectrumAnalyzer::open(ch, 48_000);
        let pb = passband_for(params.mode, params.width_hz);
        let (mut sum, mut count) = (0.0, 0usize);
        for b in 0..300 {
            let iq: Vec<IqSample> = (0..BUFFER_SIZE)
                .map(|k| {
                    let (re, im) = make(b * BUFFER_SIZE + k);
                    IqSample { i: (re * IQ_NORM) as i32, q: (im * IQ_NORM) as i32 }
                })
                .collect();
            let out = a.demod(&iq, params, pb);
            if b >= 150 {
                for (l, _) in out {
                    sum += (l as f64) * (l as f64);
                    count += 1;
                }
            }
        }
        (sum / count as f64).sqrt()
    }

    /// Auto AGC's pieces: the noise floor of a spectrum of white noise
    /// (some strong carriers on it shouldn't lift it), turned into the
    /// passband's noise power, lands near the real one; and
    /// agc_top_for_threshold is WDSP's own SetRXAAGCThresh. Ignored: a
    /// WDSP channel -- run alone with
    /// `cargo test --bin hpsdr-rs auto_agc -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn auto_agc_finds_the_noise_floor_and_matches_wdsp() {
        let fs = 48_000.0;
        let ch = 31;
        let mut a = SpectrumAnalyzer::open(ch, fs as i32);
        let usb = DemodParams { mode: Mode::Usb, width_hz: 2700.0, ..DemodParams::default() };
        let (lo, hi) = passband_for(usb.mode, usb.width_hz);
        // Complex white noise, sigma 1e-4 per part, plus three carriers.
        let sigma = 1e-4;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut uniform = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let mut nf = NoiseFloor::new();
        let mut floor = None;
        let mut n = 0usize;
        for _ in 0..(fs as usize * 8 / BUFFER_SIZE) {
            let iq: Vec<IqSample> = (0..BUFFER_SIZE)
                .map(|_| {
                    n += 1;
                    let (u1, u2) = (uniform(), uniform());
                    let r = sigma * (-2.0 * u1.ln()).sqrt();
                    let (mut re, mut im) = (r * (std::f64::consts::TAU * u2).cos(), r * (std::f64::consts::TAU * u2).sin());
                    for f in [-9000.0, 3000.0, 12000.0] {
                        let p = std::f64::consts::TAU * f * n as f64 / fs;
                        re += 1e-2 * p.cos();
                        im += 1e-2 * p.sin();
                    }
                    IqSample { i: (re * IQ_NORM) as i32, q: (im * IQ_NORM) as i32 }
                })
                .collect();
            let _ = a.demod(&iq, usb, (lo, hi));
            if let (Some(s), _) = a.feed(&iq) {
                if let Some(f) = nf.update(&s, SPECTRUM_FPS) {
                    floor = Some(f);
                } else {
                    // Past the first (fast) frame: settle at the normal rate.
                    nf.fast_until = Some(std::time::Instant::now());
                }
            }
        }
        let floor = floor.expect("a floor") as f64;
        let pixels_wide = SPECTRUM_WIDTH as f64;
        let measured = floor + 10.0 * ((hi - lo) * pixels_wide / fs).log10();
        let real = 10.0 * (2.0 * sigma * sigma * (hi - lo) / fs).log10();
        println!("floor {floor:.1} dB/pixel -> passband noise {measured:.1} dB, real {real:.1} dB");
        assert!((measured - real).abs() < 6.0, "measured {measured:.1} vs real {real:.1}");

        // The formula against WDSP's own, with this channel's passband
        // and slope set by demod().
        for thresh in [-120.0, -100.0, -80.0] {
            let mut top = 0.0;
            unsafe {
                wdsp::SetRXAAGCThresh(ch, thresh, pixels_wide, fs);
                wdsp::GetRXAAGCTop(ch, &mut top);
            }
            let ours = agc_top_for_threshold(thresh, hi - lo, pixels_wide, fs, usb.agc_slope_db);
            println!("thresh {thresh}: WDSP top {top:.2}, ours {ours:.2}");
            assert!((top.clamp(0.0, 120.0) - ours).abs() < 0.01, "thresh {thresh}: WDSP {top} ours {ours}");
        }
    }

    /// The manual notches and the APF in the real WDSP chain: a notch at
    /// a tone's RF frequency (LO + its offset, with and without CTUN)
    /// takes it out only with TNF on, one elsewhere doesn't; the APF
    /// lifts a tone on the CW pitch against one off it. Ignored: WDSP
    /// channels and the shared notch list -- run alone with
    /// `cargo test --bin hpsdr-rs notches_and_apf -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn notches_and_apf_act_where_they_should() {
        let tau = std::f64::consts::TAU;
        let fs = 48_000.0;
        let lo = 14_000_000.0;
        // Which sign of baseband offset USB hears (see IqSample's
        // real/imaginary note): the louder of the two.
        let tone = |f: f64| move |n: usize| {
            let p = tau * f * n as f64 / fs;
            (1e-3 * p.cos(), 1e-3 * p.sin())
        };
        let usb = DemodParams { mode: Mode::Usb, width_hz: 2700.0, agc: Agc::Off, lo_frequency_hz: lo, ..DemodParams::default() };
        let sign = if level_with(23, usb, &tone(1000.0)) > level_with(23, usb, &tone(-1000.0)) { 1.0 } else { -1.0 };
        // main.rs's CTUN offset is + when listening above the LO: check
        // that holds here (narrow CW filter, so only one sign hears it).
        {
            let cw = DemodParams { mode: Mode::Cwu, width_hz: 200.0, ctun: true, ..usb };
            let at = sign * (500.0 + cw_pitch_hz());
            let up = level_with(30, DemodParams { ctun_offset_hz: 500.0, ..cw }, &tone(at));
            let down = level_with(30, DemodParams { ctun_offset_hz: -500.0, ..cw }, &tone(at));
            assert!(up > 100.0 * down, "CTUN +500 listens 500 Hz above the LO");
        }
        let db = |v: f64| 20.0 * v.log10();

        let cases: [(&str, DemodParams, f64, f64); 3] = [
            ("no CTUN", usb, 1000.0, lo + 1000.0),
            // CTUN 500 Hz up: a tone 1500 Hz above the LO is heard at 1000.
            ("CTUN", DemodParams { ctun: true, ctun_offset_hz: 500.0, ..usb }, 1500.0, lo + 1500.0),
            // A transverter-style RF tune frequency.
            ("RF LO", DemodParams { lo_frequency_hz: 144_000_000.0, ..usb }, 1000.0, 144_001_000.0),
        ];
        for (i, (name, params, offset, rf)) in cases.into_iter().enumerate() {
            let ch = 24 + i as i32;
            let make = tone(sign * offset);
            set_notches(vec![Notch { frequency_hz: rf, width_hz: 200.0 }]);
            set_tnf(false);
            let off = level_with(ch, params, &make);
            set_tnf(true);
            let on = level_with(ch, params, &make);
            set_notches(vec![Notch { frequency_hz: rf + 600.0, width_hz: 200.0 }]);
            let elsewhere = level_with(ch, params, &make);
            println!("{name}: TNF off {:.1} dB, on {:.1} dB, notch 600 Hz away {:.1} dB", db(off), db(on), db(elsewhere));
            assert!(db(off) - db(on) > 20.0, "{name}: the notch takes the tone out");
            assert!((db(off) - db(elsewhere)).abs() < 1.5, "{name}: a notch elsewhere leaves it");
        }
        set_notches(Vec::new());
        set_tnf(false);

        // APF: CWU, peak on the pitch, full gain, narrow.
        set_apf_settings(ApfSettings { kind: 3, tune_hz: 0, bandwidth_hz: 50, gain: 100 });
        let cw = DemodParams { mode: Mode::Cwu, width_hz: 500.0, ..usb };
        let pitch = cw_pitch_hz();
        let ratio = |apf: bool| {
            let p = DemodParams { apf, ..cw };
            db(level_with(27, p, &tone(sign * pitch))) - db(level_with(28, p, &tone(sign * (pitch + 150.0))))
        };
        let (without, with) = (ratio(false), ratio(true));
        println!("APF: on-pitch vs 150 Hz off, without {without:.1} dB, with {with:.1} dB");
        assert!(with - without > 6.0, "the APF lifts the pitch against 150 Hz off it");
        // Not in USB.
        let usb_apf = |apf: bool| db(level_with(29, DemodParams { apf, ..usb }, &tone(sign * pitch)));
        assert!((usb_apf(true) - usb_apf(false)).abs() < 0.5, "no APF outside CW");
        set_apf_settings(ApfSettings::DEFAULT);
    }

    /// Measurement, not a check: prints the demodulated level of a
    /// 1 kHz tone in SSB (each AGC) and in FM (several deviations).
    #[test]
    #[ignore]
    fn fm_vs_ssb_level() {
        let tau = std::f64::consts::TAU;
        let fs = 48_000.0;
        for amp in [1e-2, 1e-4] {
            for agc in [Agc::Off, Agc::Medium] {
                for (mode, f) in [(Mode::Usb, 1000.0), (Mode::Usb, -1000.0)] {
                    let r = level(20, mode, agc, &|n| {
                        let p = tau * f * n as f64 / fs;
                        (amp * p.cos(), amp * p.sin())
                    });
                    println!("USB tone {f:+} Hz amp {amp:e} {agc:?}: rms {r:.4} ({:.1} dBFS)", 20.0 * r.log10());
                }
            }
        }
        for dev in [1000.0, 2500.0, 5000.0] {
            let r = level(21, Mode::Fmn, Agc::Medium, &|n| {
                let t = n as f64 / fs;
                let p = dev / 1000.0 * (tau * 1000.0 * t).sin();
                (1e-3 * p.cos(), 1e-3 * p.sin())
            });
            println!("FM 1 kHz tone dev {dev} Hz: rms {r:.4} ({:.1} dBFS)", 20.0 * r.log10());
        }
        // Noise only: a cheap LCG Gaussian-ish (sum of 4 uniforms).
        let noise = |n: usize, seed: u64| {
            let mut x = (n as u64).wrapping_mul(6364136223846793005).wrapping_add(seed);
            let mut acc = 0.0;
            for _ in 0..4 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                acc += (x >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
            }
            acc
        };
        for amp in [1e-6, 1e-5] {
            for (mode, agc) in [(Mode::Usb, Agc::Off), (Mode::Usb, Agc::Medium), (Mode::Fmn, Agc::Medium)] {
                let r = level(22, mode, agc, &|n| (amp * noise(n, 1), amp * noise(n, 7)));
                println!("noise amp {amp:e} {mode:?} {agc:?}: rms {r:.4} ({:.1} dBFS)", 20.0 * r.log10());
            }
        }
    }
}

#[cfg(test)]
mod radio_audio_mix_tests {
    use super::*;

    fn source(mix: &Arc<RadioAudioMix>, id: usize, samples: usize, value: (f32, f32)) -> (RadioAudioMixEntry, Arc<AtomicBool>) {
        let queue = Arc::new(Mutex::new(std::iter::repeat_n(value, samples).collect::<VecDeque<_>>()));
        let enabled = Arc::new(AtomicBool::new(true));
        (mix.add(id, queue, Arc::clone(&enabled)), enabled)
    }

    fn queued(mix: &RadioAudioMix, id: usize) -> usize {
        mix.sources.lock().unwrap().iter().find(|s| s.id == id).unwrap().queue.lock().unwrap().len()
    }

    /// Nothing until RADIO_MIX_PRIME is queued; then mixed in, each side
    /// on its own side (Pan), keeping RADIO_MIX_PRIME in hand, clamped.
    #[test]
    fn primes_then_mixes_and_clamps() {
        let mix = Arc::new(RadioAudioMix::default());
        let (_entry, _) = source(&mix, 1, RADIO_MIX_PRIME - 1, (0.25, 0.0));
        let mut out = vec![(0.5, 0.5); 100];
        mix.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == (0.5, 0.5)), "not primed yet");

        mix.sources.lock().unwrap()[0].queue.lock().unwrap().push_back((0.25, 0.0));
        mix.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == (0.75, 0.5)), "{:?}", out[0]);
        assert_eq!(queued(&mix, 1), RADIO_MIX_PRIME - 100);

        let (_entry2, _) = source(&mix, 2, RADIO_MIX_PRIME, (0.5, 0.0));
        let mut out = vec![(0.5, 0.5); 10];
        mix.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == (1.0, 0.5)), "clamped: {:?}", out[0]);
    }

    /// A backlog (the receiver filled its queue while not sent, or while
    /// transmitting) is trimmed to RADIO_MIX_PRIME, so it isn't heard
    /// late; switched off, it isn't mixed; closed, it's gone.
    #[test]
    fn trims_backlog_and_follows_enable_and_close() {
        let mix = Arc::new(RadioAudioMix::default());
        let (entry, enabled) = source(&mix, 1, AUDIO_BUFFER_CAPACITY, (0.25, 0.25));
        let mut out = vec![(0.0, 0.0); 10];
        mix.mix_into(&mut out);
        assert_eq!(queued(&mix, 1), RADIO_MIX_PRIME - 10);

        enabled.store(false, Ordering::Relaxed);
        let mut out = vec![(0.0, 0.0); 10];
        mix.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == (0.0, 0.0)));

        drop(entry);
        assert!(mix.sources.lock().unwrap().is_empty());
    }
}
