/*
    TXA (WDSP's transmit chain) wrapper: takes mic/TX audio captured by
    audio.rs's MicInput, runs it through WDSP's TXA processing, and
    produces TX IQ samples at the radio's DUC rate for radio.rs's
    sender threads to stream out when MOX (PTT) is asserted.

    CONFIDENCE LEVEL, please read before trusting this blindly --
    this is the least-verified file in the whole project:

    - Every WDSP call for the RX/RXA side elsewhere in this codebase
      (spectrum.rs) was confirmed against a working reference
      implementation before being written. This file was NOT: there is
      no confirmed reference for the TXA call sequence, so everything
      here is inferred by symmetry with the confirmed RXA pattern (same
      OpenChannel/fexchange0 shape, mirrored: audio in instead of IQ
      in, IQ out instead of audio out) plus the WDSP header's own
      function names. That symmetry is a reasonable bet, not a
      confirmed fact.
    - In particular: whether fexchange0 is really the correct exchange
      function for a TXA (type_=1) channel -- as opposed to a separate,
      differently-named TX exchange function that isn't in this
      project's current wdsp_sys bindings -- is unconfirmed. If TX
      audio comes out silent, distorted, or fexchange0 errors out on a
      TXA channel, this is the first thing to check.
    - ALC is enabled with conservative fixed attack/decay/hang and
      WDSP's own internal default target level (there's no exposed
      Set*ALC target/top function in the current bindings, unlike
      RXA's AGC) -- not tuned or verified against real RF output.
    - FIXED, but noted in case it recurs in a different form: an
      earlier version used TX_CHANNEL=1000 (reasoning: "must be
      globally unique, distinct from any RX channel"), which segfaulted
      the whole process immediately on enabling TX -- almost certainly
      OpenChannel indexing "channel" directly into a small fixed-size
      C array with no bounds checking. RXA and TXA are separate
      internal tables (that's what OpenChannel's type_ param is for),
      so TX_CHANNEL only needs to be unique among other TXA channels,
      not globally; it's 0 now. If a segfault reappears immediately on
      enabling TX after some future change, a too-large or otherwise
      out-of-range id passed to any Set*() / Get*() call in this file is
      the first thing to suspect.

    DO NOT key this into an antenna without first verifying, into a
    dummy load at reduced drive, that: MOX actually gates transmission
    (never transmits unless explicitly armed), the audio isn't garbled,
    and ALC is actually preventing overdrive. See radio.rs for the
    equally-unverified protocol-level MOX/TX-IQ framing this feeds.

    PureSignal (Phase 2 -- see the plan doc for the full multi-phase
    story): feeds forward TX IQ and the two feedback streams radio.rs
    already demuxes into WDSP's calcc engine (feed_ps -> pscc), which lives
    inside this same TXA channel with no separate OpenChannel needed.
    Feedback arrives with real network latency behind the corresponding
    TX audio it's paired with here (see drain_ps_feedback) -- any
    chunk where it hasn't caught up yet simply skips the PS feed rather
    than stalling the real-time audio loop, which is expected/normal
    right after PTT, not an error. Forward TX IQ and RX-feedback are
    paired 1:1, both protocols -- see drain_ps_feedback's doc comment
    for a real bug this used to have here (an unnecessary 2:1 RX-
    feedback decimation, confirmed via real hardware A/B against
    piHPSDR to be actively suppressing Feedback Level). Like everything
    else in this file, none of this has a confirmed-working reference
    for the exact call cadence/timing -- Phase 4's real-hardware
    verification is what actually validates it.
*/

use crate::radio::{
    CwKeyerAtomics, CwLive, IqSample, TX_AUDIO_SOURCE_LOCAL_MIC, TX_AUDIO_SOURCE_RADIO_MIC,
};
use crate::spectrum::{DemodParams, EqBandCount, EqualizerParams, Mode};
use crate::wdsp_sys as wdsp;
use std::collections::VecDeque;
use std::ffi::CString;
use std::os::raw::c_int;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// WDSP's C internals almost certainly index "channel" directly into a
// small fixed-size array with no bounds checking (typical for this
// style of embedded DSP library).
//
// Two hardcoded guesses here both crashed, for opposite reasons:
//   - channel=1000 ("must be globally unique") segfaulted immediately
//     on enabling TX -- almost certainly out-of-bounds on that array.
//   - channel=0 (assuming RXA and TXA are separate internal tables,
//     since that's what OpenChannel's type_ parameter suggests) also
//     segfaulted, but inside spectrum::run() -- the *RX* thread --
//     meaning it wasn't out-of-bounds, it collided with and corrupted
//     the already-running RXA channel 0's own state. So RXA and TXA
//     apparently do NOT have separate channel-number namespaces after
//     all, at least not for channel 0.
//
// Given two wrong guesses at a fixed constant, TxProcessor now takes
// its channel number as a parameter instead: the caller (main.rs)
// passes one derived from the actual number of RX channels open this
// session (RadioSession::iq_buffers.len()), which is structurally
// guaranteed distinct from every RX channel actually in use, and is
// always small (bounded by real receiver hardware, typically <=7) --
// as opposed to another arbitrary hardcoded number that might still
// collide with a future RX channel or exceed some still-unknown array
// bound. If this *still* segfaults, the channel-as-array-index theory
// itself may be wrong, or there's a different fixed bound (e.g. a
// MAX_CHANNELS-style constant) worth checking directly against your
// WDSP source if you have it.

// Confirmed against a working reference (rustyHPSDR): matches its
// microphone_buffer_size and fft_size exactly. An earlier version of
// this file used 1024 for both in_size and dsp_size (mirroring RX's
// own chunking by unconfirmed guess) -- both wrong: they're supposed
// to be different values, and neither was 1024.
const TX_BUFFER_SIZE: usize = 512;
const TX_FFT_SIZE: i32 = 2048;

// ~0.25s of TX IQ at a typical 192ksps DUC rate -- same "small ring
// buffer, drop oldest on overflow" reasoning as every other buffer in
// this project (see radio.rs's IQ_BUFFER_CAPACITY comment): a backlog
// here becomes added key-down latency, not something that
// self-corrects.
const TX_IQ_BUFFER_CAPACITY: usize = 200_000;

/// The end of a voice over (see radio.rs's TxEnd): when MOX drops, the
/// audio already queued for it (a TCI client's lead, or the mic's) goes
/// through the TXA chain, then blocks of silence until it has emptied --
/// two blocks in a row below TXA_TAIL_QUIET_PEAK, at least
/// TXA_TAIL_MIN_SILENT and at most TXA_TAIL_MAX_SILENT of them -- into
/// tx_iq, which the sender sends before it unkeys. REAL REPORT
/// (ThetisLink tester, measured): released mid-word the chain held 75-85
/// ms of speech (needing 12 blocks of silence), and a TCI client 85-97 ms
/// of queued audio; both used to come out at the start of the next over.
/// The chain's own floor measured about 0.001.
const TXA_TAIL_MIN_SILENT: usize = 3;
const TXA_TAIL_MAX_SILENT: usize = 16;
const TXA_TAIL_QUIET_PEAK: f32 = 0.002;
/// The most queued audio sent on after MOX drops, in ms.
const TXA_TAIL_MAX_QUEUED_MS: usize = 200;

/// What the over now ending carried, for its end -- see
/// TXA_TAIL_MIN_SILENT.
#[derive(Clone, Copy)]
enum Over {
    /// Nothing through the TXA chain (CW, or released during TX delay).
    Nothing,
    /// Tune or Two Tone: the chain is emptied, its output dropped.
    Carrier(TxParams),
    /// Speech: its end goes out.
    Voice(TxParams),
}

/// How long the TX thread may go without a pass of its loop, while
/// transmitting, before the watchdog in TxHandle::start drops MOX. The
/// loop passes every ~11 ms (one chunk) whenever MOX is on, in every
/// mode, so this is only ever reached by a stuck thread. REAL REPORT
/// (G2, g2-test-7): a deadlock stopped the TX thread mid-over, and the
/// radio stayed keyed, sending silence, until the program was killed.
const TX_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(2);

/// Same convention as spectrum.rs's own (private) IQ_NORM -- 2^23,
/// scaling a 24-bit signed sample to [-1.0, 1.0].
const PS_IQ_NORM: f32 = 8_388_608.0;

/// ~0.25s of TX spectrum-display IQ at a typical 192ksps DUC rate --
/// same "small ring buffer, drop oldest" reasoning as TX_IQ_BUFFER_CAPACITY.
const TX_SPECTRUM_IQ_CAPACITY: usize = 50_000;

/// ~0.3s at 48kHz -- same "small ring buffer, drop oldest" reasoning
/// as the other capacities above. See TxHandle::tx_audio_monitor's doc
/// comment for what this is for.
const TX_AUDIO_MONITOR_CAPACITY: usize = 14_400;

/// Capacity for waveform_tap specifically -- NOT shared with
/// TX_AUDIO_MONITOR_CAPACITY above, deliberately: that one feeds real
/// listen-through-speakers playback, so it's kept small on purpose
/// (backlog there is real added latency), but waveform_tap is a
/// display-only, never-drained peek tap (see main.rs's
/// draw_audio_waveform) where a longer window is purely cosmetic -- see
/// spectrum.rs's identical WAVEFORM_TAP_CAPACITY for the RX side of the
/// same display. ~750ms at 48kHz -- must be at least main.rs's
/// WAVEFORM_WINDOW_SAMPLES.
const WAVEFORM_TAP_CAPACITY: usize = 36_000;

/// Reference ALC decay (ms) -- piHPSDR's own confirmed value.
///
/// TRIED AND REVERTED: a TCI-only 300ms override (30x this), on the
/// theory that slowing how fast ALC gain rides up during TCI's real,
/// repeating quiet stretches (confirmed via WDSP's own mic_pk meter --
/// see SetTXAALCMaxGain's doc comment for the pumping mechanism this
/// retriggers) would reduce the resulting power pumping without
/// touching attack's fast overdrive protection. Real-hardware test
/// showed the opposite: mic_pk swung even WIDER (0.57-2.06 vs the
/// previous 0.57-0.88) and alc_gain never settled back to 0 anymore,
/// chasing the input with a 300ms lag instead of responding cleanly --
/// an asymmetric fast-attack/slow-decay pairing made the loop more
/// underdamped, not less. Reverted; the underlying defect is in
/// WSJT-X's own TCI Tune-audio generation and isn't fixable by
/// retuning this project's ALC.
const ALC_DECAY_DEFAULT_MS: i32 = 10;

// BUG FIX (removed a real one): this file used to 2:1-decimate
// (average) RX-feedback samples before pairing them with TX-feedback
// for pscc/psccF, on the claim that "DDC0 (RX-feedback) delivers
// samples at ~2x the packet rate of DDC1 (TX-feedback), despite both
// being configured identically at 192ksps" on Protocol 2 -- introduced
// in the original PureSignal Phase 2/3 commit, which *also* says in
// its own message "PS Phase 2/3 not yet verified against real
// hardware (Phase 4)", i.e. before any actual hardware test of PS
// existed to have confirmed this. Confirmed wrong two ways: (1)
// piHPSDR's radio.c requests the IDENTICAL rate expression for both
// (`create_pure_signal_receiver(PS_TX_FEEDBACK, ..., 192000, ...)` and
// same for PS_RX_FEEDBACK); (2) this project's own radio.rs already
// requests both DDC0 and DDC1 at the same 192_000 (see
// p2_sender_loop's PureSignal DDC-rate comment) -- there was never a
// real 2x rate mismatch to correct for. The averaging was actively
// harmful: boxcar-averaging pairs of complex feedback samples smooths
// exactly the two-tone envelope peaks WDSP's calcc engine measures,
// suppressing the reported Feedback Level -- confirmed via real
// hardware A/B against piHPSDR on the same radio at the same drive
// (piHPSDR: Feedback Level 158 at 75W; hpsdr-rs before this fix: ~60
// at the same 75W). Removed entirely; both feedback streams are now
// paired 1:1, matching both confirmed references.

#[derive(Copy, Clone, Default)]
pub struct TxDisplay {
    /// Peak mic input level, roughly 0.0-1.0-ish (units not confirmed
    /// -- see module note). For a simple TX level bar in the UI.
    pub mic_pk: f64,
    /// Average ALC gain reduction. WDSP convention for this value
    /// (dB? linear? sign?) is not confirmed against a reference --
    /// treat the UI meter built from this as relative/qualitative
    /// ("is ALC doing something") rather than a calibrated reading.
    pub alc_av: f64,
    /// The Mic level meter (main window, Settings -> TX): peak level of
    /// the selected TX audio source after Mic Gain, dBFS (0 = full
    /// scale), with a falling peak (see MicLevelMeter). Measured while
    /// receiving too, unlike mic_pk: WDSP's TXA chain only runs while
    /// transmitting. MIC_LEVEL_FLOOR_DB with nothing coming in.
    pub mic_level_db: f32,
    /// VOX wants to transmit (see VoxDetector): the level reached the
    /// threshold within the hang time. main.rs's frame_logic keys MOX on
    /// it, in voice modes only.
    pub vox_keyed: bool,
}

/// VOX threshold's default and range, dBFS (after Mic Gain). -20 dB is
/// Thetis's default.
pub const VOX_THRESHOLD_DEFAULT_DB: f32 = -20.0;
pub const VOX_THRESHOLD_RANGE_DB: (f32, f32) = (-60.0, 0.0);
/// VOX hang time's default and range, ms. 500 ms is Thetis's default
/// (its DEXP hold); its range is 1-2000.
pub const VOX_HANG_DEFAULT_MS: u32 = 500;
pub const VOX_HANG_RANGE_MS: (u32, u32) = (50, 2000);
/// Anti-VOX gain's default and range, dB: VOX needs the mic to beat the
/// PC speakers' level times this (see VoxDetector). +10 dB and -60..+60
/// are Thetis's; this range leaves out the far ends.
pub const ANTIVOX_GAIN_DEFAULT_DB: f32 = 10.0;
pub const ANTIVOX_GAIN_RANGE_DB: (f32, f32) = (-20.0, 40.0);
/// How fast anti-VOX's speaker level falls, dB a second. Its peak has to
/// outlast the time from the speaker to the mic and through the mic's
/// own buffering, tens of ms, or the receiver's own sound, arriving at
/// the mic after it was measured, would key VOX.
const ANTIVOX_FALL_DB_PER_S: f32 = 40.0;
/// VOX's unkey guard's default and range, ms: for this long after a
/// transmission ends, the mic can't key VOX (see VoxDetector).
pub const VOX_GUARD_DEFAULT_MS: u32 = 600;
pub const VOX_GUARD_RANGE_MS: (u32, u32) = (0, 1500);
/// Audio kept while receiving with VOX on, ms, so the start of the first
/// word -- the sound that set VOX off -- is sent rather than lost. As
/// Thetis's VOX lookahead (default 60 ms). Transmit audio is that much
/// later throughout the transmission.
const VOX_LOOKAHEAD_MS: usize = 60;

/// VOX: keyed while the level after Mic Gain is at or above the
/// threshold, and for the hang time after it last was. REAL REQUEST
/// (2026-12-18). Measured on each block of the transmit audio source,
/// while receiving (the TX thread's idle branch) and transmitting.
///
/// Anti-VOX (REAL REQUEST, 2026-12-18), as Thetis's DEXP: while VOX isn't
/// keyed, the mic level has to reach the threshold after taking away the
/// PC speakers' level times the anti-VOX gain (linear amplitudes), so the
/// receiver's own sound reaching the mic doesn't key it. Once keyed, the
/// hang time runs on the mic level alone (the receiver is muted then).
///
/// Unkey guard (REAL BUG, ANAN-8000DLE, 2026-12-18, found with a VOX trace):
/// the radio's mic picked up its own T/R relay click when it went back
/// to receive, -27 to -34 dBFS arriving about 210 ms after the RF
/// stopped, with nothing playing to any speaker -- so anti-VOX couldn't
/// help, and VOX re-keyed itself after every over. For vox_guard_ms
/// after a transmission ends, the mic can't key VOX.
struct VoxDetector {
    last_above: Option<Instant>,
    /// Whether the last call was while transmitting, and when the
    /// latest transmission ended.
    transmitting: bool,
    rx_since: Option<Instant>,
    /// The PC speakers' peak, linear, falling at ANTIVOX_FALL_DB_PER_S.
    speaker_level: f32,
    speaker_last: Instant,
}

impl VoxDetector {
    fn new_idle() -> Self {
        VoxDetector {
            last_above: None,
            transmitting: false,
            rx_since: None,
            speaker_level: 0.0,
            speaker_last: Instant::now(),
        }
    }

    /// `db` is this block's peak after Mic Gain, dBFS; `speaker_peak`
    /// the PC speakers' peak since the last call (audio::take_speaker_peak),
    /// linear; `transmitting` whether the radio is keyed (MOX, its tail
    /// included). Returns whether VOX is keyed.
    fn update(&mut self, p: &TxParams, db: f32, speaker_peak: f32, transmitting: bool) -> bool {
        let now = Instant::now();
        if self.transmitting && !transmitting {
            self.rx_since = Some(now);
        }
        self.transmitting = transmitting;
        let fall_db = ANTIVOX_FALL_DB_PER_S * now.duration_since(self.speaker_last).as_secs_f32();
        self.speaker_last = now;
        self.speaker_level = speaker_peak.max(self.speaker_level * 10f32.powf(-fall_db / 20.0));
        if !p.vox_enabled {
            self.last_above = None;
            return false;
        }
        let hang = Duration::from_millis(p.vox_hang_ms as u64);
        let keyed = self.last_above.is_some_and(|t| t.elapsed() < hang);
        let mut above = db >= p.vox_threshold_db;
        if above && !keyed && p.antivox_enabled {
            let mic = 10f32.powf(db / 20.0);
            let gain = 10f32.powf(p.antivox_gain_db / 20.0);
            above = mic - gain * self.speaker_level >= 10f32.powf(p.vox_threshold_db / 20.0);
        }
        if above
            && !keyed
            && self.rx_since.is_some_and(|t| now.duration_since(t) < Duration::from_millis(p.vox_guard_ms as u64))
        {
            above = false;
        }
        if above {
            self.last_above = Some(now);
        }
        self.last_above.is_some_and(|t| t.elapsed() < hang)
    }
}

/// A block's peak after Mic Gain, dBFS (MIC_LEVEL_FLOOR_DB for silence).
fn peak_db(peak: f32, gain: f32) -> f32 {
    let v = peak * gain;
    if v > 0.0 { (20.0 * v.log10()).max(MIC_LEVEL_FLOOR_DB) } else { MIC_LEVEL_FLOOR_DB }
}

/// Drops all but the newest `keep` samples of `q`.
fn keep_newest<T>(q: &mut VecDeque<T>, keep: usize) {
    let excess = q.len().saturating_sub(keep);
    q.drain(..excess);
}

/// The Mic level meter's floor, dBFS.
pub const MIC_LEVEL_FLOOR_DB: f32 = -100.0;

/// How fast the Mic level meter's peak falls, dB a second: slow enough
/// to read speech peaks off it.
const MIC_LEVEL_FALL_DB_PER_S: f32 = 20.0;

/// TxDisplay::mic_level_db's peak: rises at once to a louder peak, falls
/// at MIC_LEVEL_FALL_DB_PER_S.
struct MicLevelMeter {
    db: f32,
    last: Instant,
}

impl MicLevelMeter {
    fn new() -> Self {
        MicLevelMeter { db: MIC_LEVEL_FLOOR_DB, last: Instant::now() }
    }

    /// `peak` is the largest sample magnitude since the last call, before
    /// Mic Gain; `gain` is Mic Gain, linear. Returns the level, dBFS.
    fn update(&mut self, peak: f32, gain: f32) -> f32 {
        let now = Instant::now();
        let fallen = self.db - MIC_LEVEL_FALL_DB_PER_S * now.duration_since(self.last).as_secs_f32();
        self.last = now;
        self.db = peak_db(peak, gain).max(fallen).max(MIC_LEVEL_FLOOR_DB);
        self.db
    }
}

/// The largest magnitude among `samples`.
fn peak_of<'a>(samples: impl IntoIterator<Item = &'a f32>) -> f32 {
    samples.into_iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// PureSignal calibration controls (Settings -> PureSignal), applied
/// live each chunk while transmitting -- see TxProcessor::apply_ps_params.
/// Distinct from TxHandle::puresignal_enabled (mirroring RadioSession::
/// puresignal_enabled -- both live now, see that field's doc comment):
/// this struct's own `enabled` is PureSignal's live on/off for the WDSP
/// engine itself, meaningful only while the session's feedback-receiver
/// wire plumbing is actually reserved -- which, since it's now reserved
/// unconditionally for the whole session on any board that supports it,
/// just means "this radio/board combination supports PureSignal at all",
/// not "PureSignal happened to be on when this session connected".
#[derive(Copy, Clone)]
pub struct PsParams {
    /// true = continuous auto-calibrate (`SetPSControl(ch,0,0,1,0)`,
    /// the normal running state during TX, confirmed against Thetis/
    /// piHPSDR); false = reset/off (`SetPSControl(ch,1,0,0,0)`).
    pub enabled: bool,
    /// Incremented by the Calibrate button each click; tx.rs issues a
    /// single-shot manual calibration (`SetPSControl(ch,1,1,0,0)`)
    /// whenever it sees this change, matching Thetis/piHPSDR's own
    /// "Single Calibrate" action -- separate from the continuous
    /// auto-calibrate `enabled` above runs the rest of the time.
    pub calibrate_request: u32,
    /// `SetPSHWPeak` -- per-hardware-model calibration constant (0.0-1.0
    /// normalized ADC feedback level at full-scale RF), confirmed
    /// Thetis defaults: P1/USB 0.4072, P2 0.2899, Saturn 0.6121. Set
    /// once per radio model and left alone; not auto-detected.
    pub hw_peak: f64,
    /// `SetPSMoxDelay` (seconds) -- settling time between MOX assertion
    /// and feedback collection. Confirmed reference default: 0.2s.
    pub mox_delay: f64,
    /// `SetPSLoopDelay` (seconds) -- time between correction
    /// recalculations. Confirmed reference default: 0.0s (fastest).
    pub loop_delay: f64,
    /// `SetPSTXDelay` (nanoseconds) -- PA chain group delay
    /// compensation. Confirmed reference default: 150ns (Apache Labs
    /// hardware).
    pub tx_delay_ns: f64,
    /// Incremented to trigger an async save of the current correction
    /// table (`PSSaveCorr`) to the fixed per-radio path `TxProcessor`
    /// was opened with -- see `TxHandle::save_ps_corr`'s doc comment
    /// for when this actually gets called (auto, on a `Correcting`
    /// false->true edge). Same monotonic-counter-not-a-bool shape as
    /// `calibrate_request`, for the same reason: never miss/coalesce a
    /// request within one chunk.
    pub save_corr_request: u32,
    /// Incremented to trigger an async load+apply of a previously-saved
    /// correction table (`PSRestoreCorr`) from that same path -- see
    /// `TxHandle::restore_ps_corr`'s doc comment. `PSRestoreCorr` sets
    /// WDSP's internal `turnon` flag, which clears `automode` once
    /// applied (a one-shot "use this table" mode, not continuous
    /// recalibration) -- so continuous auto-calibrate (`enabled` above)
    /// needs re-asserting afterward if that's wanted, same as
    /// piHPSDR/Thetis's own restore-then-resume-automode pattern.
    pub restore_corr_request: u32,
    /// piHPSDR's "OneShot" -- when true, the `enabled` edge (and every
    /// resend of it -- see `TxProcessor::ps_resend_enabled_countdown`)
    /// issues a single manual calibration (`SetPSControl(ch,0,1,0,0)`,
    /// mancal=1/automode=0) instead of continuous auto-calibrate
    /// (`SetPSControl(ch,0,0,1,0)`). Confirmed against piHPSDR's
    /// tx_ps_resume: `if (tx->ps_oneshot) SetPSControl(id,0,1,0,0);
    /// else SetPSControl(id,0,0,1,0);`. Needed for constant-envelope
    /// digital modes (FT8/FT4 etc.): their TX envelope never sweeps
    /// through the full amplitude range a correction table needs to
    /// fill all its bins, so continuous auto-calibrate against that
    /// audio can never complete a cycle and eventually forces a full
    /// reset via calcc.c's own watchdogs, dropping predistortion
    /// entirely (confirmed via real-hardware report: PS worked
    /// correctly with Two Tone -- envelope-rich -- but showed no
    /// correction/feedback at all transmitting FT8 via WSJT-X/rigctl).
    /// The intended workflow (same as piHPSDR): calibrate with Two Tone
    /// in continuous mode first, then enable OneShot before running
    /// digital traffic so the already-good table just gets applied.
    pub oneshot: bool,
}

impl Default for PsParams {
    fn default() -> Self {
        Self {
            enabled: true,
            calibrate_request: 0,
            hw_peak: 0.2899, // P2 default -- see field doc comment
            mox_delay: 0.2,
            loop_delay: 0.0,
            tx_delay_ns: 150.0,
            save_corr_request: 0,
            restore_corr_request: 0,
            oneshot: false, // matches piHPSDR's own default (unchecked)
        }
    }
}

/// Live PureSignal status, read back from WDSP each chunk while
/// transmitting -- see TxProcessor::ps_status.
#[derive(Copy, Clone, Default)]
pub struct PsStatus {
    /// GetPSInfo's info[4] -- feedback signal level, confirmed ranges
    /// (Thetis/piHPSDR): <90 too weak, 128-181 ideal, >256 dangerously
    /// strong.
    pub feedback_level: i32,
    /// GetPSInfo's info[14] -- corrections currently being applied.
    pub correcting: bool,
    /// GetPSMaxTX -- measured peak TX amplitude (0.0-1.0 normalized),
    /// polled live so the user can compare against hw_peak.
    pub max_tx: f64,
    /// GetPSInfo's info[6] & 2 -- WDSP Guide Rev 2.1.0's documented
    /// over-drive indicator ("info[6] value of '2' indicates the
    /// operator is likely severely over-driving the amplifier...
    /// PureSignal will refuse to calibrate (or remain in calibration)
    /// under these conditions"). Added specifically to diagnose
    /// "Correcting never turns on" reports -- WDSP 2.10's calcc.c sets
    /// this and resets to LRESET (wiping the correction table, peak
    /// display drops back to 0) whenever too little of the collected
    /// feedback data at the top amplitude bucket is usable, which is
    /// exactly what an over-driven or borderline feedback signal looks
    /// like from the state machine's point of view.
    pub over_drive: bool,
    /// GetPSInfo's info[0..3] -- per-curve-builder status codes,
    /// undocumented at the bit level by the WDSP Guide (which only
    /// names what each *index* means -- "status of correction curve
    /// builder for rx_scale/magnitude/cos(phase)/sin(phase)") but
    /// confirmed bit-by-bit by reading calcc.c's `calc()` directly,
    /// since a real report of "Correcting never turns on" with
    /// `over_drive` NOT set needed a finer-grained answer than that one
    /// flag gives. [0]=rx_scale (bit0: LOWESS extrapolation to
    /// full-scale reported low confidence -- likely not enough
    /// drive-level variation in the collected data), [1]=magnitude
    /// curve (bit0: NURBS fit failed, bit1: fit quality flagged bad,
    /// bit2: spline build failed, bit3: spline accuracy check failed,
    /// bit4: too many extrema in the fitted curve, bit5: implausible
    /// near-zero-input value on a fresh/cold-start fit), [2]=
    /// phase-cosine curve (same bit layout as [1], plus bit4 reused for
    /// a sin/cos identity check failure), [3]=phase-sine curve (bits
    /// 2/3/4 only: spline build/accuracy/identity-check).
    pub curve_status: [i32; 4],
    /// GetPSInfo's info[6] -- the raw solution-check/over-drive value
    /// `over_drive` above is derived from (bit0: scheck() says the new
    /// solution differs too much from the previous one -- SCHECK_TOL=
    /// 10%; bit1: over-drive, same as `over_drive`). Kept as the raw
    /// value alongside `over_drive` so a scheck-only failure (bit0, no
    /// over-drive) is distinguishable in diagnostics.
    pub solution_check: i32,
    /// GetPSInfo's info[15] -- calcc.c's own `ctrl.state` enum value
    /// (`_calcc_state`: 0=LRESET, 1=LWAIT, 2=LMOXDELAY, 3=LSETUP,
    /// 4=LCOLLECT, 5=MOXCHECK, 6=LCALC, 7=LDELAY, 8=LSTAYON, 9=LTURNON),
    /// as of the start of the most recent `pscc()` tick. Added alongside
    /// the 2026-09-08 `apply_ps_params` calibrate_request fix (see
    /// memory/wdsp_210_port.md) at the user's request, matching
    /// deskHPSDR's own PureSignal dialog (`ps_menu.c`'s `info[15]` text
    /// translation) which shows this as a live-updating human-readable
    /// state name (RESET/WAIT/MOXDELAY/.../TURNON) rather than a bare
    /// number -- see `ps_state_name` below for the exact text this maps
    /// to.
    pub state: i32,
}

/// Human-readable name for `PsStatus::state`, matching deskHPSDR's own
/// `ps_menu.c` text exactly (case 0..9 -> "RESET".."TURNON") so a user
/// already familiar with piHPSDR/deskHPSDR's PureSignal dialog sees the
/// same vocabulary here. Falls back to the raw number for any value
/// outside calcc.c's own `_calcc_state` enum (shouldn't happen in
/// practice -- info[15] is written directly from that enum -- but avoids
/// a silent blank/wrong label if a future WDSP revision adds states).
pub fn ps_state_name(state: i32) -> String {
    match state {
        0 => "RESET".to_string(),
        1 => "WAIT".to_string(),
        2 => "MOXDELAY".to_string(),
        3 => "SETUP".to_string(),
        4 => "COLLECT".to_string(),
        5 => "MOXCHECK".to_string(),
        6 => "CALC".to_string(),
        7 => "DELAY".to_string(),
        8 => "STAYON".to_string(),
        9 => "TURNON".to_string(),
        other => other.to_string(),
    }
}

#[derive(Copy, Clone)]
pub struct TxParams {
    /// VOX (Settings -> TX, the main window's VOX button): see VoxDetector.
    pub vox_enabled: bool,
    /// VOX threshold, dBFS, on the Mic level meter's scale (after Mic
    /// Gain), so it can be drawn on that meter.
    pub vox_threshold_db: f32,
    /// How long VOX stays keyed after the level last reached the
    /// threshold, ms.
    pub vox_hang_ms: u32,
    /// Anti-VOX on, and its gain, dB -- see VoxDetector.
    pub antivox_enabled: bool,
    pub antivox_gain_db: f32,
    /// VOX's unkey guard, ms -- see VoxDetector.
    pub vox_guard_ms: u32,
    pub mode: Mode,
    /// The RX filter's low cut (DemodParams::low_cut_hz), for TX Filter's
    /// "Use RX filter".
    pub low_cut_hz: Option<f64>,
    pub mic_gain: f32,
    /// Settings -> TX -> TX Filter's own edges, `(low, high)` Hz, or None
    /// to follow the RX filter (width_hz) -- see
    /// spectrum::tx_passband_for.
    pub filter: Option<(f64, f64)>,
    /// Monitor TX Audio's level (Settings -> TX), linear, 0.0-1.0 --
    /// applied to tx_audio_monitor only, not to what's transmitted.
    pub monitor_volume: f32,
    /// Filter width (Hz), same UI control/meaning as RX's per-mode
    /// width slider (spectrum::width_for_mode) -- ROOT CAUSE FIX, see
    /// TxProcessor's bandpass-freqs update in process() for the full
    /// story: this was previously not threaded through to TX at all,
    /// and the TX bandpass filter was hardcoded to a fixed 300-2700Hz
    /// regardless of mode or this setting.
    pub width_hz: f64,
    /// When true, WDSP's PostGen tone generator replaces mic audio
    /// with a steady single tone centered in the current passband --
    /// see TxProcessor::process()'s PostGen update for the mechanism
    /// (confirmed against rustyHPSDR's own Tune implementation).
    pub tune: bool,
    /// When true, WDSP's PostGen replaces mic audio with a two-tone
    /// test signal instead of Tune's steady single tone. NOT just a
    /// cosmetic alternative to Tune -- PureSignal calibration actually
    /// REQUIRES this: confirmed by reading WDSP's calcc.c LCOLLECT
    /// state directly, PS bins TX envelope samples into 16 amplitude
    /// buckets spanning 0..HW Peak and only progresses once every
    /// bucket has collected enough samples. A steady tone has a
    /// CONSTANT envelope, so it only ever fills one bucket -- collect
    /// can never complete, regardless of drive level, HW Peak, or
    /// feedback attenuation (confirmed via real hardware testing: PS
    /// stuck in the COLLECT state indefinitely, on both P1 and P2,
    /// while testing with Tune). A two-tone signal's envelope beats
    /// between the two tones' magnitudes, continuously sweeping the
    /// full amplitude range -- exactly what calibration needs, and
    /// exactly why every reference PS implementation calibrates with a
    /// two-tone generator, never a steady carrier.
    pub two_tone: bool,
    /// Tune on the TX dial frequency (a 0 Hz tone, the carrier itself)
    /// instead of the middle of the TX filter -- Settings -> TX, "Tune on
    /// dial frequency". See TxProcessor::process()'s tune_hz.
    pub tune_on_dial: bool,
    /// CTCSS tone added in FM, Hz; 0 = none (main.rs sends 0 outside FM).
    pub ctcss_hz: f32,
    /// FM peak deviation, Hz (Settings -> TX): 5000 wide, 2500 narrow.
    pub fm_deviation_hz: f64,
    /// See spectrum::EqualizerParams's doc comment -- same type, TXA side.
    pub eq: EqualizerParams,
    /// WDSP's Speech Processor (a baseband RF-clipper equivalent --
    /// see TxProcessor's own compressor/CESSB update in process() for
    /// the full story, including why `cessb_enabled` alone isn't
    /// enough to actually engage CESSB).
    pub compressor_enabled: bool,
    /// Compression level in dB, fed straight to WDSP's
    /// SetTXACompressorGain (which takes dB directly, unlike mic_gain's
    /// linear convention above) -- [default = 3.0 dB] per the WDSP
    /// Guide, kept as this project's own default too.
    pub compressor_gain_db: f32,
    /// CESSB (Controlled Envelope SSB) Overshoot Control -- see
    /// process()'s update for why this only actually runs in WDSP
    /// while compressor_enabled is also true.
    pub cessb_enabled: bool,
}

impl Default for TxParams {
    fn default() -> Self {
        Self {
            vox_enabled: false,
            vox_threshold_db: VOX_THRESHOLD_DEFAULT_DB,
            vox_hang_ms: VOX_HANG_DEFAULT_MS,
            antivox_enabled: false,
            antivox_gain_db: ANTIVOX_GAIN_DEFAULT_DB,
            vox_guard_ms: VOX_GUARD_DEFAULT_MS,
            mode: Mode::Usb,
            low_cut_hz: None,
            // CHANGED (2026-09-08): was 0.5 (-6dB), a deliberately
            // conservative starting point -- real-hardware testing found
            // that too quiet in practice (both a local pipewire mic and
            // TCI-sourced audio produced ~0W output at the default) with
            // WDSP's ALC configured for no boost headroom of its own
            // (SetTXAALCMaxGain(0.0), see this file's `open()` for why
            // that's deliberate). 1.0 (0dB, unity) confirmed working for
            // both audio sources on real hardware. Fed directly to
            // WDSP's Panel gain stage (SetTXAPanelGain1) as a linear
            // multiplier -- this project's UI slider displays/edits this
            // in dB (see main.rs's scroll_slider_f32_db) but the stored
            // value/wire format stays linear, kept as-is rather than
            // switching to the reference's own dB convention to avoid a
            // breaking change to already-saved config values.
            mic_gain: 1.0,
            monitor_volume: 1.0,
            filter: None,
            width_hz: crate::spectrum::default_width_hz(Mode::Usb),
            tune: false,
            two_tone: false,
            tune_on_dial: false,
            eq: EqualizerParams::default(),
            compressor_enabled: false,
            compressor_gain_db: 3.0,
            cessb_enabled: false,
            ctcss_hz: 0.0,
            fm_deviation_hz: FM_DEVIATION_WIDE_HZ,
        }
    }
}

/// FM peak deviation for 25 kHz channels (Thetis's default, and US 2 m
/// repeaters).
pub const FM_DEVIATION_WIDE_HZ: f64 = 5000.0;
/// FM peak deviation for 12.5 kHz channels.
pub const FM_DEVIATION_NARROW_HZ: f64 = 2500.0;

/// Shared signature of PSSaveCorr/PSRestoreCorr -- see
/// TxProcessor::ps_corr_action.
type PsCorrFn = unsafe extern "C" fn(c_int, *mut std::os::raw::c_char);

struct TxProcessor {
    channel: i32,
    mic_scratch: Vec<f64>,
    iq_scratch: Vec<f64>,
    last_mode: Option<Mode>,
    last_gain: Option<f32>,
    /// The CTCSS tone as last set (0 = off) -- see set_ctcss.
    last_ctcss_hz: Option<f32>,
    /// See set_fm_deviation.
    last_fm_deviation_hz: Option<f64>,
    last_passband: Option<(f64, f64)>,
    /// The Tune tone's frequency as last set -- see process().
    last_tune_hz: Option<f64>,
    /// See TxParams::tune_on_dial.
    tune_on_dial: bool,
    last_eq: Option<EqualizerParams>,
    /// (compressor_enabled, compressor_gain_db, cessb_enabled) as last
    /// applied -- bundled as one tuple (not three separate last_*
    /// fields) because the actually-applied osctrl Run state depends on
    /// BOTH compressor_enabled and cessb_enabled together (see
    /// process()'s update for why), so a compressor_enabled-only change
    /// still has to re-evaluate/re-send osctrl even though cessb_enabled
    /// itself didn't change -- same reasoning as last_post_gen below.
    last_compressor: Option<(bool, f32, bool)>,
    /// (tune, two_tone) as last applied to WDSP's PostGen -- see
    /// process()'s PostGen update for why these are tracked together.
    last_post_gen: Option<(bool, bool)>,
    /// See set_ps_mox's doc comment.
    last_ps_mox: Option<bool>,
    /// Slow EMA of feed_ps's per-chunk median TX/RX envelope ratio --
    /// see feed_ps's doc comment for why this has to be a long-run
    /// baseline (persists across the whole TX channel's lifetime, not
    /// reset per calibration attempt) rather than each chunk filtering
    /// itself against its own (possibly outlier-heavy) median.
    ps_ratio_baseline: Option<f32>,
    /// See apply_ps_params's doc comment.
    last_ps_enabled: Option<bool>,
    /// See apply_ps_params's doc comment -- PsParams::oneshot's edge
    /// (while already enabled) triggers a reset-then-resume cycle the
    /// same way piHPSDR's ps_off_on does.
    last_ps_oneshot: Option<bool>,
    last_ps_calibrate_request: Option<u32>,
    last_ps_hw_peak: Option<f64>,
    last_ps_mox_delay: Option<f64>,
    last_ps_loop_delay: Option<f64>,
    last_ps_tx_delay_ns: Option<f64>,
    last_ps_save_corr_request: Option<u32>,
    last_ps_restore_corr_request: Option<u32>,
    /// BUG FIX: `PSRestoreCorr` sets WDSP's internal `turnon` flag as a
    /// side effect (confirmed by reading calcc.c directly), which the
    /// state machine processes by forcing `automode` back to 0 (case
    /// LTURNON: `a->ctrl.automode = 0;`) regardless of what this
    /// project's own `ps.enabled` ("Running (continuous auto-
    /// calibrate)") is set to -- so restoring a saved correction table
    /// (done automatically on connect whenever one exists, see
    /// connect_to_device's doc comment) silently turns continuous
    /// auto-calibrate off in WDSP while the checkbox keeps showing it as
    /// checked. Confirmed via real hardware: `Correcting` stays on
    /// (using the restored table, as intended -- see
    /// TxHandle::restore_ps_corr's doc comment) but Measured Peak TX/
    /// Feedback Level never update again, since the state machine is
    /// stuck in LSTAYON. Since `ps.enabled`'s value never actually
    /// changes across a restore (it was already true, WDSP just silently
    /// stopped honoring it), apply_ps_params's normal `last_ps_enabled
    /// != Some(ps.enabled)` edge-detection can never notice or recover
    /// on its own.
    ///
    /// Fixed by re-sending the ON-path SetPSControl (reset=0,
    /// automode=1 -- NOT the OFF-path, which sends reset=1 and would
    /// immediately clear the just-restored correction's `Correcting`
    /// state, undoing the whole point of auto-restoring) for a short
    /// window after every restore, rather than a single attempt --
    /// `PSRestoreCorr`'s turnon=1 is set synchronously, but the actual
    /// state-machine tick that processes it (and clears automode) runs
    /// on WDSP's own audio-chunk cadence, so a single immediate resend
    /// could race it and lose. Counted in audio chunks, not wall time,
    /// since apply_ps_params is called once per chunk -- ~500ms at
    /// TX_BUFFER_SIZE/48kHz is comfortably longer than that race window.
    ps_resend_enabled_countdown: u32,
    /// Fixed for the whole session (set once at open(), from the same
    /// per-radio path save_ps_corr/restore_ps_corr trigger against) --
    /// None if unavailable (e.g. $HOME unset), in which case save/
    /// restore requests are silently skipped rather than attempted
    /// against a made-up path.
    ps_corr_path: Option<PathBuf>,
}

impl TxProcessor {
    fn open(channel: i32, protocol: u8, mic_rate: i32, duc_rate: i32, ps_corr_path: Option<PathBuf>) -> Self {
        // Confirmed against the reference: internal TXA processing rate
        // is protocol-dependent -- 96000 for Protocol 2, 48000 for
        // Protocol 1. An earlier version of this file fixed this at
        // 48000 always, which was wrong for P2.
        let dsp_rate = if protocol == 2 { 96_000 } else { 48_000 };
        let default_passband =
            crate::spectrum::passband_for(Mode::Usb, crate::spectrum::default_width_hz(Mode::Usb));

        // Serializes this one-time TXA setup sequence against every RXA
        // channel's own setup (spectrum.rs's SpectrumAnalyzer::open) --
        // see wdsp_sys::SETUP_LOCK's doc comment. Without this, TX
        // setup (started unconditionally alongside RX at initial
        // connect -- see main.rs's MicInput::start/TxHandle::start call
        // site) could run its own OpenChannel/FFTW calls concurrently
        // with an in-progress RXA setup, most dangerously the FFTW
        // wisdom-generation pass on a fresh machine/config, corrupting
        // FFTW's shared planner state (glibc's "double free or
        // corruption (!prev)" crash on startup was the confirmed
        // real-world symptom this fixed).
        let _setup_guard = wdsp::SETUP_LOCK.lock().unwrap();

        unsafe {
            // type_=1: TXA. Delay/slew params (tdelayup/tslewup/
            // tdelaydown/tslewdown) and dsp_size now match the
            // reference exactly rather than being guessed at 0.0 /
            // equal-to-in_size.
            wdsp::OpenChannel(
                channel,
                TX_BUFFER_SIZE as i32,
                TX_FFT_SIZE,
                mic_rate,
                dsp_rate,
                duc_rate,
                1, // type: TXA
                1, // state: running
                0.010,
                0.025,
                0.0,
                0.010,
                // bfo: fexchange0 waits for WDSP's worker thread, as
                // Thetis and piHPSDR do. With 0 a late worker meant a
                // block of zeros in the TX IQ and the real block lost.
                1,
            );

            // Every call below this point was entirely missing before
            // this fix -- confirmed against the reference, not
            // previously guessed at all. Most consequential: the TX
            // bandpass filter was never enabled, meaning transmitted
            // audio bandwidth was effectively unbounded/unfiltered
            // rather than limited to a sensible SSB voice passband --
            // a real spectral-cleanliness issue, not just a missing
            // nicety. The CFIR compensation filter (protocol 2 only)
            // is what the official protocol spec itself calls out as
            // needed to correct CIC droop at the edges of the transmit
            // passband.
            wdsp::TXASetNC(channel, TX_FFT_SIZE);
            // TESTED AND RULED OUT: tried mp=1 (minimum phase,
            // matching Thetis's actual default -- rustyHPSDR and
            // piHPSDR both effectively use mp=0/linear-phase) on the
            // theory that a shorter effective filter settling time
            // would shrink the transient a meter trace had localized
            // to this filter stage. A real-hardware trace compared
            // point-by-point against the mp=0 baseline (same offsets
            // since PTT) showed near-identical alc_av/out_av numbers
            // (e.g. -10.4dB vs -10.6dB, -6.7dB vs -6.8dB) -- no
            // measurable difference, so filter phase type isn't it
            // either. Reverted to 0, matching 2 of 3 references again.
            wdsp::TXASetMP(channel, 0);
            wdsp::SetTXABandpassWindow(channel, 1);
            // CONFIRMED via the diagnostic test this replaced: with
            // the bandpass filter (bp0) off, alc_pk/alc_av went
            // through one settling transient and then locked
            // completely flat (zero movement) for the rest of a
            // ~2-second trace -- with it on, they cycle continuously
            // for the whole transmission and never settle. That rules
            // out a transient/settling-time mechanism (also consistent
            // with attack-time and min-phase both measuring zero
            // effect earlier) and points at the filter's STEADY-STATE
            // passband not being flat across the narrow ~50Hz range
            // WSJT-X's FT8 hops its 8 tones within: each tone gets a
            // measurably different filter gain, and since WSJT-X
            // cycles through that same tone set repeatedly for the
            // whole transmission, output visibly bounces among those
            // same few levels on repeat -- explaining the continuous,
            // repeating "fast flutter" reported, why Tune (one fixed
            // frequency, always the same gain) never shows it, and why
            // neither attack time nor filter phase changed anything.
            // Filter back on -- it must stay on for real operation.
            wdsp::SetTXABandpassRun(channel, 1);
            wdsp::SetTXAFMEmphPosition(channel, 0);
            if protocol == 1 {
                wdsp::SetTXACFIRRun(channel, 0); // not needed for P1 -- done in FPGA instead
            } else {
                wdsp::SetTXACFIRRun(channel, 1);
            }
            wdsp::SetTXAEQRun(channel, 0);
            wdsp::SetTXAAMSQRun(channel, 0);
            wdsp::SetTXAosctrlRun(channel, 0);

            // Attack/decay: back to piHPSDR's confirmed 1ms/10ms.
            // TESTED AND RULED OUT: raised attack to 25ms on the
            // theory that the ALC (which WDSP's xtxa() runs AFTER the
            // 2048-tap/~21ms-group-delay TX bandpass filter) was
            // reacting to filter-settling transients on each FT8 tone
            // change (~6/sec, matching the reported "fast regular
            // flutter") -- real hardware test showed the bouncing
            // persisted unchanged at 25ms, so the ALC's own attack
            // speed is not the (or not the only) mechanism. Reverted
            // rather than leave an unjustified reference deviation in
            // place. See the meter-trace diagnostic below this
            // function -- added instead of guessing a fourth ALC
            // constant -- for actually observing what's happening
            // through the chain during a bouncing transmission.
            wdsp::SetTXAALCAttack(channel, 1);
            wdsp::SetTXAALCDecay(channel, ALC_DECAY_DEFAULT_MS);
            // MaxGain: this is the actual root cause of the
            // pumping/power-bouncing-on-real-speech bug (steady on
            // Tune's continuous tone, bouncing on WSJT-X CQ/voice).
            // The parameter is in dB (WDSP: max_gain =
            // pow(10, maxgain/20) -- see wcpAGC.c SetTXAALCMaxGain),
            // and it sets how far the ALC's gain floor is allowed to
            // rise during quiet gaps (wcpAGC.c: min_volts =
            // out_target/(var_gain*max_gain)), which then gets
            // slammed back down by the 1ms attack on the next loud
            // syllable/tone. Real speech has gaps for that gain to
            // ride up into every cycle -- Tune's unbroken tone
            // doesn't, so it settles and stays steady. WDSP's own
            // create_wcpagc default (TXA.c) is max_gain=1.0 (0dB,
			// no boost allowed at all), and piHPSDR never calls this
            // setter, so it runs at that same no-boost default --
            // confirmed by checking WDSP's C source directly, not
            // just piHPSDR's call list. 5.0 (dB, not linear -- a
            // unit mixup with TXALevelerTop below, which is also dB)
            // was giving ~1.8x of boost headroom, enough to
            // reproduce the exact symptom reported. Reverted to 0.0
            // dB (i.e. no boost) to match the confirmed-working
            // reference exactly; use the existing Mic Gain slider
            // for headroom instead, which is what piHPSDR relies on
            // for the same purpose.
            wdsp::SetTXAALCMaxGain(channel, 0.0);
            // RULED OUT: ALC gain-pumping as the cause of a persistent
            // wide spectral "skirt" seen on ANY mic-chain audio (TCI,
            // local USB mic via pipewire -- confirmed NOT WSJT-X/TCI-
            // specific) but never on Tune (PostGen bypasses the whole
            // mic-chain path, including ALC, entirely -- see xtxa()'s
            // processing order in WDSP's TXA.c). A direct test with ALC
            // fully disabled (SetTXAALCSt 0) showed the identical skirt,
            // ruling this stage out; back to its normal enabled state.
            wdsp::SetTXAALCSt(channel, 1);

            // Leveler: a separate, slower average-level-normalizing
            // stage from ALC's fast peak limiting. Previously not
            // touched at all; matches the reference's own defaults,
            // including leaving it OFF (SetTXALevelerSt 0) -- present
            // and correctly configured in case it's turned on later,
            // not silently absent.
            wdsp::SetTXALevelerAttack(channel, 1);
            wdsp::SetTXALevelerDecay(channel, 500);
            wdsp::SetTXALevelerTop(channel, 5.0);
            wdsp::SetTXALevelerSt(channel, 0);

            // Pre/PostGen (internal WDSP test-tone injection, used for
            // e.g. a "Tune" feature this project doesn't expose yet):
            // explicitly configured inert/off, matching the reference,
            // rather than left at whatever WDSP's own uninitialized
            // default happens to be.
            wdsp::SetTXAPreGenMode(channel, 0);
            wdsp::SetTXAPreGenToneMag(channel, 0.0);
            wdsp::SetTXAPreGenToneFreq(channel, 0.0);
            wdsp::SetTXAPreGenRun(channel, 0);
            wdsp::SetTXAPostGenMode(channel, 0);
            wdsp::SetTXAPostGenToneMag(channel, 0.2);
            wdsp::SetTXAPostGenTTMag(channel, 0.2, 0.2);
            wdsp::SetTXAPostGenToneFreq(channel, 0.0);
            wdsp::SetTXAPostGenRun(channel, 0);

            // PureSignal: BUG FIX -- this was never called at all.
            // Confirmed against Thetis's cmaster.cs (SetPSFeedbackRate
            // (txch, ps_rate) with a dedicated ps_rate = 192000,
            // completely separate from TXA's own internal DSP rate).
            // Without it, WDSP's calcc engine keeps using create_calcc's
            // initial "rate" parameter (TXA's own dsp_rate above -- 96000
            // for P2, HALF the real feedback rate) for every internal
            // seconds-to-samples conversion (SetPSMoxDelay/SetPSLoopDelay
            // -> a->ctrl.moxsamps/waitsamps = rate*delay), making those
            // timing windows silently half as long as configured. That's
            // a real, plausible source of "calibration keeps calling
            // itself unstable between attempts" (WDSP's own scheck()
            // rejects a correction table that changed too much from the
            // previous one) -- rushed collection/settling windows would
            // produce noisier, less consistent measurements each cycle.
            // `duc_rate` is exactly right here: it's the same rate
            // psccF's feedback buffers are actually paired/fed at.
            wdsp::SetPSFeedbackRate(channel, duc_rate);

            // PureSignal: relax the deadlock/over-drive check's minimum
            // useful-sample fraction from WDSP's own compiled-in 0.06
            // ("Strict") default to 0.02 ("Relaxed") -- matches
            // deskHPSDR's own app-level default exactly (confirmed via
            // its transmitter.c/ps_menu.c source directly), chosen
            // after a real-hardware investigation traced persistent
            // magnitude-curve-fit failures (NF_FIT_BAD_CONDNUM) on this
            // project's own port to a WDSP source snapshot that was
            // missing this control entirely -- see
            // memory/wdsp_210_port.md for the full history. Set once at
            // channel creation (not exposed as a live UI control yet,
            // unlike deskHPSDR's 3-way Strict/Medium/Relaxed dropdown)
            // since this is a first real-hardware test of whether it's
            // actually the fix, not a finished feature.
            wdsp::SetPSDeadlockMinFrac(channel, 0.02);

            // PureSignal: table-stabilization -- historical note. Prior
            // to the WDSP 2.10 port (2026-09-07), this called
            // `SetPSStabilize(channel, 1)` to enable WDSP's IIR-blend-
            // toward-the-previous-table damping (confirmed via real-
            // hardware log analysis to fix a real "spectrum flickering
            // between corrected/uncorrected ~once/second" bug: calcc.c's
            // scheck() rejects a newly-computed correction table that
            // differs from the previous cycle's by more than a
            // tolerance, and ordinary cycle-to-cycle measurement noise
            // on real two-tone RF tripped that on ~73% of attempts
            // without damping).
            //
            // WDSP 2.10 rewrote the whole correction-fitting engine
            // (bucketed histogram -> NURBS spline fit, see calcc.c) and
            // dropped SetPSStabilize/the opt-in "Stbl" concept entirely
            // -- confirmed by reading the new calcc.c directly: the new
            // fit unconditionally EMA-averages each curve
            // (`curve_ema_init2(..., PS_NS_EMA_ALPHA, ...)`) before
            // scheck() ever compares it, i.e. the same damping this
            // project used to opt into is now baked into WDSP's default
            // behavior with no toggle left to call.

            // Panel gain: WDSP's own dedicated mic gain stage. This
            // project previously applied mic_gain by scaling raw
            // sample values itself before ever handing them to WDSP,
            // with this stage never turned on at all -- now uses the
            // stage WDSP actually provides for this, matching the
            // reference's architecture (unit convention kept linear,
            // not dB -- see TxParams::default's note). Started at the
            // TxParams default; process() updates this live on change.
            wdsp::SetTXAPanelGain1(channel, 0.5);
            wdsp::SetTXAPanelRun(channel, 1);

            // FM/AM-specific settings: not exercised by SSB/digital
            // modes, included for completeness/parity with the
            // reference rather than because this project currently
            // supports those modes.
            // FM deviation: set by process()'s caller from TxParams
            // (set_fm_deviation), not here.
            wdsp::SetTXAAMCarrierLevel(channel, 0.5);

            // Inert startup state, matching every other TXA stage's
            // pattern in this function -- process()'s compressor/CESSB
            // update (see last_compressor's own doc comment) takes over
            // and applies the real TxParams-driven values from the
            // first chunk onward.
            wdsp::SetTXACompressorGain(channel, 0.0);
            wdsp::SetTXACompressorRun(channel, 0);

            // TX bandpass passband -- ROOT CAUSE FIX: this was
            // hardcoded to 300-2700Hz regardless of mode/width, which
            // is what actually caused a reported TX power/ALC
            // "bouncing" bug during real WSJT-X FT8 traffic (steady on
            // WSJT-X's own Tune, bouncing on a real CQ). Root-caused
            // via a real hardware meter trace to the bandpass filter's
            // STEADY-STATE (not transient) response -- confirmed by
            // testing attack time and filter phase, neither of which
            // (both transient-related) changed anything, while
            // disabling the filter entirely turned the continuous
            // bounce into a single settling blip. The user's actual
            // setup: DIGU mode, 4000Hz filter width, WSJT-X TX audio
            // frequency 2700Hz -- exactly on this hardcoded filter's
            // upper edge, so FT8's ~50Hz-wide set of 8 tones straddled
            // the edge, each getting a different real gain from the
            // filter's transition band, and WSJT-X cycling through
            // that tone set for the whole transmission produced a
            // continuous, repeating power swing. Now computed with the
            // SAME passband_for(mode, width_hz) RX already uses for
            // RXASetPassband, so TX tracks the user's actual mode/
            // width instead of a fixed guess. Initial value here
            // matches TxParams::default(); process() updates it live
            // on mode/width change, same pattern as mic_gain/mode.
            wdsp::SetTXABandpassFreqs(channel, default_passband.0, default_passband.1);
        }

        // PureSignal: no separate OpenChannel/channel-id needed -- the
        // PS engine (WDSP's calcc) lives inside this SAME TXA channel,
        // auto-created by the OpenChannel call above (confirmed via
        // wdsp/TXA.c: `txa[channel].calcc.p = create_calcc(...)` runs
        // unconditionally as part of TXA setup). Live control (enable/
        // calibrate/HWPeak/delays) is applied per-chunk from
        // apply_ps_params instead of a fixed call here -- see that
        // method's doc comment and Settings -> PureSignal's UI.

        // BUG FIX, confirmed against the reference (rustyHPSDR's
        // Transmitter::new: `output_samples = microphone_buffer_size *
        // (output_rate/sample_rate)`, where sample_rate is always the
        // MIC INPUT rate, never the internal dsp_rate): this buffer's
        // size must scale with duc_rate/mic_rate, not duc_rate/dsp_rate.
        // For Protocol 2 those give different answers (192000/96000=2
        // vs. the correct 192000/48000=4) -- an earlier version of this
        // file used dsp_rate here, sizing iq_scratch at HALF the pairs
        // WDSP's fexchange0 actually writes for this channel's real
        // configured rates (OpenChannel above already passes the true
        // mic_rate/dsp_rate/duc_rate triple, matching the reference
        // exactly -- only this buffer's OWN size calculation, done
        // independently on this side, had the wrong ratio). fexchange0
        // trusts the caller to size its output buffer correctly and
        // does no bounds checking of its own, so this was an actual
        // out-of-bounds write into memory past this Vec's allocation on
        // every single TX audio chunk while transmitting on Protocol 2
        // -- undefined behavior, and a very plausible explanation for a
        // reported wideband/dirty TX signal (a real screenshot
        // comparison against rustyHPSDR's clean single-tone spike on
        // the same Tune test first surfaced this).
        let duc_ratio = ((duc_rate / mic_rate).max(1)) as usize;
        let out_iq_pairs = TX_BUFFER_SIZE * duc_ratio;

        TxProcessor {
            channel,
            mic_scratch: vec![0.0; TX_BUFFER_SIZE * 2],
            iq_scratch: vec![0.0; out_iq_pairs * 2],
            last_mode: None,
            last_gain: None,
            last_ctcss_hz: None,
            last_fm_deviation_hz: None,
            // None, not Some(default_passband): process() also sets the
            // Tune tone (PostGen) frequency on a passband change, and
            // open() leaves it at 0 Hz -- so with the mode/width at the
            // default (USB 2700 Hz) it was never set, and Tune sent a
            // carrier on the TX frequency itself, outside the filter.
            // REAL REPORT (2026-10-20, ANAN-8000DLE, seen on Duplex's TX
            // inset); reproduced with this real TXA chain feeding the TX
            // analyzer (tx_inset_probe below). The tone now has its own
            // last_tune_hz, None for the same reason.
            last_passband: None,
            last_tune_hz: None,
            tune_on_dial: false,
            last_eq: None,
            last_compressor: None,
            last_post_gen: None,
            last_ps_mox: None,
            ps_ratio_baseline: None,
            last_ps_enabled: None,
            last_ps_oneshot: None,
            // BUG FIX: was `None`, but PsParams::calibrate_request
            // starts at 0, not absent -- `None != Some(0)` is true, so
            // the very first apply_ps_params call spuriously fired a
            // one-shot manual-calibration trigger (SetPSControl's
            // mancal=1, automode=0), UNDOING the enable call's
            // automode=1 moments earlier (both fire in the same call,
            // calibrate_request's check runs second and wins). Matches
            // PsParams::default's own starting value so the first real
            // comparison is a true no-op, only firing on an actual
            // Calibrate Now click.
            last_ps_calibrate_request: Some(0),
            last_ps_hw_peak: None,
            last_ps_mox_delay: None,
            last_ps_loop_delay: None,
            last_ps_tx_delay_ns: None,
            // Same Some(0)-matches-PsParams::default reasoning as
            // last_ps_calibrate_request above -- both save_corr_request
            // and restore_corr_request also start at 0 in PsParams, so
            // this avoids an equivalent spurious first-apply trigger.
            last_ps_save_corr_request: Some(0),
            last_ps_restore_corr_request: Some(0),
            ps_resend_enabled_countdown: 0,
            ps_corr_path,
        }
    }

    /// See TxParams::tune_on_dial.
    fn set_tune_on_dial(&mut self, on: bool) {
        self.tune_on_dial = on;
    }

    /// mic_samples: TX_BUFFER_SIZE mono samples. Returns interleaved
    /// I/Q f32 TX samples at the DUC rate this channel was opened
    /// with, plus fexchange0's own error code (0 = ok, see call site
    /// below for what nonzero means -- this was previously discarded
    /// entirely, silently hiding a whole class of possible dropout).
    /// The FM CTCSS tone (WDSP's FM modulator adds it), 0 = off.
    fn set_ctcss(&mut self, hz: f32) {
        if self.last_ctcss_hz == Some(hz) {
            return;
        }
        unsafe {
            if hz > 0.0 {
                wdsp::SetTXACTCSSFreq(self.channel, hz as f64);
            }
            wdsp::SetTXACTCSSRun(self.channel, (hz > 0.0) as c_int);
        }
        self.last_ctcss_hz = Some(hz);
    }

    /// FM peak deviation, Hz. REAL REPORT (2026-11-12, issue #15): a US
    /// 2 m repeater wouldn't open on a 103.5 Hz tone. WDSP's FM modulator
    /// adds CTCSS at a fixed 0.10/1.10 of the peak deviation, and this
    /// was fixed at 2500 Hz: the tone measured 227 Hz deviation (an
    /// ignored test, ctcss_tests), where decoders expect around 500 Hz
    /// (about 350 on narrow channels). At 5000 Hz it's 455 Hz.
    fn set_fm_deviation(&mut self, hz: f64) {
        if self.last_fm_deviation_hz == Some(hz) {
            return;
        }
        unsafe {
            wdsp::SetTXAFMDeviation(self.channel, hz);
        }
        self.last_fm_deviation_hz = Some(hz);
    }

    fn process(
        &mut self,
        mic_samples: &[f32],
        mode: Mode,
        mic_gain: f32,
        width_hz: f64,
        low_cut_hz: Option<f64>,
        filter: Option<(f64, f64)>,
        tune: bool,
        two_tone: bool,
        eq: EqualizerParams,
        compressor_enabled: bool,
        compressor_gain_db: f32,
        cessb_enabled: bool,
    ) -> (Vec<f32>, c_int) {
        debug_assert_eq!(mic_samples.len(), TX_BUFFER_SIZE);
        // Broadcast FM isn't a WDSP mode (spectrum::Mode::Wfm): transmit
        // with the receiver on WFM goes out as ordinary FM.
        let (mode, width_hz) = if mode == Mode::Wfm {
            (Mode::Fmn, width_hz.min(crate::spectrum::max_width_hz(Mode::Fmn)))
        } else {
            (mode, width_hz)
        };

        // Live bandpass-freqs update -- see open()'s SetTXABandpassFreqs
        // comment for the full root-cause story. Same
        // change-detection pattern as last_mode/last_gain below, just
        // keyed on the computed (f_low, f_high) pair instead of the
        // raw mode/width so a width change alone (same mode) still
        // triggers it.
        let passband = crate::spectrum::tx_passband_for(mode, width_hz, low_cut_hz, filter);
        if self.last_passband != Some(passband) {
            unsafe {
                wdsp::SetTXABandpassFreqs(self.channel, passband.0, passband.1);
            }
            self.last_passband = Some(passband);
        }
        // Tune tone: the passband's midpoint -- except in CW, where it's
        // 0 Hz, on the carrier. CW's TX frequency is already moved to the
        // dial +/- the CW pitch (main.rs, the zero-beat convention) and its
        // carrier generated at 0 Hz, while passband_for's CW passband sits
        // at +/- the pitch: its midpoint put Tune TWO pitches from the dial.
        // REAL REPORT (2026-11-05): in CWU/CWL with Duplex, Tune never
        // showed in the TX inset, which is zoomed to the CW carrier.
        // PostGen runs after the TX bandpass, so 0 Hz isn't filtered out.
        // With TxParams::tune_on_dial it's 0 Hz in every mode: a carrier
        // on the TX dial frequency (in CW, the same carrier as before).
        let tune_hz = match mode {
            _ if self.tune_on_dial => 0.0,
            Mode::Cwu | Mode::Cwl => 0.0,
            _ => (passband.0 + passband.1) / 2.0,
        };
        if self.last_tune_hz != Some(tune_hz) {
            unsafe {
                wdsp::SetTXAPostGenToneFreq(self.channel, tune_hz);
            }
            self.last_tune_hz = Some(tune_hz);
        }

        // Tune/Two-Tone: WDSP's PostGen generator runs AFTER the
        // ALC/AM/FM stages in xtxa()'s processing order (confirmed in
        // TXA.c), so it overwrites whatever the normal
        // mic->Panel-gain->ALC chain produced -- no interaction with
        // mic input or ALC to worry about, matches rustyHPSDR's own
        // Tune mechanism (set_tuning: ToneMag 0.99999, Mode 0 = Tone,
        // Run toggles the generator on/off).
        //
        // Two-Tone (mode 1, confirmed against WDSP's gen.c) is NOT
        // just an alternative to Tune -- see TxParams::two_tone's doc
        // comment for why PureSignal calibration actually requires it
        // (a steady tone's constant envelope can never fill PS's 16
        // amplitude-bucket collection, so calibration hangs forever
        // regardless of drive/HW Peak/feedback attenuation). Two_tone
        // takes priority if both are somehow set (shouldn't happen --
        // the UI treats them as mutually exclusive). TTMag left at
        // open()'s conservative 0.2/0.2 default rather than Tune's
        // near-max 0.99999 -- two tones summing at max magnitude each
        // would clip.
        let desired = (tune, two_tone);
        if self.last_post_gen != Some(desired) {
            unsafe {
                if two_tone {
                    // BUG FIX: TTMag was never set here at all, so it
                    // stayed at open()'s conservative 0.2/0.2 init value
                    // (peak sum only 0.4, vs Tune's near-max 0.99999)
                    // forever -- confirmed via real hardware testing:
                    // ~0W output with Two-Tone vs ~100W with Tune at
                    // the same TX Power, and a correspondingly tiny
                    // measured envelope (0.0198 vs an expected several
                    // times that). 0.45/0.45 (peak sum 0.9) mirrors
                    // Tune's "near max but leave a little headroom"
                    // choice, adapted for two tones summing instead of
                    // one.
                    //
                    // TRIED AND REVERTED: unequal magnitudes (0.55/0.35)
                    // to avoid the exact-zero envelope null equal
                    // magnitudes produce, on the theory that noise-floor
                    // samples at the null were causing WDSP's scheck()
                    // info[6] bit 0x0010 ("fitted curve dips negative").
                    // Confirmed WRONG on real P2 hardware: unequal
                    // magnitudes never let the envelope reach near-zero
                    // at all, so PS's lowest amplitude bucket never
                    // fills and calibration collection (state=LCOLLECT)
                    // never completes even once -- worse than the
                    // original problem. Equal magnitudes are required
                    // for calibration to complete at all; the 0x0010
                    // cause is still unresolved (see the PureSignal plan
                    // doc's real-hardware-findings section).
                    //
                    // BUG FIX: SetTXAPostGenTTFreq was never called at
                    // all, meaning the two tones ran at whatever WDSP's
                    // internal default/uninitialized frequencies are --
                    // NOT a real, properly-spread two-tone test signal.
                    // Confirmed via piHPSDR's tx_set_twotone
                    // (transmitter.c): it explicitly sets 900/1700 Hz
                    // (negated for LSB-ish modes) before enabling.
                    let (f1, f2) = match mode {
                        Mode::Cwl | Mode::Lsb | Mode::Digl => (-900.0, -1700.0),
                        _ => (900.0, 1700.0),
                    };
                    wdsp::SetTXAPostGenTTFreq(self.channel, f1, f2);
                    // REVERTED AGAIN (2026-09-08, see memory/wdsp_210_port.md
                    // for the full history) -- a second, more aggressive
                    // attempt at bounding the two-tone envelope away from
                    // zero (0.46/0.52, ~0.06 minimum, up from the first
                    // attempt's 0.02) was tried and DISPROVEN by real-
                    // hardware population-count data: raising the null
                    // meaningfully shifted the closest-observed-approach
                    // (env_TX at the lowest-env_RX points moved ~0.0036 ->
                    // ~0.017, ~4.7x higher) but left the AFFECTED FRACTION
                    // (samples with fitted gain >10x baseline) essentially
                    // unchanged, ~44-46% either way -- and a new ym>100
                    // tail appeared that wasn't present before. Confirms the
                    // affected population isn't concentrated at the exact
                    // envelope null at all -- it's spread broadly across
                    // roughly the lower half of the two-tone's own dynamic
                    // range, which bounding just the minimum can't touch.
                    // Two-tone envelope shaping is a dead end for this
                    // problem; reverted to piHPSDR's exact 0.49/0.49 rather
                    // than carry an unhelpful divergence from the reference.
                    // The real fix, whatever it is, has to act on a much
                    // wider swath of the sweep than "the null" -- see the
                    // TX-delay (SetPSTXDelay/ps_tx_delay_ns) hypothesis
                    // being investigated next: a genuine TX/RX feedback
                    // TIME misalignment (not just the analog-domain group
                    // delay this control is nominally for) would produce
                    // ratio errors across most of a continuously-varying
                    // envelope's slope, not just at its exact minimum --
                    // a much better match to what this data actually shows.
                    wdsp::SetTXAPostGenTTMag(self.channel, 0.49, 0.49);
                    wdsp::SetTXAPostGenMode(self.channel, 1);
                    wdsp::SetTXAPostGenRun(self.channel, 1);
                } else if tune {
                    wdsp::SetTXAPostGenMode(self.channel, 0);
                    wdsp::SetTXAPostGenToneMag(self.channel, 0.99999);
                    wdsp::SetTXAPostGenRun(self.channel, 1);
                } else {
                    wdsp::SetTXAPostGenRun(self.channel, 0);
                }
            }
            self.last_post_gen = Some(desired);
        }

        if self.last_mode != Some(mode) {
            unsafe {
                wdsp::SetTXAMode(self.channel, mode as c_int);
            }
            self.last_mode = Some(mode);
        }

        if self.last_gain != Some(mic_gain) {
            unsafe {
                wdsp::SetTXAPanelGain1(self.channel, mic_gain as f64);
            }
            self.last_gain = Some(mic_gain);
        }

        // Graphic EQ -- see spectrum::EqualizerParams's doc comment and
        // the RX-side equivalent in spectrum.rs's demod() for the shared
        // reasoning (same WDSP band layouts, same piHPSDR-matching
        // coefficients-then-Run sequence).
        if self.last_eq != Some(eq) {
            unsafe {
                match eq.band_count {
                    EqBandCount::Three => {
                        let mut coeffs = [eq.preamp_db, eq.bands_3_db[0], eq.bands_3_db[1], eq.bands_3_db[2]];
                        wdsp::SetTXAGrphEQ(self.channel, coeffs.as_mut_ptr());
                    }
                    EqBandCount::Ten => {
                        let mut coeffs = [0i32; 11];
                        coeffs[0] = eq.preamp_db;
                        coeffs[1..11].copy_from_slice(&eq.bands_10_db);
                        wdsp::SetTXAGrphEQ10(self.channel, coeffs.as_mut_ptr());
                    }
                }
                wdsp::SetTXAEQRun(self.channel, eq.enabled as c_int);
            }
            self.last_eq = Some(eq);
        }

        // Speech Processor (compressor) + CESSB Overshoot Control.
        // WDSP's own xtxa() processing order (TXA.c) runs the
        // compressor, then osctrl right after it, on the SAME signal --
        // and the WDSP Guide is explicit that "it is the responsibility
        // of the console application to ensure that the Speech
        // Processor is turned ON as a prerequisite for this block! This
        // block will NOT operate properly in the absence of the Speech
        // Processor also being active!" (CESSB Overshoot Control
        // section). Matches the reference console's own behavior
        // exactly (Thetis's chkCPDR_CheckedChanged/TXOsctrlOn): CESSB
        // only actually reaches WDSP's Run call while the compressor is
        // ALSO enabled, regardless of the CESSB checkbox's own state --
        // so unchecking the compressor silently drops CESSB too rather
        // than leaving it running against an inert compressor stage,
        // and re-checking the compressor later does NOT silently
        // resurrect CESSB on its own (effective_cessb is recomputed
        // from both inputs every call, never latched).
        //
        // Gain is fed straight through in dB -- unlike mic_gain's linear
        // SetTXAPanelGain1 convention above, SetTXACompressorGain's own
        // parameter IS dB (confirmed in both the WDSP Guide and the
        // reference console, which passes its dB slider value directly
        // with no linear/dB conversion of its own).
        //
        // Linear Phase TX bandpass filters (recommended by the Guide
        // "for optimum performance" with CESSB) are already this
        // project's default -- see open()'s TXASetMP(channel, 0) call.
        //
        // Real request: force both off on DIGU/DIGL (see Mode::
        // is_digital's own doc comment) regardless of the saved
        // checkbox state -- compressing or CESSB-shaping a digital
        // mode's precisely-encoded tone signal would corrupt exactly
        // the amplitude/timing relationships those modes decode.
        // Deliberately does NOT clear compressor_enabled/cessb_enabled
        // themselves (those stay exactly as the user set them, still
        // saved to config) -- only the WDSP-facing effective_* values
        // are gated here, same "don't latch/clear, recompute every
        // call" reasoning as effective_cessb's own dependency on the
        // compressor above. Switching back to a voice mode later
        // restores whatever was checked before, with no extra action
        // needed.
        let digital_mode = mode.is_digital();
        let effective_compressor = compressor_enabled && !digital_mode;
        let effective_cessb = cessb_enabled && effective_compressor;
        let desired_compressor = (effective_compressor, compressor_gain_db, effective_cessb);
        if self.last_compressor != Some(desired_compressor) {
            unsafe {
                wdsp::SetTXACompressorGain(self.channel, compressor_gain_db as f64);
                wdsp::SetTXACompressorRun(self.channel, effective_compressor as c_int);
                wdsp::SetTXAosctrlRun(self.channel, effective_cessb as c_int);
            }
            self.last_compressor = Some(desired_compressor);
        }

        // Confirmed against the reference: real mono mic sample in the
        // first slot of each interleaved pair, zero in the second (a
        // real-valued signal presented as a complex one with zero
        // quadrature component) -- NOT duplicating the sample into
        // both slots as an earlier, unconfirmed version of this file
        // did. Gain is no longer applied here at all -- that's now
        // entirely WDSP's Panel gain stage's job, set above.
        for (i, &s) in mic_samples.iter().enumerate() {
            self.mic_scratch[i * 2] = s as f64;
            self.mic_scratch[i * 2 + 1] = 0.0;
        }

        let mut error: c_int = 0;
        unsafe {
            wdsp::fexchange0(
                self.channel,
                self.mic_scratch.as_mut_ptr(),
                self.iq_scratch.as_mut_ptr(),
                &mut error,
            );
        }

        (self.iq_scratch.iter().map(|&v| v as f32).collect(), error)
    }

    fn meter(&self, mt: u32) -> f64 {
        unsafe { wdsp::GetTXAMeter(self.channel, mt as c_int) }
    }

    /// PureSignal: tells WDSP the current PTT state -- confirmed
    /// against Thetis (console.cs), which calls this on EVERY MOX
    /// transition (TX and RX), not just once at setup. Edge-triggered
    /// (only calls into WDSP when the state actually changes) as a
    /// cheap FFI-call optimization, same pattern as last_mode/
    /// last_gain elsewhere in this struct -- not a correctness
    /// requirement.
    fn set_ps_mox(&mut self, mox_on: bool) {
        if self.last_ps_mox != Some(mox_on) {
            if mox_on {
                // BUG FIX (2026-09-07, real-hardware finding): feed_ps's
                // low-RX-envelope filter's baseline (ps_ratio_baseline)
                // persists across the whole TX channel's lifetime by
                // design (see feed_ps's doc comment), but a real test
                // session routinely changes drive power/attenuation
                // BETWEEN transmissions without restarting the app --
                // each of those changes shifts the true TX/RX ratio, so
                // a baseline seeded under one set of conditions can end
                // up wildly mismatched to the next. When mismatched
                // badly enough, EVERY sample in a chunk can look like a
                // false-positive outlier, silently skipping the `pscc`
                // call for that whole chunk (feed_ps's `if kept == 0
                // {return}`) -- which stalls PureSignal's state machine
                // completely (a real report: "Running" mode showed zero
                // activity for a full 2 minutes despite MOX genuinely
                // held the whole time, confirmed via feed_ps's own
                // sample counter still climbing) while looking, from the
                // Settings -> PureSignal UI, identical to WDSP itself
                // being stuck. Resetting on every MOX off->on transition
                // -- the natural "start of a new attempt" moment, since
                // any setting change happens between transmissions --
                // means the filter starts permissive and reconverges
                // within the new transmission instead of judging it
                // against stale history.
                self.ps_ratio_baseline = None;
            }
            unsafe {
                wdsp::SetPSMox(self.channel, mox_on as c_int);
            }
            self.last_ps_mox = Some(mox_on);
        }
    }

    /// PureSignal: applies Settings -> PureSignal's live controls,
    /// each edge-triggered against its own cached last-value (same
    /// pattern as last_mode/last_gain elsewhere in this struct) so an
    /// unchanged control costs nothing beyond the comparison. `enabled`
    /// toggling maps to the confirmed Thetis/piHPSDR call patterns:
    /// `SetPSControl(ch,0,1,0,0)` (single manual calibration -- see
    /// PsParams::oneshot's doc comment) or `SetPSControl(ch,0,0,1,0)`
    /// (continuous auto-calibrate) when true, depending on `oneshot`;
    /// `SetPSControl(ch,1,0,0,0)` (reset/off) when false.
    /// `calibrate_request` is a monotonic counter rather than a plain
    /// bool specifically so a click is never missed/coalesced with
    /// another change in the same chunk -- any change in the counter
    /// (not just "became true") triggers one single-shot manual
    /// calibration (`SetPSControl(ch,1,1,0,0)`).
    fn apply_ps_params(&mut self, ps: &PsParams) {
        // BUG FIX (2026-09-08): this resend block used to sit at the very
        // end of this function. Every call site below that ALSO sets
        // `ps_resend_enabled_countdown` (the mode-switch branch just
        // below, and the calibrate_request/restore_corr_request branches
        // further down) runs BEFORE it in a single top-to-bottom call --
        // so on the exact same `apply_ps_params` invocation that just
        // sent `SetPSControl(ch,1,0,0,0)` (reset alone) or otherwise
        // changed `ctrl.reset`, this block would immediately fire too and
        // send a follow-up `SetPSControl` call with `reset=0`,
        // overwriting `ctrl.reset` back to 0 -- all before WDSP's own
        // pscc() state-machine tick (which runs once per tx.rs loop
        // iteration, strictly AFTER this whole function returns for that
        // iteration -- never in the middle of it) ever gets a chance to
        // actually observe `reset=1` and act on it. That silently turned
        // every "send reset, then resend the resume command a moment
        // later" sequence in this function into "reset is set then
        // immediately un-set before it can ever take effect". Moving this
        // block to the TOP fixes it for every caller below at once: on
        // the call that sets a fresh countdown, this block still sees the
        // OLD (already-expired, typically 0) countdown value and does
        // nothing, so the reset just sent survives untouched into the
        // next pscc() tick; the resend itself only starts firing on
        // SUBSEQUENT calls, once genuinely after that tick.
        if self.ps_resend_enabled_countdown > 0 {
            self.ps_resend_enabled_countdown -= 1;
            if ps.enabled {
                unsafe {
                    if ps.oneshot {
                        wdsp::SetPSControl(self.channel, 0, 1, 0, 0);
                    } else {
                        wdsp::SetPSControl(self.channel, 0, 0, 1, 0);
                    }
                }
            }
        }
        if self.last_ps_enabled != Some(ps.enabled) {
            unsafe {
                if ps.enabled {
                    if ps.oneshot {
                        wdsp::SetPSControl(self.channel, 0, 1, 0, 0);
                    } else {
                        wdsp::SetPSControl(self.channel, 0, 0, 1, 0);
                    }
                } else {
                    wdsp::SetPSControl(self.channel, 1, 0, 0, 0);
                }
            }
            self.last_ps_enabled = Some(ps.enabled);
            self.last_ps_oneshot = Some(ps.oneshot);
        } else if self.last_ps_oneshot != Some(ps.oneshot) {
            // Mode switched while already enabled -- matches piHPSDR's
            // ps_off_on (tx_ps_reset then tx_ps_resume): reset first so
            // the state machine doesn't try to carry over
            // mancal/automode state from the old mode, then resend the
            // correct resume command via the same short-window resend
            // mechanism restore_corr_request uses below (the state-
            // machine tick that processes the reset runs on WDSP's own
            // audio-chunk cadence, not synchronously with this call).
            if ps.enabled {
                unsafe {
                    wdsp::SetPSControl(self.channel, 1, 0, 0, 0);
                }
                self.ps_resend_enabled_countdown = 50; // ~530ms at TX_BUFFER_SIZE/48kHz
            }
            self.last_ps_oneshot = Some(ps.oneshot);
        }
        if self.last_ps_calibrate_request != Some(ps.calibrate_request) {
            // BUG FIX (2026-09-08, real-hardware finding): this used to be
            // a single `SetPSControl(ch,1,1,0,0)` call -- reset=1 AND
            // mancal=1 together, with automode hardcoded to 0 regardless
            // of whether "Running (continuous auto-calibrate)" was
            // checked. That silently force-disabled continuous
            // auto-calibrate on every "Calibrate Now" click, and nothing
            // ever re-asserted automode=1 afterward (apply_ps_params's
            // enable/oneshot edge-triggers above only refire when
            // ps.enabled/ps.oneshot themselves change, which a
            // Calibrate-Now click doesn't touch). WDSP's state machine
            // (calcc.c's pscc()) only loops LSETUP<->LCALC up to 3 times
            // on repeated `scOK` failures before falling back to LRESET,
            // which itself only leaves LRESET again if `automode ||
            // mancal` is still set at that point -- with automode
            // force-cleared by the click and mancal already consumed
            // (LWAIT unconditionally zeroes it the first time state
            // reaches there), the whole state machine parked itself in
            // LRESET permanently after at most 3 retries. This matches
            // the exact symptom reported all session: "Measured Peak
            // stays 0.0000, only nudges to a real nonzero value then
            // back to 0 right when Calibrate Now is clicked, Running
            // (continuous) alone never does anything" -- every real-
            // hardware PureSignal test this session necessarily involved
            // at least one Calibrate Now click, so PureSignal never
            // actually got a sustained, continuous calibration window
            // long enough to succeed, independent of WDSP/DSP tuning or
            // the ALEX_PS_BIT hardware-routing fix -- both real, but
            // chasing a symptom this bug alone was enough to fully
            // explain.
            //
            // Confirmed against deskHPSDR's own Calibrate-Now equivalent
            // (transmitter.c's `ps_off_on`, called via `tx_ps_reset()`
            // then `tx_ps_resume()`, ps_menu.c): it ALWAYS issues two
            // SEPARATE SetPSControl calls -- reset alone first
            // (`reset=1,mancal=0,automode=0,turnon=0`), then resume in
            // whichever mode the OneShot checkbox currently says
            // (`mancal=1` or `automode=1`) -- never a combined
            // reset+mancal call. Replicated here as reset-alone now, then
            // reusing the existing short-delay resend mechanism below
            // (already used for PSRestoreCorr) to resend the CORRECT
            // mode a few ticks later, once WDSP's own state-machine tick
            // has actually processed the reset -- same two-step shape as
            // deskHPSDR's reset-then-100ms-sleep-then-resume, just paced
            // via the resend countdown instead of a blocking sleep.
            unsafe {
                wdsp::SetPSControl(self.channel, 1, 0, 0, 0);
            }
            self.last_ps_calibrate_request = Some(ps.calibrate_request);
            self.ps_resend_enabled_countdown = 50; // ~530ms at TX_BUFFER_SIZE/48kHz
        }
        if self.last_ps_hw_peak != Some(ps.hw_peak) {
            unsafe {
                wdsp::SetPSHWPeak(self.channel, ps.hw_peak);
            }
            self.last_ps_hw_peak = Some(ps.hw_peak);
        }
        if self.last_ps_mox_delay != Some(ps.mox_delay) {
            unsafe {
                wdsp::SetPSMoxDelay(self.channel, ps.mox_delay);
            }
            self.last_ps_mox_delay = Some(ps.mox_delay);
        }
        if self.last_ps_loop_delay != Some(ps.loop_delay) {
            unsafe {
                wdsp::SetPSLoopDelay(self.channel, ps.loop_delay);
            }
            self.last_ps_loop_delay = Some(ps.loop_delay);
        }
        if self.last_ps_tx_delay_ns != Some(ps.tx_delay_ns) {
            unsafe {
                // WDSP's SetPSTXDelay takes seconds, not nanoseconds --
                // confirmed against piHPSDR/Thetis, both of which
                // expose this to the user in ns (a PA/relay group delay
                // is naturally a small ns-scale number) but convert
                // before the call.
                wdsp::SetPSTXDelay(self.channel, ps.tx_delay_ns * 1e-9);
            }
            self.last_ps_tx_delay_ns = Some(ps.tx_delay_ns);
        }
        if self.last_ps_save_corr_request != Some(ps.save_corr_request) {
            self.ps_corr_action(wdsp::PSSaveCorr as PsCorrFn);
            self.last_ps_save_corr_request = Some(ps.save_corr_request);
        }
        if self.last_ps_restore_corr_request != Some(ps.restore_corr_request) {
            self.ps_corr_action(wdsp::PSRestoreCorr as PsCorrFn);
            self.last_ps_restore_corr_request = Some(ps.restore_corr_request);
            // See ps_resend_enabled_countdown's doc comment -- only
            // needed to re-assert continuous auto-calibrate. In OneShot
            // mode, PSRestoreCorr's own LTURNON handling already leaves
            // WDSP exactly where OneShot wants it (LSTAYON: apply the
            // restored table, don't keep relearning) -- resending
            // mancal=1 here would instead force a fresh, unwanted
            // recalibration attempt right after every restore.
            if !ps.oneshot {
                self.ps_resend_enabled_countdown = 50; // ~530ms at TX_BUFFER_SIZE/48kHz
            }
        }
    }

    /// Shared body for the save/restore edge-triggers above -- both
    /// take the same (channel, *mut c_char) shape, differing only in
    /// which WDSP function to call. No-ops (doesn't call into WDSP at
    /// all) if `ps_corr_path` is None (e.g. $HOME unset at connect
    /// time) rather than attempting a call with a made-up path.
    fn ps_corr_action(&self, f: PsCorrFn) {
        let Some(path) = &self.ps_corr_path else { return };
        let Some(path_str) = path.to_str() else { return };
        let Ok(c_path) = CString::new(path_str) else { return };
        // into_raw (not as_ptr): calcc.c's PSSaveCorr/PSRestoreCorr copy
        // the filename into their own fixed-size internal buffer
        // (`while (a->util.savefile[i++] = *filename++);`) synchronously
        // before returning -- confirmed via source, not just assumed --
        // so a short-lived pointer from as_ptr() would already be valid
        // for the whole call. into_raw()+from_raw() here anyway, purely
        // to make the ownership/cleanup explicit rather than relying on
        // CString's Drop timing relative to the FFI call.
        let ptr = c_path.into_raw();
        unsafe {
            f(self.channel, ptr);
            drop(CString::from_raw(ptr));
        }
    }

    /// PureSignal: reads back live status for the UI (Settings ->
    /// PureSignal's feedback-level meter, Correcting indicator, and
    /// Get Peak readout) -- confirmed against Thetis/piHPSDR's own
    /// polling of the same three values, plus info[6]'s documented
    /// over-drive bit (WDSP Guide Rev 2.1.0, PsStatus::over_drive's doc
    /// comment) added during the WDSP 2.10 port's real-hardware
    /// PureSignal debugging. `GetPSInfo` fills a 16-int array; the
    /// remaining indices are raw diagnostic counters neither reference
    /// app gives semantic meaning to.
    fn read_ps_status(&self) -> PsStatus {
        let mut info = [0i32; 16];
        let mut max_tx: f64 = 0.0;
        unsafe {
            wdsp::GetPSInfo(self.channel, info.as_mut_ptr());
            wdsp::GetPSMaxTX(self.channel, &mut max_tx);
        }
        PsStatus {
            feedback_level: info[4],
            correcting: info[14] != 0,
            max_tx,
            over_drive: info[6] & 2 != 0,
            curve_status: [info[0], info[1], info[2], info[3]],
            solution_check: info[6],
            state: info[15],
        }
    }

    /// PureSignal: feeds one chunk of forward (tx) and feedback (rx)
    /// IQ into WDSP's calcc engine. `size` is the pair count -- all
    /// four slices must be exactly this long. See tx.rs's module note
    /// and the PureSignal plan for the confidence caveats on this
    /// whole exchange (no confirmed-working reference for the exact
    /// call cadence, unlike the rest of this file's WDSP calls).
    ///
    /// Calls `pscc` (double-precision I/Q pairs) directly as of the
    /// WDSP 2.10 port (2026-09-07) -- the float-buffer `psccF` wrapper
    /// this used to call is gone upstream. Confirmed by reading the OLD
    /// `psccF` source before it was replaced: it was ALWAYS just this
    /// same float->double conversion loop followed by a plain call to
    /// `pscc`, with its `mox`/`solidmox` parameters already dead code
    /// (commented out, never assigned) even then -- real mox state has
    /// always flowed through the separate `SetPSMox` call this struct
    /// already makes elsewhere, not through this function -- so doing
    /// the same conversion here, without those two dead parameters,
    /// changes nothing behaviorally.
    ///
    /// LOW-RX-ENVELOPE FILTER (added 2026-09-07, WDSP 2.10 PureSignal
    /// calibration investigation -- see memory/wdsp_210_port.md for the
    /// full history): real-hardware two-tone calibration was reliably
    /// hitting calcc.c's NF_FIT_BAD_CONDNUM on the magnitude curve fit,
    /// traced to WDSP's magnitude/gain formula (TX envelope / RX
    /// envelope, effectively no floor beyond calcc.c's own 1e-30 guard)
    /// producing gain "outliers" up to ~700x sane values whenever the
    /// RX feedback envelope reads implausibly small relative to the TX
    /// envelope driving it (real feedback-path noise/timing, not just
    /// the two-tone envelope's own genuine nulls -- confirmed by
    /// showing the outlier magnitude tracks null depth but never fully
    /// clears CONDNUM even with the null bounded away from zero via a
    /// two-tone magnitude tweak, which was reverted -- see process()'s
    /// PostGen setup). WDSP's own outlier rejection in the NURBS fit
    /// wasn't excluding enough of these before the fit matrix went
    /// ill-conditioned.
    ///
    /// Filters candidate samples here instead, before they ever reach
    /// WDSP: compute each sample's TX/RX envelope ratio, and drop any
    /// sample whose ratio exceeds `PS_FEED_MAX_RATIO_MULTIPLIER` times a
    /// long-run baseline ratio -- i.e. "this sample's RX response is
    /// implausibly small compared to how this TX channel has been
    /// behaving overall". A genuinely low-drive sample (needed for
    /// calcc.c's near-zero calibration bucket) has RX scaling down
    /// proportionally with TX, so its ratio stays near the baseline and
    /// it's kept; only disproportionate outliers get dropped.
    ///
    /// FIRST ATTEMPT (kept here as a documented dead end): filtered each
    /// `TX_BUFFER_SIZE`(512)-sample chunk against THAT SAME chunk's own
    /// median ratio. Real-hardware testing showed 28.7% of all samples
    /// getting dropped, and collection never completing (feedback
    /// level/measured peak stuck at 0, same symptom as the earlier
    /// TX-envelope-shaping regression) -- traced to the fact that a
    /// two-tone envelope spends a substantial fraction of its time near
    /// its nulls (a smooth minimum, not a sharp one), so a large chunk
    /// fraction can legitimately be low-drive/low-ratio-noisy at once;
    /// filtering each chunk against ITS OWN median lets that
    /// concentration skew the very baseline used to judge it, over-
    /// filtering exactly the near-zero-drive samples bucket 0 needs.
    ///
    /// Fixed by decoupling the two: `ps_ratio_baseline` is a slow EMA
    /// (alpha below) updated from each chunk's median but PERSISTED
    /// across the whole TX channel's lifetime, and each chunk is
    /// filtered against the baseline's value from BEFORE this chunk's
    /// own contribution is folded in -- so one contaminated chunk can't
    /// skew the threshold used to filter itself. Also reset on every MOX
    /// off->on transition (see set_ps_mox) after a real-hardware
    /// finding that the persisted baseline could go stale across a
    /// session that changes drive power/attenuation between
    /// transmissions, silently skipping `pscc` for whole chunks and
    /// stalling the state machine.
    ///
    /// SECOND ATTEMPT (also a dead end, kept for the record): multiplier
    /// 15.0x, reasoned as "loose enough not to starve bucket 0 the way
    /// the tight (6.0x) first attempt did, while still well below the
    /// observed 140-765x pathological range". Real-hardware testing
    /// (with the baseline-staleness bug above already fixed, so this
    /// was a clean test of the multiplier alone) showed IDENTICAL
    /// `NF_FIT_BAD_CONDNUM` results to no filtering at all. This means
    /// the contamination isn't a small number of extreme (140x+)
    /// spikes cleanly separable from ~1x-ish sane data -- there's
    /// apparently a continuous spread of moderately-elevated ratios
    /// (a handful of x up to the extreme spikes) that a loose threshold
    /// lets straight through, and WDSP's own fit is sensitive enough to
    /// that remaining contamination alone to still fail.
    ///
    /// THIRD ATTEMPT (also a dead end): tried 4.0x (real PA compression
    /// rarely exceeds 2-3x, so this still left a little margin), to see
    /// whether cutting into that moderate-ratio range would help.
    /// Real-hardware result: 39.2% of samples dropped and collection
    /// stalled again (measured peak stuck at 0.0000) -- the SAME
    /// symptom as the very first (6.0x, self-referential-median)
    /// attempt, but this time confirmed to be the multiplier itself,
    /// not the baseline-staleness bug (already fixed by then).
    ///
    /// Between a clean 15.0x (collection fine, zero improvement) and a
    /// clean 4.0x (collection stalls, so CONDNUM's fate at that
    /// tightness is unknown), there's no evidence of a middle multiplier
    /// that both preserves collection AND fixes the fit -- the "good"
    /// (near-null, needed) and "bad" (noise-contaminated) samples
    /// aren't cleanly separable by TX/RX ratio alone. Reverted to 15.0x
    /// (confirmed to at least not break collection) as the current
    /// value. A simple per-sample ratio threshold looks like a dead end
    /// for this specific problem -- see memory/wdsp_210_port.md for
    /// where this investigation goes next.
    fn feed_ps(&mut self, itx: &[f32], qtx: &[f32], irx: &[f32], qrx: &[f32]) {
        // BYPASSED (2026-09-08): disabled for a clean test of
        // SetPSDeadlockMinFrac alone -- after re-porting from
        // deskHPSDR's newer WDSP revision, collection started stalling
        // again at the SAME 15.0x multiplier that was confirmed
        // collection-safe just before the re-port, meaning the new
        // revision's collection requirements interact with this filter
        // differently than the old one did. deskHPSDR itself feeds
        // pscc() zero-preprocessed samples, so matching that exactly
        // (rather than guessing at new filter parameters on top of an
        // already-uncertain fix) is the cleanest way to isolate whether
        // SetPSDeadlockMinFrac alone is sufficient.
        const FILTER_ENABLED: bool = false;
        const MIN_ENV: f32 = 1.0e-6;
        const PS_FEED_MAX_RATIO_MULTIPLIER: f32 = 15.0;
        const BASELINE_EMA_ALPHA: f32 = 0.05;

        let size = itx.len();
        let mut tx_env = vec![0.0f32; size];
        let mut rx_env = vec![0.0f32; size];
        let mut ratios: Vec<f32> = Vec::with_capacity(size);
        for i in 0..size {
            tx_env[i] = (itx[i] * itx[i] + qtx[i] * qtx[i]).sqrt();
            rx_env[i] = (irx[i] * irx[i] + qrx[i] * qrx[i]).sqrt();
            if tx_env[i] >= MIN_ENV && rx_env[i] >= MIN_ENV {
                ratios.push(tx_env[i] / rx_env[i]);
            }
        }
        let chunk_median = if ratios.is_empty() {
            None
        } else {
            let mid = ratios.len() / 2;
            ratios.select_nth_unstable_by(mid, |a, b| a.partial_cmp(b).unwrap());
            Some(ratios[mid])
        };

        // Snapshot the baseline BEFORE folding this chunk's own median
        // into it, so this chunk is filtered against prior history, not
        // partly against itself.
        let baseline = self.ps_ratio_baseline;
        if let Some(med) = chunk_median {
            self.ps_ratio_baseline = Some(match baseline {
                Some(prev) => prev + BASELINE_EMA_ALPHA * (med - prev),
                None => med,
            });
        }

        let mut temptx = Vec::with_capacity(size * 2);
        let mut temprx = Vec::with_capacity(size * 2);
        for i in 0..size {
            let valid = tx_env[i] >= MIN_ENV && rx_env[i] >= MIN_ENV;
            let keep = !FILTER_ENABLED
                || (valid
                    && match baseline {
                        Some(base) => (tx_env[i] / rx_env[i]) <= base * PS_FEED_MAX_RATIO_MULTIPLIER,
                        None => true,
                    });
            if keep {
                temptx.push(itx[i] as f64);
                temptx.push(qtx[i] as f64);
                temprx.push(irx[i] as f64);
                temprx.push(qrx[i] as f64);
            }
        }

        let kept = temptx.len() / 2;
        if kept == 0 {
            return;
        }
        unsafe {
            wdsp::pscc(self.channel, kept as c_int, temptx.as_mut_ptr(), temprx.as_mut_ptr());
        }
    }
}

impl Drop for TxProcessor {
    fn drop(&mut self) {
        // Same lock TxProcessor::open takes around OpenChannel -- see
        // wdsp_sys::SETUP_LOCK's doc comment and spectrum.rs's
        // SpectrumAnalyzer::drop (identical fix, same root cause: a
        // real "double free or corruption" from CloseChannel never
        // being covered by this lock, only setup was).
        // WDSP 2.11: off-and-wait before CloseChannel -- see
        // SpectrumAnalyzer::drop.
        unsafe {
            wdsp::SetChannelState(self.channel, 0, 1);
        }
        let _guard = wdsp::SETUP_LOCK.lock().unwrap();
        unsafe {
            wdsp::CloseChannel(self.channel);
        }
    }
}

/// PureSignal: drains exactly `pairs` matching pairs from the
/// TX-feedback and RX-feedback queues, normalized to [-1.0, 1.0], 1:1
/// (no decimation -- see this module's top doc comment for a real bug
/// this function used to have, an unnecessary 2:1 RX-feedback
/// averaging that suppressed Feedback Level). Returns None (leaving
/// both queues completely untouched) if either doesn't have enough
/// data yet -- feedback arrives with real network latency behind the
/// corresponding TX audio it's paired with here, so an empty/partial
/// queue is the normal case right after PTT, not an error condition.
fn drain_ps_feedback(
    tx_feedback: &Mutex<VecDeque<IqSample>>,
    rx_feedback: &Mutex<VecDeque<IqSample>>,
    pairs: usize,
) -> Option<(Vec<f32>, Vec<f32>, Vec<f32>, Vec<f32>)> {
    let mut tx_q = tx_feedback.lock().unwrap();
    let mut rx_q = rx_feedback.lock().unwrap();
    if tx_q.len() < pairs || rx_q.len() < pairs {
        return None;
    }

    let mut itx = Vec::with_capacity(pairs);
    let mut qtx = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        let s = tx_q.pop_front().unwrap();
        itx.push(s.i as f32 / PS_IQ_NORM);
        qtx.push(s.q as f32 / PS_IQ_NORM);
    }
    drop(tx_q);

    let mut irx = Vec::with_capacity(pairs);
    let mut qrx = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        let s = rx_q.pop_front().unwrap();
        irx.push(s.i as f32 / PS_IQ_NORM);
        qrx.push(s.q as f32 / PS_IQ_NORM);
    }
    drop(rx_q);

    Some((itx, qtx, irx, qrx))
}

/// Generates the actual on-air RF envelope for "send CW text" (Settings
/// -> CW's 5 message slots, sent via the main window's CW send
/// control) -- see TxHandle::send_cw_text's doc comment for the whole
/// feature.
///
/// Deliberately bypasses TxProcessor/WDSP's fexchange0 entirely, unlike
/// Tune/Two-Tone (which stay inside the normal mic-audio -> WDSP TXA
/// pipeline, using WDSP's own PostGen tone generator -- see run()'s own
/// doc comment on that mechanism). CW can't reuse that path: PostGen's
/// generated tone still passes through TXA's own bandpass filter
/// (always active, SetTXABandpassFreqs), which would filter out a
/// literal on-frequency (0Hz-offset) carrier -- exactly what CW keying
/// needs, and exactly what piHPSDR's own CW implementation does
/// (`I(t)=1, Q(t)=0`, i.e. a plain carrier at the dial frequency, shaped
/// only by an envelope, generated OUTSIDE WDSP's normal SSB-modulation
/// chain for precisely this reason).
///
/// `elements`/`active`/`busy` are the three points of contact with the
/// controlling UI thread (main.rs): `elements` is loaded (replaced
/// wholesale) by TxHandle::send_cw_text before `active` is set true;
/// this generator only ever pops from the FRONT and never re-reads it
/// once started (main.rs owns the write side entirely). `active` false
/// means "stop as soon as reasonably possible" (TxHandle::stop_cw_text)
/// -- ramps the CURRENT element down over one short envelope-ramp
/// rather than cutting off abruptly (a hard edge is an audible/visible
/// key click), then clears whatever's left in `elements` so a later,
/// unrelated send doesn't inherit a stale backlog. `busy` is owned
/// entirely by THIS generator (main.rs only ever reads it, via
/// TxHandle::cw_text_busy) -- true from the moment TxHandle::
/// send_cw_text sets it (so the UI reflects "sending" immediately, not
/// only once this thread notices), false the instant generation
/// actually stops (natural completion OR abort-ramp-finished).
struct CwTextGen {
    elements: Arc<Mutex<VecDeque<(bool, u32)>>>,
    active: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    /// `Some((keyed, remaining_samples))` while partway through a
    /// specific element (on OR off); `None` between elements/when
    /// idle. Persists across chunks -- even a fast (60 WPM) dot is
    /// several chunks long at typical DUC rates.
    current: Option<(bool, i64)>,
    /// Envelope amplitude, ramped toward 0.0 or 1.0 by a fixed per-
    /// sample step -- never stepped directly to the target, same
    /// click-avoidance reasoning as audio.rs's CwSidetone.
    gain: f32,
    sidetone_phase: f32,
}

impl CwTextGen {
    fn new(elements: Arc<Mutex<VecDeque<(bool, u32)>>>, active: Arc<AtomicBool>, busy: Arc<AtomicBool>) -> Self {
        Self { elements, active, busy, current: None, gain: 0.0, sidetone_phase: 0.0 }
    }

    /// Whether this generator has anything left to do THIS chunk --
    /// either genuinely active, or still ramping down/settling after
    /// `active` went false. run()'s main loop uses this (not `active`
    /// directly) to decide whether to take the CW-text branch at all,
    /// so an abort's trailing ramp-down still gets to complete cleanly
    /// even after the controlling flag has already flipped.
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed) || self.current.is_some() || self.gain > 0.0
    }

    /// Fills `iq` (cleared first, then `2*count` interleaved I,Q
    /// samples -- I=envelope, Q=0.0) and `mono` (cleared first, then
    /// `count` samples -- a sidetone-frequency tone gated by the SAME
    /// envelope, for TxHandle::tx_audio_monitor/waveform_tap so the
    /// operator can actually hear what's being sent) at `rate` (the
    /// DUC rate -- iq's own envelope timing is denominated in this same
    /// rate, matching how `elements`' durations were encoded by
    /// cw_encoder::text_to_elements).
    fn fill(&mut self, count: usize, rate: u32, sidetone_freq_hz: f32, sidetone_volume: f32, iq: &mut Vec<f32>, mono: &mut Vec<f32>) {
        iq.clear();
        mono.clear();
        // Same 5ms envelope-ramp reasoning as audio.rs's
        // CW_SIDETONE_RAMP_SAMPLES -- long enough to be genuinely
        // click-free, short enough not to audibly soften dots even at
        // 60 WPM.
        let ramp_step = 1.0 / (0.005 * rate as f32).max(1.0);
        let tone_step = 2.0 * std::f32::consts::PI * sidetone_freq_hz / rate as f32;
        let aborting = !self.active.load(Ordering::Relaxed);
        for _ in 0..count {
            if self.current.is_none() && !aborting {
                match self.elements.lock().unwrap().pop_front() {
                    Some((on, duration)) => self.current = Some((on, duration as i64)),
                    None => self.busy.store(false, Ordering::Relaxed), // drained naturally
                }
            }
            let target: f32 = match self.current {
                Some((true, _)) if !aborting => 1.0,
                _ => 0.0, // off element, aborting, or nothing queued -- settle to silence
            };
            if self.gain < target {
                self.gain = (self.gain + ramp_step).min(target);
            } else if self.gain > target {
                self.gain = (self.gain - ramp_step).max(target);
            }
            if let Some((_, remaining)) = self.current.as_mut() {
                *remaining -= 1;
                if *remaining <= 0 {
                    self.current = None;
                }
            }
            iq.push(self.gain);
            iq.push(0.0);
            self.sidetone_phase += tone_step;
            if self.sidetone_phase >= 2.0 * std::f32::consts::PI {
                self.sidetone_phase -= 2.0 * std::f32::consts::PI;
            }
            mono.push(sidetone_volume * self.gain * self.sidetone_phase.sin());
        }
        if aborting && self.gain <= 0.0 {
            // Ramp-down finished -- drop whatever was left unsent so a
            // later, unrelated send never inherits this backlog.
            self.current = None;
            self.elements.lock().unwrap().clear();
            self.busy.store(false, Ordering::Relaxed);
        }
    }
}

/// Live CW keying from a remote client's key or paddles (see
/// radio::CwLive): plays the key transitions remote.rs schedules on the
/// shared sample clock -- a carrier shaped like CwTextGen's (same 5 ms
/// ramps, same sidetone monitor), but open-ended: the key stays down until
/// a transition says up, however long that is.
struct CwLiveGen {
    down: bool,
    gain: f32,
    sidetone_phase: f32,
}

impl CwLiveGen {
    fn new() -> Self {
        Self { down: false, gain: 0.0, sidetone_phase: 0.0 }
    }

    /// Keying, or still ramping down from the last element.
    fn is_active(&self, live: &CwLive) -> bool {
        live.active.load(Ordering::Relaxed) || self.down || self.gain > 0.0
    }

    /// As CwTextGen::fill, playing `live`'s transitions as their samples
    /// come round on its clock, which this advances.
    #[allow(clippy::too_many_arguments)]
    fn fill(
        &mut self,
        live: &CwLive,
        count: usize,
        rate: u32,
        sidetone_freq_hz: f32,
        sidetone_volume: f32,
        iq: &mut Vec<f32>,
        mono: &mut Vec<f32>,
    ) {
        iq.clear();
        mono.clear();
        let ramp_step = 1.0 / (0.005 * rate as f32).max(1.0);
        let tone_step = 2.0 * std::f32::consts::PI * sidetone_freq_hz / rate as f32;
        let mut clock = live.clock.load(Ordering::Relaxed);
        let mut events = live.events.lock().unwrap();
        for _ in 0..count {
            while events.front().is_some_and(|&(at, _)| at <= clock) {
                self.down = events.pop_front().unwrap().1;
            }
            let target = if self.down { 1.0 } else { 0.0 };
            if self.gain < target {
                self.gain = (self.gain + ramp_step).min(target);
            } else if self.gain > target {
                self.gain = (self.gain - ramp_step).max(target);
            }
            clock += 1;
            iq.push(self.gain);
            iq.push(0.0);
            self.sidetone_phase += tone_step;
            if self.sidetone_phase >= 2.0 * std::f32::consts::PI {
                self.sidetone_phase -= 2.0 * std::f32::consts::PI;
            }
            mono.push(sidetone_volume * self.gain * self.sidetone_phase.sin());
        }
        drop(events);
        live.clock.store(clock, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
/// TX delay ("RF delay" in Thetis), in ms: after the radio is keyed,
/// how long it sends silence before any RF -- time for an amplifier's
/// or external relay's T/R switching (keyed by the radio's PTT output,
/// or a CAT serial port's PTT out line) to close before power arrives.
/// 0 = none; a radio with no saved value gets main.rs's
/// DEFAULT_TX_RF_DELAY_MS. Set from Settings -> TX (main.rs) and the
/// radio's saved config. Only RF that hpsdr-rs makes is held back: a
/// radio's own internal CW keyer makes its RF itself.
pub static TX_RF_DELAY_MS: AtomicU32 = AtomicU32::new(0);

/// The TX watchdog (see TX_WATCHDOG_TIMEOUT): drops `mox` once the TX
/// thread's `heartbeat` has stood still for `timeout` while transmitting.
/// Its own thread, as the UI may be stuck too. It keeps MOX off for as
/// long as the TX thread stays stuck, so a CAT/TCI client or anything
/// else asking for MOX meanwhile can't key the radio either.
fn spawn_tx_watchdog(heartbeat: Arc<AtomicU64>, mox: Arc<AtomicBool>, stop: Arc<AtomicBool>, timeout: Duration) {
    thread::spawn(move || {
        let mut last_beat = heartbeat.load(Ordering::Relaxed);
        let mut last_change = Instant::now();
        let mut tripped = false;
        while !stop.load(Ordering::Relaxed) {
            thread::sleep((timeout / 8).min(Duration::from_millis(250)));
            let beat = heartbeat.load(Ordering::Relaxed);
            if beat != last_beat || (!mox.load(Ordering::Relaxed) && !tripped) {
                if tripped && beat != last_beat {
                    eprintln!("tx: watchdog: the TX thread is running again");
                }
                last_beat = beat;
                last_change = Instant::now();
                tripped = false;
                continue;
            }
            if last_change.elapsed() >= timeout && mox.load(Ordering::Relaxed) {
                mox.store(false, Ordering::Relaxed);
                if !tripped {
                    eprintln!(
                        "tx: watchdog: the TX thread has been stuck for {:.1} s -- MOX dropped",
                        last_change.elapsed().as_secs_f32()
                    );
                }
                tripped = true;
            }
        }
    });
}

fn run(
    mic_buffer: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    // Radio's own mic input (Settings -> TX -- "TX audio source: Radio
    // Mic") -- see radio.rs's RadioSession::radio_mic_audio/
    // tx_audio_source doc comments. An either/or/or SOURCE SELECTION,
    // not another priority tier alongside tci_tx_audio/mic_buffer: the
    // TX_AUDIO_SOURCE_* value below picks exactly one source, and only
    // that one is consulted for the whole chunk.
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    // Set by tci.rs's `trx` command handler from that command's optional
    // signal-source argument (spec section 4.2) -- true only when a TCI
    // client explicitly names a non-"tci" source. Consulted only by the
    // Auto branch below; see radio.rs's RadioSession::tci_wants_mic doc
    // comment for the full reasoning.
    tci_wants_mic: Arc<AtomicBool>,
    tx_iq_out: Arc<Mutex<VecDeque<f32>>>,
    // Fed with the SAME generated TX IQ that goes out over the wire
    // (tx_iq_out), for a dedicated TX spectrum display -- see main.rs's
    // ConnectedState::tx_spectrum doc comment for why this exists:
    // piHPSDR/rustyHPSDR both feed their TX spectrum from the actual
    // generated IQ samples, not from whatever the receiver happens to
    // pick up over the air (which depends on antenna coupling/leakage
    // and can be weak, overloaded, or entirely absent depending on the
    // radio's T/R relay isolation -- not a reliable "am I transmitting
    // cleanly" signal at all).
    tx_spectrum_iq: Arc<Mutex<VecDeque<IqSample>>>,
    // See TxHandle::tx_audio_monitor's doc comment. Fed unconditionally
    // (cheap -- a bounded ring buffer nobody reads from just sits there
    // and gets capacity-trimmed like any other unused tap) so main.rs
    // can start/stop actually listening to it at any time without a
    // reconnect.
    tx_audio_monitor: Arc<Mutex<VecDeque<(f32, f32)>>>,
    // See TxHandle::waveform_tap's doc comment. Fed alongside
    // tx_audio_monitor, same source content, independent capacity.
    waveform_tap: Arc<Mutex<VecDeque<f32>>>,
    mox: Arc<AtomicBool>,
    params: Arc<Mutex<TxParams>>,
    // See TxHandle::follow_rx.
    rx_params: Arc<Mutex<Option<Arc<Mutex<DemodParams>>>>>,
    display: Arc<Mutex<TxDisplay>>,
    channel: i32,
    protocol: u8,
    mic_rate: i32,
    duc_rate: i32,
    // Live -- see RadioSession::puresignal_enabled's doc comment (radio.rs)
    // for the full story on why this is now an Arc<AtomicBool> read fresh
    // each chunk instead of a bool baked in for this thread's lifetime.
    puresignal_enabled: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_params: Arc<Mutex<PsParams>>,
    ps_status: Arc<Mutex<PsStatus>>,
    ps_corr_path: Option<PathBuf>,
    // See TxHandle::send_cw_text's doc comment and CwTextGen's own doc
    // comment for the full "send CW text" mechanism.
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_text_elements: Arc<Mutex<VecDeque<(bool, u32)>>>,
    cw_text_active: Arc<AtomicBool>,
    cw_text_busy: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    // See TxHandle::set_radio_monitor.
    radio_monitor: Arc<Mutex<Option<crate::spectrum::RadioAudioQueue>>>,
    // Bumped every pass of the loop below -- see TX_WATCHDOG_TIMEOUT.
    heartbeat: Arc<AtomicU64>,
    // radio.rs's TxEnd::tail_queued: set once the end of an over is in
    // tx_iq_out.
    tail_queued: Arc<AtomicBool>,
) {
    let mut processor = TxProcessor::open(channel, protocol, mic_rate, duc_rate, ps_corr_path);
    let mut cw_text_gen = CwTextGen::new(Arc::clone(&cw_text_elements), Arc::clone(&cw_text_active), Arc::clone(&cw_text_busy));
    let mut cw_iq_scratch: Vec<f32> = Vec::new();
    let mut cw_mono_scratch: Vec<f32> = Vec::new();
    let mut cw_live_gen = CwLiveGen::new();
    cw_keyer.live.rate.store(duc_rate as u32, Ordering::Relaxed);
    let duc_ratio = ((duc_rate / mic_rate).max(1)) as usize;
    let out_iq_pairs = TX_BUFFER_SIZE * duc_ratio;
    let mut chunk = vec![0.0f32; TX_BUFFER_SIZE];
    // Real-time duration of one TX_BUFFER_SIZE chunk at the mic capture
    // rate -- e.g. ~11ms for 512 samples at 48kHz. Without this, the
    // loop below has no pacing at all and spins as fast as the CPU
    // allows, draining the mic buffer far faster than cpal's real-time
    // audio callback can actually fill it -- so it finds the buffer
    // empty (silence-padded via unwrap_or(0.0)) on nearly every
    // iteration, with only an occasional real burst getting through
    // right when the loop happens to catch up to the callback. Mirrors
    // the same real-time pacing p2_tx_iq_loop already uses for its own
    // output rate.
    let chunk_interval = Duration::from_secs_f64(TX_BUFFER_SIZE as f64 / mic_rate as f64);

    // Diagnostic only -- added to help pin down reports of TX output
    // power bouncing between the expected level and 0W on a steady
    // carrier/tone. That symptom is consistent with mic_buffer running
    // dry here (each starved chunk gets silence-padded below, which for
    // SSB means real near-zero RF output, not just a display artifact)
    // -- most likely because audio.rs's MicInput hardcodes a 48kHz mono
    // capture request that isn't independently confirmed to match
    // whatever device is actually feeding it (see that module's doc
    // comment). Logged as a once-per-second summary (not per-chunk,
    // which could be ~90/s and flood stderr) so it's cheap to leave in.
    let mut starve_window_start = Instant::now();
    let mut starved_chunks_this_window: u32 = 0;
    let mut chunks_this_window: u32 = 0;
    let mut mic_ever_fed = false;

    // Second diagnostic, added after the mic-buffer one above didn't
    // reproduce anything (no underruns logged, yet power/ALC still
    // bounced): fexchange0's `error` output was being silently
    // discarded entirely. Per WDSP's iobuffs.c, fexchange0 is NOT a
    // direct passthrough -- it's a producer/consumer ring buffer
    // (r1 in / r2 out) serviced by WDSP's OWN internal worker thread,
    // completely separate from this loop's own pacing. If that
    // internal thread ever falls behind (e.g. under the kind of
    // system-wide CPU pressure WSJT-X's own decoding/waterfall
    // rendering can cause, vs. the near-idle system a bare Tune press
    // sees), fexchange0 hands back a ZERO-FILLED output buffer
    // (memset) and sets error to a nonzero value (-2 for "not enough
    // processed output ready") -- real silence inserted into the TX
    // IQ stream, invisible to the mic-buffer check above since it
    // happens entirely inside WDSP, downstream of anything this loop
    // can see. This would explain the exact reported shape: steady on
    // a continuous Tune, bouncing on real WSJT-X CQ traffic (which
    // runs alongside far more concurrent system load).
    let mut exch_error_window_start = Instant::now();
    let mut exch_errors_this_window: u32 = 0;

    // Absolute-deadline pacing, not `thread::sleep(chunk_interval)` after
    // every iteration (which this loop used until now). Same fix, same
    // reasoning, as p2_tx_iq_loop's own next_send -- see its doc comment
    // for the full explanation. This loop is the actual PRODUCER feeding
    // that one's tx_iq queue; relative sleep-based pacing here lets any
    // one iteration's jitter (WDSP processing time, mutex contention,
    // OS scheduling) push every later chunk's real production time
    // later too, rather than being corrected on the next iteration --
    // which starves that downstream queue exactly like drifting sender
    // pacing was already confirmed to spur the RF output on the
    // consumer side.
    let mut next_chunk = Instant::now();
    let mut mic_level = MicLevelMeter::new();
    let mut vox = VoxDetector::new_idle();
    let vox_lookahead = mic_rate.max(0) as usize * VOX_LOOKAHEAD_MS / 1000;
    // PureSignal: when MOX went active most recently -- None while
    // idle. See below for why this matters.
    let mut mox_active_since: Option<Instant> = None;
    // See TxHandle::set_radio_monitor: whether the last chunk was sent
    // while transmitting, to start each over on an empty queue.
    let mut monitor_mox = false;
    // When MOX last went active, for TX_RF_DELAY_MS.
    let mut keyed_since: Option<Instant> = None;
    // piHPSDR's transmitter.c documents a real ordering requirement
    // that isn't optional: "enabling should restart feedback streams
    // first, wait ~100ms, then turn PS on" -- ROOT CAUSE FIX for
    // "feedback level stays at 0" despite real, strong feedback signal
    // confirmed reaching WDSP (verified via a real-hardware test: raw
    // feedback amplitude hit 3-4 million out of a possible 8388607
    // once transmitting). An earlier version of this loop called
    // apply_ps_params's SetPSControl enable in the SAME chunk as
    // set_ps_mox(true), before any real feedback data could possibly
    // have arrived yet -- plausibly latching WDSP's internal PS state
    // machine into a stuck state it never recovers from even once real
    // feedback starts flowing moments later, since nothing here ever
    // retries the enable call once already sent (apply_ps_params is
    // edge-triggered on ps.enabled's value, not on time or on whether
    // the previous attempt actually took).
    const PS_ENABLE_SETTLE: Duration = Duration::from_millis(100);
    // The over in progress, None while idle -- see Over.
    let mut over: Option<Over> = None;

    while !stop.load(Ordering::Relaxed) {
        heartbeat.fetch_add(1, Ordering::Relaxed);
        if !mox.load(Ordering::Relaxed) {
            // The end of the over (see Over), before the queues are
            // cleared below.
            if let Some(ended) = over.take() {
                let kind = match &ended {
                    Over::Nothing => "nothing",
                    Over::Carrier(_) => "carrier",
                    Over::Voice(_) => "voice",
                };
                crate::radio::tx_end_trace(|| format!("tx: MOX dropped, over was {kind}"));
                let (p, send) = match ended {
                    Over::Nothing => (None, false),
                    Over::Carrier(p) => (Some(p), false),
                    Over::Voice(p) => (Some(p), true),
                };
                if let Some(p) = p {
                    let mut queued: Vec<f32> = Vec::new();
                    if send {
                        let source = tx_audio_source.load(Ordering::Relaxed);
                        let mut take = |q: &Mutex<VecDeque<f32>>| queued.extend(q.lock().unwrap().drain(..));
                        if source == TX_AUDIO_SOURCE_RADIO_MIC {
                            take(&radio_mic_audio);
                        } else if source == TX_AUDIO_SOURCE_LOCAL_MIC
                            || tci_wants_mic.load(Ordering::Relaxed)
                            || tci_tx_audio.lock().unwrap().is_empty()
                        {
                            take(&mic_buffer);
                        } else {
                            take(&tci_tx_audio);
                        }
                        queued.truncate(mic_rate.max(0) as usize * TXA_TAIL_MAX_QUEUED_MS / 1000);
                    }
                    let queued_blocks = queued.len().div_ceil(TX_BUFFER_SIZE);
                    queued.resize(queued_blocks * TX_BUFFER_SIZE, 0.0);
                    let silence = [0.0f32; TX_BUFFER_SIZE];
                    let (mut silent, mut quiet) = (0usize, 0usize);
                    // Blocks with a fexchange0 error don't count as quiet;
                    // this caps them. (bfo is 1, so fexchange0 waits for
                    // WDSP's output and there shouldn't be any.)
                    let mut tries = 0usize;
                    for k in 0.. {
                        let block: &[f32] = if k < queued_blocks {
                            &queued[k * TX_BUFFER_SIZE..(k + 1) * TX_BUFFER_SIZE]
                        } else {
                            if silent >= TXA_TAIL_MAX_SILENT
                                || (silent >= TXA_TAIL_MIN_SILENT && quiet >= 2)
                                || tries >= TXA_TAIL_MAX_SILENT * 2
                            {
                                break;
                            }
                            &silence
                        };
                        // Tune and Two Tone off: their generator never goes
                        // quiet, so the chain ran out to the limit every time.
                        // Off, it empties like a voice over (whose own
                        // tune/two_tone are off anyway).
                        let (iq, error) = processor.process(
                            block,
                            p.mode,
                            p.mic_gain,
                            p.width_hz,
                            p.low_cut_hz,
                            p.filter,
                            false,
                            false,
                            p.eq,
                            p.compressor_enabled,
                            p.compressor_gain_db,
                            p.cessb_enabled,
                        );
                        if k >= queued_blocks {
                            tries += 1;
                            if error == 0 {
                                silent += 1;
                                let peak = iq.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                                quiet = if peak < TXA_TAIL_QUIET_PEAK { quiet + 1 } else { 0 };
                            }
                        }
                        if send {
                            let mut out = tx_iq_out.lock().unwrap();
                            for v in iq {
                                if out.len() >= TX_IQ_BUFFER_CAPACITY {
                                    out.pop_front();
                                }
                                out.push_back(v);
                            }
                        }
                    }
                }
                crate::radio::tx_end_trace(|| format!("tx: tail done ({kind})"));
                tail_queued.store(true, Ordering::Relaxed);
            }
            // The Mic level meter and VOX while receiving: the audio that
            // would be sent, from the source the transmit code below
            // would choose, before it's dropped.
            let vox_on;
            {
                let peak = match tx_audio_source.load(Ordering::Relaxed) {
                    TX_AUDIO_SOURCE_RADIO_MIC => peak_of(radio_mic_audio.lock().unwrap().iter()),
                    TX_AUDIO_SOURCE_LOCAL_MIC => peak_of(mic_buffer.lock().unwrap().iter()),
                    _ => {
                        let tci = tci_tx_audio.lock().unwrap();
                        if !tci_wants_mic.load(Ordering::Relaxed) && !tci.is_empty() {
                            peak_of(tci.iter())
                        } else {
                            drop(tci);
                            peak_of(mic_buffer.lock().unwrap().iter())
                        }
                    }
                };
                let p = *params.lock().unwrap();
                let db = mic_level.update(peak, p.mic_gain);
                let keyed = vox.update(&p, peak_db(peak, p.mic_gain), crate::audio::take_speaker_peak(), false);
                let mut d = display.lock().unwrap();
                d.mic_level_db = db;
                d.vox_keyed = keyed;
                vox_on = p.vox_enabled;
            }
            // Not transmitting -- drop any mic/TCI audio that
            // accumulated while idle so the next PTT doesn't start by
            // replaying a backlog of stale audio, and don't burn CPU
            // running the TXA chain on nothing. With VOX on, the newest
            // VOX_LOOKAHEAD_MS of it is kept instead: when VOX keys,
            // that's the start of the word that keyed it.
            let keep = if vox_on { vox_lookahead } else { 0 };
            keep_newest(&mut mic_buffer.lock().unwrap(), keep);
            keep_newest(&mut tci_tx_audio.lock().unwrap(), keep);
            keep_newest(&mut radio_mic_audio.lock().unwrap(), keep);
            // BUG FIX (2026-09-17, real report): main.rs's
            // SpectrumHandle::clear_display already clears tx_spectrum's
            // own IQ input queue on a fresh PTT, but that's a UI-thread
            // detection racing THIS thread's own production of new
            // content -- clearing it here too, right where this thread
            // itself notices MOX went idle (the same place/reasoning as
            // the mic/TCI clears above), is authoritative: nothing from
            // the transmission that just ended can possibly still be
            // sitting in this queue by the time the next PTT's first
            // real chunk gets pushed, no matter how the two threads'
            // timing lines up. Confirmed real: a WSJT-X Tune immediately
            // followed by hpsdr-rs's own Tune (different frequency
            // within the filter) briefly showed the PREVIOUS (WSJT-X)
            // signal on the new Tune's spectrum before the new one
            // appeared, even after the UI-side clear_display fix.
            tx_spectrum_iq.lock().unwrap().clear();
            if puresignal_enabled.load(Ordering::Relaxed) {
                // Same reasoning as the mic/TCI clears above -- a
                // feedback backlog from before this idle period is
                // stale by the time the next PTT starts.
                ps_rx_feedback_iq.lock().unwrap().clear();
                ps_tx_feedback_iq.lock().unwrap().clear();
                processor.set_ps_mox(false);
            }
            // Same reasoning -- if MOX dropped for some OTHER reason
            // while a CW-text send was mid-flight (e.g. an external
            // PTT toggle, a disconnect), never let it silently resume
            // later against an unrelated transmission. See CwTextGen's
            // own doc comment on `active`/`busy` ownership.
            if cw_text_active.load(Ordering::Relaxed) || cw_text_gen.is_active() {
                cw_text_active.store(false, Ordering::Relaxed);
                cw_text_elements.lock().unwrap().clear();
                cw_text_gen = CwTextGen::new(Arc::clone(&cw_text_elements), Arc::clone(&cw_text_active), Arc::clone(&cw_text_busy));
                cw_text_busy.store(false, Ordering::Relaxed);
            }
            // And live keying: nothing left to play once MOX is off.
            if cw_live_gen.is_active(&cw_keyer.live) {
                cw_keyer.live.events.lock().unwrap().clear();
                cw_live_gen = CwLiveGen::new();
            }
            mox_active_since = None;
            keyed_since = None;
            thread::sleep(Duration::from_millis(20));
            // Resync so the first chunk after PTT is produced against a
            // fresh schedule, not delayed by however long MOX was off --
            // same reasoning as p2_tx_iq_loop's own resync here.
            next_chunk = Instant::now();
            continue;
        }
        if over.is_none() {
            tail_queued.store(false, Ordering::Relaxed);
            over = Some(Over::Nothing);
        }
        // TX delay (see TX_RF_DELAY_MS): the radio is keyed (its MOX
        // bit, relays and PTT output, and a serial port's PTT out, all
        // follow `mox` at once), but sends silence until the delay has
        // passed. Nothing is consumed meanwhile -- mic/TCI audio waits
        // in its queue and CW elements aren't started -- so the
        // transmission is delayed, not cut short.
        let keyed_at = *keyed_since.get_or_insert_with(Instant::now);
        let rf_delay = Duration::from_millis(TX_RF_DELAY_MS.load(Ordering::Relaxed) as u64);
        if keyed_at.elapsed() < rf_delay {
            {
                let mut out = tx_iq_out.lock().unwrap();
                for _ in 0..out_iq_pairs * 2 {
                    if out.len() >= TX_IQ_BUFFER_CAPACITY {
                        out.pop_front();
                    }
                    out.push_back(0.0);
                }
            }
            crate::radio::pace_tx(&mut next_chunk, chunk_interval);
            continue;
        }
        let cw_live_now = !cw_text_gen.is_active() && cw_live_gen.is_active(&cw_keyer.live);
        if cw_text_gen.is_active() || cw_live_now {
            over = Some(Over::Nothing);
            // See CwTextGen's own doc comment -- bypasses source
            // selection and WDSP entirely; a plain shaped on-frequency
            // carrier, not something fexchange0's SSB-modulation chain
            // can produce.
            let sidetone_freq_hz = cw_keyer.sidetone_freq_hz.load(Ordering::Relaxed) as f32;
            // Same 0-255 full-byte range reused as a 0.0-1.0 amplitude
            // scalar as audio.rs's CwSidetone -- the Sidetone Level
            // slider governs this monitor tone too.
            let sidetone_volume = (cw_keyer.sidetone_volume.load(Ordering::Relaxed).min(127) as f32) / 127.0;
            if cw_live_now {
                cw_live_gen.fill(
                    &cw_keyer.live,
                    out_iq_pairs,
                    duc_rate as u32,
                    sidetone_freq_hz,
                    sidetone_volume,
                    &mut cw_iq_scratch,
                    &mut cw_mono_scratch,
                );
            } else {
                cw_text_gen.fill(out_iq_pairs, duc_rate as u32, sidetone_freq_hz, sidetone_volume, &mut cw_iq_scratch, &mut cw_mono_scratch);
            }

            {
                let mut spec = tx_spectrum_iq.lock().unwrap();
                for pair in cw_iq_scratch.chunks_exact(2) {
                    if spec.len() >= TX_SPECTRUM_IQ_CAPACITY {
                        spec.pop_front();
                    }
                    spec.push_back(IqSample { i: (pair[0] * PS_IQ_NORM) as i32, q: (pair[1] * PS_IQ_NORM) as i32 });
                }
            }
            {
                let mut out = tx_iq_out.lock().unwrap();
                for &v in &cw_iq_scratch {
                    if out.len() >= TX_IQ_BUFFER_CAPACITY {
                        out.pop_front();
                    }
                    out.push_back(v);
                }
            }
            {
                let volume = params.lock().unwrap().monitor_volume;
                let mut mon = tx_audio_monitor.lock().unwrap();
                let mut wave = waveform_tap.lock().unwrap();
                for &sample in &cw_mono_scratch {
                    if mon.len() >= TX_AUDIO_MONITOR_CAPACITY {
                        mon.pop_front();
                    }
                    mon.push_back((sample * volume, sample * volume));
                    if wave.len() >= WAVEFORM_TAP_CAPACITY {
                        wave.pop_front();
                    }
                    wave.push_back(sample);
                }
            }
            // No mic audio goes out in CW.
            {
                let mut d = display.lock().unwrap();
                d.mic_level_db = mic_level.update(0.0, 1.0);
                d.vox_keyed = vox.update(&params.lock().unwrap(), MIC_LEVEL_FLOOR_DB, crate::audio::take_speaker_peak(), true);
            }

            crate::radio::pace_tx(&mut next_chunk, chunk_interval);
            continue;
        }
        if puresignal_enabled.load(Ordering::Relaxed) {
            // set_ps_mox(true) is what (re)starts feedback streaming --
            // send it as soon as MOX goes active, same as before. Only
            // apply_ps_params (which can turn PS ON) waits for the
            // settle delay above.
            processor.set_ps_mox(true);
            let settled_since = *mox_active_since.get_or_insert_with(Instant::now);
            if settled_since.elapsed() >= PS_ENABLE_SETTLE {
                processor.apply_ps_params(&ps_params.lock().unwrap());
            }
        }

        let selected_source = tx_audio_source.load(Ordering::Relaxed);
        if selected_source == TX_AUDIO_SOURCE_RADIO_MIC {
            // Explicit source selection (Settings -> TX) -- bypasses
            // TCI/local mic entirely while selected, rather than adding
            // an implicit-priority tier alongside them. See radio.rs's
            // RadioSession::tx_audio_source doc comment.
            let mut buf = radio_mic_audio.lock().unwrap();
            if buf.len() < TX_BUFFER_SIZE {
                starved_chunks_this_window += 1;
            }
            for slot in chunk.iter_mut() {
                *slot = buf.pop_front().unwrap_or(0.0); // silence on underrun, not silence on stall
            }
        } else if selected_source == TX_AUDIO_SOURCE_LOCAL_MIC {
            // Explicit source selection -- bypasses tci_tx_audio
            // ENTIRELY, unlike Auto's fallback below (which only
            // switches to mic_buffer on a TCI underrun/no-client).
            // Added specifically for a confirmed real bug in WSJT-X's
            // own TCI audio generation (TCITransceiver.cpp's tx_fifo
            // ring buffer resends stale content on roughly 1-in-8
            // messages -- confirmed via source, and by ear: a real
            // side-by-side recording of the SAME transmission was
            // clean via local mic/pipewire, audibly rough via TCI) --
            // this lets a TCI client keep driving frequency/mode/PTT
            // while using local mic input (e.g. the TCI client's own
            // audio output looped back via pipewire) for TX audio
            // instead of its broken TCI audio path.
            let mut buf = mic_buffer.lock().unwrap();
            if buf.len() < TX_BUFFER_SIZE {
                starved_chunks_this_window += 1;
            }
            for slot in chunk.iter_mut() {
                *slot = buf.pop_front().unwrap_or(0.0); // silence on underrun, not silence on stall
            }
        } else {
            // Auto (default): TCI-sourced audio takes priority over the
            // local mic --
            // see radio.rs's tci_tx_audio doc comment for why this is
            // a separate queue rather than both sources feeding
            // mic_buffer directly (would interleave/garble if both
            // were ever active at once). No TCI client sending audio
            // at all -> this queue stays completely empty -> falls
            // through to mic_buffer exactly as before, zero behavior
            // change for local-mic operation.
            //
            // BUG FIX: this used to require a FULL chunk's worth
            // (tci_buf.len() >= TX_BUFFER_SIZE) before touching this
            // queue at all, falling through to mic_buffer on ANY
            // shortfall -- indistinguishable from "no TCI client at
            // all" only when a TCI client's real content is well
            // ahead of consumption. A real report of WSJT-X's TX
            // audio producing a wide/noisy TX spectrum persisted
            // through ruling out audio-content corruption, gain/level,
            // and PTT-triggering (an A/B test with TX audio source
            // switched to the radio's own mic, still PTT'd via TCI,
            // came out clean) -- pointing at this fallback itself:
            // WSJT-X's real content has frequent natural gaps (its own
            // TxChrono/ring-buffer pacing isn't perfectly smooth), so
            // ordinary mid-stream shortfalls here were silently
            // pulling from mic_buffer instead -- i.e. splicing in
            // whatever the PC's live local mic is picking up (room
            // noise, breathing, anything), unrelated in timing/level/
            // phase to the TCI content, on top of an active TCI
            // session. That's a highly plausible source of broadband
            // splatter that none of the TCI-audio-focused fixes above
            // could have touched. Emptiness (not fullness) is now the
            // "is a TCI client actually active" signal -- a non-empty
            // but short queue drains what it has and silence-pads the
            // rest, same "silence on underrun, not silence on stall"
            // policy the radio-mic branch above already uses.
            // Spec section 4.2 (TRX command): a client can explicitly
            // name a non-TCI signal source (mic1/mic2/micPC/ecoder2) for
            // this transmission -- when it does, tci_tx_audio is skipped
            // even if it currently has content, same as if no TCI client
            // were sending audio at all. See tci_wants_mic's doc comment
            // above for why an absent/​"tci" source does NOT flip this
            // the other way.
            let mut tci_buf = tci_tx_audio.lock().unwrap();
            if !tci_wants_mic.load(Ordering::Relaxed) && !tci_buf.is_empty() {
                if tci_buf.len() < TX_BUFFER_SIZE {
                    starved_chunks_this_window += 1;
                }
                for slot in chunk.iter_mut() {
                    *slot = tci_buf.pop_front().unwrap_or(0.0);
                }
            } else {
                drop(tci_buf);
                let mut buf = mic_buffer.lock().unwrap();
                // No local mic at all (no input device, e.g. a Raspberry
                // Pi with no USB sound card -- see main.rs's
                // ConnectedState::mic_input) isn't an underrun.
                mic_ever_fed |= !buf.is_empty();
                if mic_ever_fed && buf.len() < TX_BUFFER_SIZE {
                    starved_chunks_this_window += 1;
                }
                for slot in chunk.iter_mut() {
                    *slot = buf.pop_front().unwrap_or(0.0); // silence on underrun, not silence on stall
                }
            }
        }
        let (mic_level_db, vox_keyed) = {
            let p = *params.lock().unwrap();
            let peak = peak_of(chunk.iter());
            (
                mic_level.update(peak, p.mic_gain),
                vox.update(&p, peak_db(peak, p.mic_gain), crate::audio::take_speaker_peak(), true),
            )
        };
        // TX audio monitor tap -- the exact content about to be fed to
        // WDSP's fexchange0 (post source-selection, pre-processing), so
        // listening to this queue reveals whether a problem is already
        // present in the source audio or introduced downstream. See
        // TxHandle::tx_audio_monitor's doc comment.
        {
            let volume = params.lock().unwrap().monitor_volume;
            let mut mon = tx_audio_monitor.lock().unwrap();
            let mut wave = waveform_tap.lock().unwrap();
            for &sample in chunk.iter() {
                if mon.len() >= TX_AUDIO_MONITOR_CAPACITY {
                    mon.pop_front();
                }
                // AudioOutput (audio.rs) now always plays real (L, R)
                // pairs -- this monitor tap is intentionally mono
                // content (no binaural concept on TX), so duplicate to
                // both channels, same as this project's own RX audio
                // used to do before it gained real binaural support.
                mon.push_back((sample * volume, sample * volume));
                if wave.len() >= WAVEFORM_TAP_CAPACITY {
                    wave.pop_front();
                }
                wave.push_back(sample);
            }
            // See TxHandle::set_radio_monitor.
            let mox_now = mox.load(Ordering::Relaxed);
            if mox_now {
                // The radio's mic packets feed it themselves, sooner
                // (radio::RadioMicMonitor). Asked BEFORE the queue is
                // locked: p2_parse_mic_packet locks RADIO_MIC_MONITOR and
                // then the queue, so asking with the queue held deadlocked
                // the TX thread, the mic thread and the UI (REAL REPORT,
                // G2 g2-test-7: frozen mid-over, TX IQ all underruns).
                let from_radio_mic = selected_source == TX_AUDIO_SOURCE_RADIO_MIC
                    && crate::radio::radio_mic_monitor_active();
                if let Some(queue) = radio_monitor.lock().unwrap().as_ref() {
                    let mut q = queue.lock().unwrap();
                    // Received audio still queued from before the over
                    // would only delay the monitor behind it.
                    if !monitor_mox {
                        q.clear();
                    }
                    for &sample in chunk.iter().filter(|_| !from_radio_mic) {
                        if q.len() >= RADIO_MONITOR_CAPACITY {
                            q.pop_front();
                        }
                        q.push_back((sample * volume, sample * volume));
                    }
                }
            }
            monitor_mox = mox_now;
        }
        chunks_this_window += 1;
        if starve_window_start.elapsed() >= Duration::from_secs(1) {
            if starved_chunks_this_window > 0 {
                eprintln!(
                    "tx: mic buffer underrun on {starved_chunks_this_window}/{chunks_this_window} \
                     chunks in the last second -- real silence (0W on SSB) went out during those; \
                     see audio.rs's MicInput doc comment if this is frequent"
                );
            }
            starve_window_start = Instant::now();
            starved_chunks_this_window = 0;
            chunks_this_window = 0;
        }

        let mut p = *params.lock().unwrap();
        // The main receiver's mode and filter width, as they are now --
        // see TxHandle::follow_rx.
        if let Some(rx) = rx_params.lock().unwrap().as_ref() {
            let rx = rx.lock().unwrap();
            p.mode = rx.mode;
            p.width_hz = rx.width_hz;
            p.low_cut_hz = rx.low_cut_hz;
        }
        processor.set_ctcss(p.ctcss_hz);
        processor.set_fm_deviation(p.fm_deviation_hz);
        processor.set_tune_on_dial(p.tune_on_dial);
        over = Some(if p.tune || p.two_tone {
            Over::Carrier(p)
        } else if matches!(p.mode, Mode::Cwl | Mode::Cwu) {
            Over::Nothing
        } else {
            Over::Voice(p)
        });
        let (iq, exch_error) =
            processor.process(
                &chunk,
                p.mode,
                p.mic_gain,
                p.width_hz,
                p.low_cut_hz,
                p.filter,
                p.tune,
                p.two_tone,
                p.eq,
                p.compressor_enabled,
                p.compressor_gain_db,
                p.cessb_enabled,
            );

        if exch_error != 0 {
            exch_errors_this_window += 1;
        }
        if exch_error_window_start.elapsed() >= Duration::from_secs(1) {
            if exch_errors_this_window > 0 {
                eprintln!(
                    "tx: fexchange0 returned a nonzero error on {exch_errors_this_window} chunks \
                     in the last second -- WDSP's own internal TXA worker thread fell behind and \
                     substituted real silence into the TX IQ output (see tx.rs's run() comment)"
                );
            }
            exch_error_window_start = Instant::now();
            exch_errors_this_window = 0;
        }

        if puresignal_enabled.load(Ordering::Relaxed) {
            // Pairs, not raw floats -- iq is interleaved I,Q,I,Q,...
            let pairs_needed = iq.len() / 2;
            if let Some((itx, qtx, irx, qrx)) =
                drain_ps_feedback(&ps_tx_feedback_iq, &ps_rx_feedback_iq, pairs_needed)
            {
                processor.feed_ps(&itx, &qtx, &irx, &qrx);
            }
            // else: feedback hasn't caught up yet (real network latency
            // behind this chunk's TX audio, most likely right after
            // PTT) -- skip this chunk's PS feed rather than stall the
            // real-time audio loop waiting for it.

            // Read back regardless of whether this chunk's feed
            // succeeded above -- reflects WDSP's own ongoing internal
            // state, not just this one call. Settings -> PureSignal
            // reads this live (feedback level, Correcting, measured
            // peak TX) -- no separate console diagnostic needed on top
            // of that UI.
            *ps_status.lock().unwrap() = processor.read_ps_status();
        }

        {
            let mut spec = tx_spectrum_iq.lock().unwrap();
            for pair in iq.chunks_exact(2) {
                if spec.len() >= TX_SPECTRUM_IQ_CAPACITY {
                    spec.pop_front();
                }
                spec.push_back(IqSample {
                    i: (pair[0] * PS_IQ_NORM) as i32,
                    q: (pair[1] * PS_IQ_NORM) as i32,
                });
            }
        }

        {
            let mut out = tx_iq_out.lock().unwrap();
            for v in iq {
                if out.len() >= TX_IQ_BUFFER_CAPACITY {
                    out.pop_front();
                }
                out.push_back(v);
            }
        }

        let mic_pk = processor.meter(wdsp::txaMeterType_TXA_MIC_PK);
        let alc_av = processor.meter(wdsp::txaMeterType_TXA_ALC_AV);
        *display.lock().unwrap() = TxDisplay { mic_pk, alc_av, mic_level_db, vox_keyed };

        crate::radio::pace_tx(&mut next_chunk, chunk_interval);
    }
}

/// The most TX monitor audio queued for the radio (0.3 s at 48 kHz, as
/// radio.rs's RX_AUDIO_TO_RADIO_CAPACITY).
const RADIO_MONITOR_CAPACITY: usize = 14_400;

/// Owns the background TXA thread. `tx_iq_out` is shared with whichever
/// radio.rs sender loop(s) are streaming TX IQ to the radio -- owned by
/// RadioSession, passed in here rather than created internally, same
/// pattern as SpectrumHandle::start's iq_buffer parameter.
pub struct TxHandle {
    pub display: Arc<Mutex<TxDisplay>>,
    /// PureSignal live status (feedback level, correcting, measured
    /// peak) -- see PsStatus's field docs. Only meaningful when this
    /// session was connected with PureSignal's feedback plumbing
    /// active; otherwise stays at its Default (all zero/false).
    pub ps_status: Arc<Mutex<PsStatus>>,
    /// TX audio monitor tap -- the exact audio about to be fed to
    /// WDSP's fexchange0 (post source-selection between mic/TCI/radio-
    /// mic, pre-processing), continuously filled whenever transmitting
    /// regardless of whether anything is reading from it. Added as a
    /// diagnostic while chasing a real report of TCI-sourced TX audio
    /// producing splatter/no-decode: play this back locally (e.g.
    /// `AudioOutput::start(tx_handle.tx_audio_monitor.clone())`) to
    /// hear exactly what's reaching WDSP, which distinguishes "already
    /// wrong in the source audio" from "introduced downstream in
    /// hpsdr-rs's own processing".
    pub tx_audio_monitor: Arc<Mutex<VecDeque<(f32, f32)>>>,
    /// Same content as tx_audio_monitor above, fed at the same point --
    /// but a separate, independently-capacitied tap (see main.rs's
    /// draw_audio_waveform, WAVEFORM_TAP_CAPACITY's doc comment) so
    /// giving the waveform display a longer window doesn't also inflate
    /// tx_audio_monitor's real listen-through-speakers latency.
    pub waveform_tap: Arc<Mutex<VecDeque<f32>>>,
    /// Live -- see RadioSession::puresignal_enabled's doc comment
    /// (radio.rs) for the full story. Mirrors that same flag on the TX
    /// side: WDSP's PS engine is always created (TxProcessor::open, see
    /// its own doc comment), this just controls whether run()'s per-chunk
    /// loop actually drives it (SetPSMox/SetPSControl/feed_ps) or leaves
    /// it idle. Set via TxHandle::set_puresignal_enabled -- normally in
    /// lockstep with RadioSession::set_puresignal_enabled (main.rs's PS
    /// checkbox calls both).
    puresignal_enabled: Arc<AtomicBool>,
    params: Arc<Mutex<TxParams>>,
    /// See follow_rx.
    rx_params: Arc<Mutex<Option<Arc<Mutex<DemodParams>>>>>,
    ps_params: Arc<Mutex<PsParams>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// "Send CW text" (Settings -> CW's 5 message slots) -- see
    /// send_cw_text's own doc comment for the full mechanism.
    cw_text_elements: Arc<Mutex<VecDeque<(bool, u32)>>>,
    cw_text_active: Arc<AtomicBool>,
    cw_text_busy: Arc<AtomicBool>,
    /// Needed by send_cw_text to encode text at the right sample rate
    /// (matches whatever this instance's own `run()` thread was opened
    /// with -- see TxHandle::start's own doc comment on `duc_rate`).
    duc_rate: i32,
    /// See set_radio_monitor.
    radio_monitor: Arc<Mutex<Option<crate::spectrum::RadioAudioQueue>>>,
}

impl TxHandle {
    /// `channel` is the WDSP channel id to open the TXA chain on --
    /// see the module note above TxProcessor::open on why this is a
    /// caller-supplied parameter (derived from the actual RX channel
    /// count) rather than a hardcoded constant. `protocol` (1 or 2)
    /// determines the internal TXA DSP rate (confirmed against the
    /// reference: 96000 for P2, 48000 for P1) and the CFIR filter
    /// setting. `mic_rate` is MicInput's capture rate (audio.rs's
    /// INPUT_SAMPLE_RATE). `duc_rate` is the rate TX IQ should be
    /// produced at -- 192000 for Protocol 2 (matches radio.rs's DUC
    /// packet stub), or the session's current RX sample rate for
    /// Protocol 1 (which has one shared ADC/DAC clock, no separate DUC
    /// concept).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        mic_buffer: Arc<Mutex<VecDeque<f32>>>,
        tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
        // See run()'s doc comment on the parameters of the same name.
        radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
        tx_audio_source: Arc<AtomicU8>,
        // See run()'s doc comment on the parameter of the same name.
        tci_wants_mic: Arc<AtomicBool>,
        tx_iq_out: Arc<Mutex<VecDeque<f32>>>,
        // See run()'s doc comment on the parameter of the same name.
        tx_spectrum_iq: Arc<Mutex<VecDeque<IqSample>>>,
        mox: Arc<AtomicBool>,
        channel: i32,
        protocol: u8,
        mic_rate: i32,
        duc_rate: i32,
        puresignal_enabled: bool,
        ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
        ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
        // Fixed per-radio correction-table file (config::ps_corr_path) --
        // see save_ps_corr/restore_ps_corr's doc comments. Passed
        // unconditionally (not just when puresignal_enabled) since it's
        // harmless to have set even when unused; nothing reads it unless
        // save_ps_corr/restore_ps_corr are actually called.
        ps_corr_path: Option<PathBuf>,
        // See TxHandle::send_cw_text's doc comment.
        cw_keyer: Arc<CwKeyerAtomics>,
        // radio.rs's TxEnd::tail_queued -- see run().
        tail_queued: Arc<AtomicBool>,
    ) -> Self {
        let display = Arc::new(Mutex::new(TxDisplay::default()));
        let params = Arc::new(Mutex::new(TxParams::default()));
        let rx_params = Arc::new(Mutex::new(None));
        let ps_params = Arc::new(Mutex::new(PsParams::default()));
        let ps_status = Arc::new(Mutex::new(PsStatus::default()));
        let tx_audio_monitor = Arc::new(Mutex::new(VecDeque::with_capacity(TX_AUDIO_MONITOR_CAPACITY)));
        let waveform_tap = Arc::new(Mutex::new(VecDeque::with_capacity(WAVEFORM_TAP_CAPACITY)));
        // Live -- see TxHandle::puresignal_enabled's doc comment.
        let puresignal_enabled = Arc::new(AtomicBool::new(puresignal_enabled));
        let stop = Arc::new(AtomicBool::new(false));
        let cw_text_elements = Arc::new(Mutex::new(VecDeque::new()));
        let cw_text_active = Arc::new(AtomicBool::new(false));
        let cw_text_busy = Arc::new(AtomicBool::new(false));
        let radio_monitor = Arc::new(Mutex::new(None));
        let heartbeat = Arc::new(AtomicU64::new(0));

        // See spawn_tx_watchdog.
        spawn_tx_watchdog(Arc::clone(&heartbeat), Arc::clone(&mox), Arc::clone(&stop), TX_WATCHDOG_TIMEOUT);

        let thread = {
            let heartbeat = Arc::clone(&heartbeat);
            let radio_monitor = Arc::clone(&radio_monitor);
            let display = Arc::clone(&display);
            let params = Arc::clone(&params);
            let rx_params = Arc::clone(&rx_params);
            let ps_params = Arc::clone(&ps_params);
            let ps_status = Arc::clone(&ps_status);
            let tx_audio_monitor = Arc::clone(&tx_audio_monitor);
            let waveform_tap = Arc::clone(&waveform_tap);
            let puresignal_enabled = Arc::clone(&puresignal_enabled);
            let stop = Arc::clone(&stop);
            let cw_text_elements = Arc::clone(&cw_text_elements);
            let cw_text_active = Arc::clone(&cw_text_active);
            let cw_text_busy = Arc::clone(&cw_text_busy);
            thread::spawn(move || {
                run(
                    mic_buffer, tci_tx_audio, radio_mic_audio, tx_audio_source, tci_wants_mic,
                    tx_iq_out, tx_spectrum_iq, tx_audio_monitor, waveform_tap, mox, params, rx_params, display, channel,
                    protocol, mic_rate, duc_rate, puresignal_enabled, ps_rx_feedback_iq, ps_tx_feedback_iq,
                    ps_params, ps_status, ps_corr_path, cw_keyer, cw_text_elements, cw_text_active, cw_text_busy, stop,
                    radio_monitor, heartbeat, tail_queued,
                )
            })
        };

        Self {
            display,
            ps_status,
            tx_audio_monitor,
            waveform_tap,
            puresignal_enabled,
            params,
            rx_params,
            ps_params,
            stop,
            thread: Some(thread),
            cw_text_elements,
            cw_text_active,
            cw_text_busy,
            duc_rate,
            radio_monitor,
        }
    }

    /// Where the TX audio monitor also goes while transmitting: the
    /// radio's own audio output (RadioSession::rx_audio_to_radio), when
    /// Monitor TX Audio and "Send RX audio to radio" are both on. The
    /// receiver stops feeding that queue during MOX, so without this the
    /// radio's headphones are silent -- a real report from an ANAN G2 run
    /// from its own Pi, whose own audio output isn't connected. None to
    /// stop.
    pub fn set_radio_monitor(&self, queue: Option<crate::spectrum::RadioAudioQueue>) {
        let mut slot = self.radio_monitor.lock().unwrap();
        if slot.as_ref().map(Arc::as_ptr) != queue.as_ref().map(Arc::as_ptr) {
            *slot = queue;
        }
    }

    /// Encodes `text` as Morse at `speed_wpm`/`weight` (pass
    /// RadioSession::cw_keyer's own current values -- "Send at the
    /// speed defined in the CW tab", per the original request) and
    /// starts sending it as an actual, real-time-generated CW carrier
    /// -- see CwTextGen's own doc comment for how. The CALLER (main.rs)
    /// is responsible for asserting session.mox (this has no PTT
    /// concept of its own, same as Tune/Two-Tone) and for keeping the
    /// radio's OWN mode selector on CWL/CWU throughout -- this doesn't
    /// touch WDSP/TxParams::mode at all, so it works regardless of
    /// which mode string happens to be selected, but generating a CW
    /// carrier while some OTHER mode's filter/BFO is dialed in on the
    /// operator's own dial would be confusing/wrong, hence main.rs's
    /// own "only enabled while CWL/CWU is already selected" gate.
    ///
    /// Overwrites any previously loaded (but not yet fully sent)
    /// message outright -- the caller's own UI is expected to disable
    /// this control while cw_text_busy() is true, so this should only
    /// ever be reached with nothing in flight.
    pub fn send_cw_text(&self, text: &str, speed_wpm: u32, weight: u32) {
        let elements = crate::cw_encoder::text_to_elements(text, speed_wpm, weight, self.duc_rate as u32);
        *self.cw_text_elements.lock().unwrap() = elements.into_iter().collect();
        // busy before active -- see CwTextGen's own doc comment on why
        // this generator's background thread only ever reads `active`
        // once `elements` is fully loaded, but the UI-visible `busy`
        // flag should already reflect "sending" for THIS call's caller
        // immediately, not only once that thread next wakes up.
        self.cw_text_busy.store(true, Ordering::Relaxed);
        self.cw_text_active.store(true, Ordering::Relaxed);
    }

    /// APPENDS `text` to whatever's already queued/sending, instead of
    /// replacing it -- for CAT's Kenwood-style `KY` command and
    /// rigctl's `send_morse`, both of which let an external program
    /// (a logger, a contest program) feed a message piece by piece
    /// (Kenwood's own KY buffer is a fixed-width field, so a message
    /// longer than that limit arrives as several successive KY1
    /// commands) rather than as one complete string the way the main
    /// window's own Send button provides it. Starts sending
    /// immediately if nothing was already in flight (same busy/active
    /// sequencing as send_cw_text); otherwise just grows the queue --
    /// the generator keeps draining it with no gap, so a message fed
    /// in promptly-arriving chunks sounds identical to one sent whole.
    ///
    /// NOT continuation-aware across chunk boundaries: each chunk is
    /// encoded independently via cw_encoder::text_to_elements, so if a
    /// message happens to be split exactly mid-word (only possible for
    /// messages longer than one chunk), the boundary gets treated as a
    /// word gap even if the two chunks were really one continuous
    /// word. Deliberately not solved here -- real messages sent this
    /// way are typically short callsigns/exchanges well under a single
    /// chunk's limit, and the fix would need passing hidden state
    /// between calls for a rare edge case.
    pub fn queue_cw_text(&self, text: &str, speed_wpm: u32, weight: u32) {
        let elements = crate::cw_encoder::text_to_elements(text, speed_wpm, weight, self.duc_rate as u32);
        let was_busy = self.cw_text_busy.load(Ordering::Relaxed);
        self.cw_text_elements.lock().unwrap().extend(elements);
        if !was_busy {
            self.cw_text_busy.store(true, Ordering::Relaxed);
            self.cw_text_active.store(true, Ordering::Relaxed);
        }
    }

    /// Stops a "send CW text" in progress -- see CwTextGen's own doc
    /// comment for the ramp-down/cleanup this triggers. A no-op if
    /// nothing is currently sending. Does NOT drop session.mox --
    /// same division of responsibility as send_cw_text, the caller
    /// owns PTT.
    pub fn stop_cw_text(&self) {
        self.cw_text_active.store(false, Ordering::Relaxed);
    }

    /// True from the moment send_cw_text is called until sending
    /// actually stops (message fully sent, or stop_cw_text's ramp-down
    /// finished) -- poll this once per frame to know when to drop
    /// session.mox and update the Send/Stop button back to its idle
    /// state.
    pub fn cw_text_busy(&self) -> bool {
        self.cw_text_busy.load(Ordering::Relaxed)
    }

    pub fn set_mode(&self, mode: Mode) {
        self.params.lock().unwrap().mode = mode;
    }

    /// Transmit in the main receiver's mode and with its filter width, as
    /// they are when each block goes out: `rx` is its DemodParams
    /// (SpectrumHandle::demod_params_handle), set again whenever that
    /// receiver is replaced (a sample-rate change). set_mode/set_width_hz
    /// are then overridden.
    ///
    /// REAL REPORT 2026-11-30: a mode or filter change from TCI, CAT or
    /// MIDI changed the receiver only. Those write the receiver's
    /// DemodParams directly from their own threads, and only the main
    /// window's own controls also called set_mode/set_width_hz.
    pub fn follow_rx(&self, rx: Arc<Mutex<DemodParams>>) {
        *self.rx_params.lock().unwrap() = Some(rx);
    }

    pub fn set_mic_gain(&self, gain: f32) {
        self.params.lock().unwrap().mic_gain = gain.max(0.0);
    }

    /// VOX on or off, its threshold (dBFS, after Mic Gain) and hang time
    /// (ms) -- see VoxDetector.
    pub fn set_vox(&self, enabled: bool, threshold_db: f32, hang_ms: u32) {
        let mut p = self.params.lock().unwrap();
        p.vox_enabled = enabled;
        p.vox_threshold_db = threshold_db.clamp(VOX_THRESHOLD_RANGE_DB.0, VOX_THRESHOLD_RANGE_DB.1);
        p.vox_hang_ms = hang_ms.clamp(VOX_HANG_RANGE_MS.0, VOX_HANG_RANGE_MS.1);
    }

    /// Anti-VOX on or off, and its gain (dB) -- see VoxDetector.
    pub fn set_antivox(&self, enabled: bool, gain_db: f32) {
        let mut p = self.params.lock().unwrap();
        p.antivox_enabled = enabled;
        p.antivox_gain_db = gain_db.clamp(ANTIVOX_GAIN_RANGE_DB.0, ANTIVOX_GAIN_RANGE_DB.1);
    }

    /// VOX's unkey guard, ms -- see VoxDetector.
    pub fn set_vox_guard(&self, ms: u32) {
        self.params.lock().unwrap().vox_guard_ms = ms.clamp(VOX_GUARD_RANGE_MS.0, VOX_GUARD_RANGE_MS.1);
    }

    /// See TxParams::filter.
    pub fn set_filter(&self, filter: Option<(f64, f64)>) {
        self.params.lock().unwrap().filter = filter;
    }

    /// See TxParams::monitor_volume.
    pub fn set_monitor_volume(&self, volume: f32) {
        self.params.lock().unwrap().monitor_volume = volume.clamp(0.0, 1.0);
    }

    /// See TxParams::width_hz's doc comment -- feeds the TX bandpass
    /// filter's passband, same UI control as RX's per-mode width.
    pub fn set_width_hz(&self, width_hz: f64) {
        self.params.lock().unwrap().width_hz = width_hz;
    }

    /// See TxParams::tune's doc comment.
    pub fn set_tune(&self, tune: bool) {
        self.params.lock().unwrap().tune = tune;
    }

    /// See TxParams::two_tone's doc comment.
    pub fn set_two_tone(&self, two_tone: bool) {
        self.params.lock().unwrap().two_tone = two_tone;
    }

    /// See TxParams::ctcss_hz.
    /// See TxParams::fm_deviation_hz.
    pub fn set_fm_deviation_hz(&self, hz: f64) {
        self.params.lock().unwrap().fm_deviation_hz = hz;
    }

    /// See TxParams::tune_on_dial.
    pub fn set_tune_on_dial(&self, on: bool) {
        self.params.lock().unwrap().tune_on_dial = on;
    }

    pub fn set_ctcss_hz(&self, hz: f32) {
        self.params.lock().unwrap().ctcss_hz = hz;
    }

    /// See spectrum::EqualizerParams's doc comment.
    pub fn set_eq(&self, eq: EqualizerParams) {
        self.params.lock().unwrap().eq = eq;
    }

    /// See TxParams::compressor_enabled's doc comment.
    pub fn set_compressor_enabled(&self, enabled: bool) {
        self.params.lock().unwrap().compressor_enabled = enabled;
    }

    /// See TxParams::compressor_gain_db's doc comment.
    pub fn set_compressor_gain_db(&self, gain_db: f32) {
        self.params.lock().unwrap().compressor_gain_db = gain_db.clamp(0.0, 20.0);
    }

    /// See TxParams::cessb_enabled's doc comment -- note that setting
    /// this alone doesn't guarantee CESSB actually runs in WDSP; see
    /// TxProcessor::process's compressor/CESSB update for why.
    pub fn set_cessb_enabled(&self, enabled: bool) {
        self.params.lock().unwrap().cessb_enabled = enabled;
    }

    pub fn set_ps_enabled(&self, enabled: bool) {
        self.ps_params.lock().unwrap().enabled = enabled;
    }
    /// Live toggle mirroring RadioSession::set_puresignal_enabled --
    /// main.rs's PS checkbox calls both together. See TxHandle::
    /// puresignal_enabled's doc comment.
    pub fn set_puresignal_enabled(&self, enabled: bool) {
        self.puresignal_enabled.store(enabled, Ordering::SeqCst);
    }
    /// Triggers one single-shot manual calibration -- see
    /// PsParams::calibrate_request's doc comment for why this is a
    /// counter bump rather than a plain flag.
    pub fn ps_calibrate(&self) {
        self.ps_params.lock().unwrap().calibrate_request += 1;
    }
    /// Triggers an async save of the current correction table to this
    /// session's fixed per-radio path (`PsParams::save_corr_request`'s
    /// doc comment) -- called automatically by main.rs on a
    /// `Correcting` false->true edge, so a good table is never lost
    /// just because the app was closed before the user thought to save
    /// it manually. Harmless to call when there's nothing meaningful to
    /// save yet (e.g. before calibration first converges) -- WDSP just
    /// writes out whatever the current (possibly all-zero/default)
    /// table is.
    pub fn save_ps_corr(&self) {
        self.ps_params.lock().unwrap().save_corr_request += 1;
    }
    /// Triggers an async load+apply of a previously-saved correction
    /// table from this session's fixed per-radio path
    /// (`PsParams::restore_corr_request`'s doc comment) -- called once
    /// automatically right after a PureSignal-enabled session connects,
    /// if a saved file exists for this radio, so `Correcting` can be
    /// true immediately without needing to re-run Two-Tone every
    /// session.
    pub fn restore_ps_corr(&self) {
        self.ps_params.lock().unwrap().restore_corr_request += 1;
    }
    pub fn set_ps_hw_peak(&self, hw_peak: f64) {
        self.ps_params.lock().unwrap().hw_peak = hw_peak.clamp(0.0, 1.0);
    }
    pub fn set_ps_mox_delay(&self, mox_delay: f64) {
        self.ps_params.lock().unwrap().mox_delay = mox_delay.max(0.0);
    }
    pub fn set_ps_loop_delay(&self, loop_delay: f64) {
        self.ps_params.lock().unwrap().loop_delay = loop_delay.max(0.0);
    }
    pub fn set_ps_tx_delay_ns(&self, tx_delay_ns: f64) {
        self.ps_params.lock().unwrap().tx_delay_ns = tx_delay_ns.max(0.0);
    }
    /// See PsParams::oneshot's doc comment.
    pub fn set_ps_oneshot(&self, oneshot: bool) {
        self.ps_params.lock().unwrap().oneshot = oneshot;
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for TxHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tune_tone_tests {
    use super::*;
    use crate::spectrum::SpectrumHandle;
    use std::sync::atomic::AtomicBool;

    /// The real TXA chain (Protocol 2 rates, USB 2700 Hz -- the default
    /// mode/width, see TxProcessor::last_passband) with Tune on, fed into
    /// a TX analyzer exactly as tx_loop does, zoomed the way Duplex's TX
    /// inset zooms it (main.rs's tx_inset_*): the tone must sit mid-filter.
    /// It was at 0 Hz -- a carrier outside the filter. Needs WDSP's FFTW
    /// wisdom and real-time threads, so run on demand:
    /// `cargo test --release tune_tone -- --ignored`.
    #[test]
    #[ignore]
    fn tune_tone_is_mid_filter_in_tx_spectrum() {
        tune_tone_check(20, 21, 2, 192_000.0);
    }

    /// The same at Protocol 1's rates (48 kHz out), which a Pluto -- and
    /// every Protocol 1 radio -- uses.
    #[test]
    #[ignore]
    fn tune_tone_is_mid_filter_at_protocol_1_rates() {
        tune_tone_check(22, 23, 1, 48_000.0);
    }

    /// In CWU, Duplex's TX inset (zoomed to the CW carrier, which the TX
    /// frequency already puts at the dial + pitch) must show Tune's tone
    /// on the carrier, 0 Hz. It was at the CW passband's midpoint, +pitch
    /// -- two pitches from the dial, off the inset.
    #[test]
    #[ignore]
    fn tune_tone_is_on_the_carrier_in_cw() {
        tune_tone_check_in(24, 25, 1, 48_000.0, Mode::Cwu, 250.0, Some(0.0), false);
    }

    /// "Tune on dial frequency" (TxParams::tune_on_dial): in USB the tone
    /// is on the carrier, 0 Hz, not mid-filter.
    #[test]
    #[ignore]
    fn tune_tone_is_on_the_dial_when_asked() {
        tune_tone_check_in(26, 27, 1, 48_000.0, Mode::Usb, 2700.0, Some(0.0), true);
    }

    fn tune_tone_check(txa_channel: i32, analyzer_channel: i32, protocol: u8, rate: f64) {
        tune_tone_check_in(txa_channel, analyzer_channel, protocol, rate, Mode::Usb, 2700.0, None, false);
    }

    /// `tone_hz` from the TX carrier, or None for the passband's midpoint.
    fn tune_tone_check_in(
        txa_channel: i32,
        analyzer_channel: i32,
        protocol: u8,
        rate: f64,
        mode: Mode,
        width_hz: f64,
        tone_hz: Option<f64>,
        on_dial: bool,
    ) {
        let iq_buf = Arc::new(Mutex::new(VecDeque::new()));
        let analyzer = SpectrumHandle::start(
            analyzer_channel,
            Arc::clone(&iq_buf),
            rate as i32,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        // SpectrumAnalyzer::open does WDSP's one-time setup on its thread;
        // the TXA channel must not open before it.
        std::thread::sleep(Duration::from_secs(2));
        let mut processor = TxProcessor::open(txa_channel, protocol, 48_000, rate as i32, None);
        processor.set_tune_on_dial(on_dial);
        let passband = crate::spectrum::passband_for(mode, width_hz);
        let filter = crate::tx_inset_filter(mode, passband);
        let (zoom, pan, shown) = crate::tx_inset_zoom_pan(crate::tx_inset_window(filter), rate);
        analyzer.set_zoom_pan(zoom, pan);
        let mic = vec![0.0f32; TX_BUFFER_SIZE];
        for _ in 0..8 {
            for _ in 0..(12_000 / TX_BUFFER_SIZE) {
                let (iq, _) =
                    processor.process(&mic, mode, 1.0, width_hz, None, None, true, false, EqualizerParams::default(), false, 0.0, false);
                let mut q = iq_buf.lock().unwrap();
                for pair in iq.chunks_exact(2) {
                    q.push_back(IqSample { i: (pair[0] * PS_IQ_NORM) as i32, q: (pair[1] * PS_IQ_NORM) as i32 });
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let row = analyzer.display.lock().unwrap().spectrum.clone();
        let peak = row.iter().enumerate().fold((0, f32::MIN), |a, (i, &v)| if v > a.1 { (i, v) } else { a }).0;
        let tone_hz = tone_hz.unwrap_or((passband.0 + passband.1) / 2.0);
        let expected = (tone_hz - shown.0) / (shown.1 - shown.0) * (row.len() - 1) as f64;
        assert!((peak as f64 - expected).abs() <= 2.0, "peak at pixel {peak}, expected {expected:.1}");
    }
}

#[cfg(test)]
mod rf_delay_tests {
    use super::*;

    /// The real TX thread with Tune on: leading silence in what it hands
    /// the radio, in ms, after MOX goes active. Needs WDSP (FFTW wisdom,
    /// real-time threads), so on demand:
    /// `cargo test --release rf_delay -- --ignored --test-threads=1`.
    fn leading_silence_ms(channel: i32, delay_ms: u32) -> f64 {
        TX_RF_DELAY_MS.store(delay_ms, Ordering::Relaxed);
        let tx_iq_out = Arc::new(Mutex::new(VecDeque::new()));
        let mox = Arc::new(AtomicBool::new(false));
        let duc_rate = 48_000;
        let handle = TxHandle::start(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&tx_iq_out),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::clone(&mox),
            channel,
            1,
            48_000,
            duc_rate,
            false,
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            None,
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            Arc::new(AtomicBool::new(false)),
        );
        handle.set_tune(true);
        thread::sleep(Duration::from_millis(500));
        tx_iq_out.lock().unwrap().clear();
        mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(delay_ms as u64 + 600));
        mox.store(false, Ordering::Relaxed);
        let out: Vec<f32> = tx_iq_out.lock().unwrap().iter().copied().collect();
        drop(handle);
        TX_RF_DELAY_MS.store(0, Ordering::Relaxed);
        let first = out.chunks_exact(2).position(|p| p[0].abs() > 1e-4 || p[1].abs() > 1e-4);
        let first = first.expect("Tune never produced RF");
        first as f64 * 1000.0 / duc_rate as f64
    }

    #[test]
    #[ignore]
    fn tx_delay_holds_rf_back() {
        // WDSP's one-time setup happens when the first analyzer opens;
        // no TXA channel may open before it (see tune_tone_tests).
        let _analyzer = crate::spectrum::SpectrumHandle::start(
            28,
            Arc::new(Mutex::new(VecDeque::new())),
            48_000,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        thread::sleep(Duration::from_secs(2));
        let without = leading_silence_ms(26, 0);
        let with = leading_silence_ms(27, 100);
        println!("leading silence: {without:.1} ms without TX Delay, {with:.1} ms with 100 ms");
        // TXA's own latency/ramp is there either way (~85 ms measured);
        // the delay adds its 100 ms on top, give or take a chunk.
        let added = with - without;
        assert!((90.0..=125.0).contains(&added), "TX Delay added {added:.1} ms, not ~100");
    }
}

#[cfg(test)]
mod cw_live_tests {
    use super::*;

    /// Transitions play on exactly the samples they're scheduled for, across
    /// fills, with 5 ms ramps, and the clock advances by what's generated.
    #[test]
    fn plays_transitions_on_their_samples() {
        let live = CwLive::default();
        let rate = 48_000;
        live.events.lock().unwrap().extend([(100, true), (100 + 4_800, false)]);
        let mut gen = CwLiveGen::new();
        let (mut iq, mut mono) = (Vec::new(), Vec::new());
        let mut envelope = Vec::new();
        for _ in 0..10 {
            gen.fill(&live, 1_024, rate, 800.0, 0.5, &mut iq, &mut mono);
            envelope.extend(iq.chunks_exact(2).map(|p| p[0]));
        }
        assert_eq!(live.clock.load(Ordering::Relaxed), 10_240);
        assert!(envelope[..100].iter().all(|&g| g == 0.0), "silent before the key goes down");
        assert!(envelope[100] > 0.0 && envelope[100] < 0.01, "ramps up from sample 100");
        assert_eq!(envelope[100 + 240], 1.0, "full after 5 ms");
        assert_eq!(envelope[4_899], 1.0, "still down just before the release");
        assert!(envelope[4_900] < 1.0, "ramps down from the release");
        assert!(envelope[4_900 + 241..].iter().all(|&g| g == 0.0), "silent 5 ms later");
        assert!(!gen.is_active(&live));
    }
}

#[cfg(test)]
mod ctcss_tests {
    use super::*;

    /// Measurement: FM-demodulates the TXA output with CTCSS 103.5 Hz and
    /// prints the tone's deviation, with silence and with a 1 kHz mic tone.
    #[test]
    #[ignore]
    fn ctcss_deviation() {
        let _analyzer = crate::spectrum::SpectrumHandle::start(
            29,
            Arc::new(Mutex::new(VecDeque::new())),
            48_000,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        thread::sleep(Duration::from_secs(2));
        let mut p = TxProcessor::open(30, 1, 48_000, 48_000, None);
        p.set_ctcss(103.5);
        let fs = 48_000.0f64;
        for (deviation, mic_amp) in [(FM_DEVIATION_NARROW_HZ, 0.0f32), (FM_DEVIATION_WIDE_HZ, 0.0), (FM_DEVIATION_WIDE_HZ, 0.3)] {
            p.set_fm_deviation(deviation);
            let mut freq = Vec::new();
            let mut last: Option<(f64, f64)> = None;
            let mut n = 0usize;
            let mut errors = 0;
            for _ in 0..200 {
                let mic: Vec<f32> = (0..TX_BUFFER_SIZE)
                    .map(|_| {
                        n += 1;
                        mic_amp * (std::f64::consts::TAU * 1000.0 * n as f64 / fs).sin() as f32
                    })
                    .collect();
                let (iq, err) =
                    p.process(&mic, Mode::Fmn, 1.0, 5000.0, None, None, false, false, EqualizerParams::default(), false, 0.0, false);
                // Paced like the real TX thread, so WDSP's own worker
                // keeps up (fexchange0 hands back zeros otherwise).
                thread::sleep(Duration::from_millis(15));
                if err != 0 {
                    errors += 1;
                    last = None;
                    continue;
                }
                for pair in iq.chunks_exact(2) {
                    let s = (pair[0] as f64, pair[1] as f64);
                    if let Some(l) = last {
                        // arg(s * conj(l))
                        let d = (s.1 * l.0 - s.0 * l.1).atan2(s.0 * l.0 + s.1 * l.1);
                        freq.push(d * fs / std::f64::consts::TAU);
                    }
                    last = Some(s);
                }
            }
            let f = &freq[freq.len() / 2..];
            let proj = |hz: f64| {
                let (mut c, mut s) = (0.0, 0.0);
                for (k, v) in f.iter().enumerate() {
                    let ph = std::f64::consts::TAU * hz * k as f64 / fs;
                    c += v * ph.cos();
                    s += v * ph.sin();
                }
                2.0 * (c * c + s * s).sqrt() / f.len() as f64
            };
            let peak = f.iter().fold(0.0f64, |a, v| a.max(v.abs()));
            println!("{} samples, {errors} fexchange errors", freq.len());
            println!(
                "deviation {deviation}, mic {mic_amp}: CTCSS 103.5 Hz deviation {:.0} Hz, 1 kHz deviation {:.0} Hz, peak {:.0} Hz",
                proj(103.5),
                proj(1000.0),
                peak
            );
        }
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    /// A stuck TX thread (heartbeat standing still) has MOX dropped, and
    /// kept dropped; a running one (heartbeat moving) is left alone.
    #[test]
    fn watchdog_drops_mox_only_when_stuck() {
        let timeout = Duration::from_millis(200);
        let heartbeat = Arc::new(AtomicU64::new(0));
        let mox = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        spawn_tx_watchdog(Arc::clone(&heartbeat), Arc::clone(&mox), Arc::clone(&stop), timeout);

        // Running: beats every 10 ms for well past the timeout.
        for _ in 0..60 {
            heartbeat.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(mox.load(Ordering::Relaxed), "MOX dropped while the TX thread was running");

        // Stuck: no beats.
        thread::sleep(timeout * 2);
        assert!(!mox.load(Ordering::Relaxed), "MOX not dropped for a stuck TX thread");

        // Still stuck: asking for MOX again is undone.
        mox.store(true, Ordering::Relaxed);
        thread::sleep(timeout);
        assert!(!mox.load(Ordering::Relaxed), "MOX re-keyed while the TX thread was still stuck");

        // Running again: MOX may be keyed and stays keyed.
        for _ in 0..10 {
            heartbeat.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(10));
        }
        mox.store(true, Ordering::Relaxed);
        for _ in 0..60 {
            heartbeat.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(mox.load(Ordering::Relaxed), "MOX dropped after the TX thread recovered");
        stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    /// The real TX thread, USB with a 1 kHz tone from the local mic: when
    /// MOX drops, the end of the over (the queued mic audio, then what the
    /// TXA chain still holds) goes into tx_iq and tail_queued is set; and
    /// the next over starts clean, not with the end of this one. Needs
    /// WDSP, so on demand:
    /// `cargo test --release tail_runs_out -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tail_runs_out() {
        // WDSP's one-time setup happens when the first analyzer opens.
        let _analyzer = crate::spectrum::SpectrumHandle::start(
            29,
            Arc::new(Mutex::new(VecDeque::new())),
            48_000,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        thread::sleep(Duration::from_secs(2));
        let mic = Arc::new(Mutex::new(VecDeque::new()));
        let tx_iq_out = Arc::new(Mutex::new(VecDeque::new()));
        let mox = Arc::new(AtomicBool::new(false));
        let tail_queued = Arc::new(AtomicBool::new(false));
        let handle = TxHandle::start(
            Arc::clone(&mic),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(AtomicU8::new(TX_AUDIO_SOURCE_LOCAL_MIC)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&tx_iq_out),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::clone(&mox),
            25,
            2,
            48_000,
            192_000,
            false,
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            None,
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            Arc::clone(&tail_queued),
        );
        handle.set_mode(Mode::Usb);
        handle.set_width_hz(2_700.0);
        handle.set_mic_gain(1.0);

        // The mic, in real time: a tone while `talking`, else silence.
        let talking = Arc::new(AtomicBool::new(true));
        let feeding = Arc::new(AtomicBool::new(true));
        let feeder = {
            let (mic, talking, feeding) = (Arc::clone(&mic), Arc::clone(&talking), Arc::clone(&feeding));
            thread::spawn(move || {
                let mut n = 0u64;
                while feeding.load(Ordering::Relaxed) {
                    let on = talking.load(Ordering::Relaxed);
                    let mut q = mic.lock().unwrap();
                    for _ in 0..48 {
                        let t = n as f32 / 48_000.0;
                        q.push_back(if on { 0.5 * (2.0 * std::f32::consts::PI * 1_000.0 * t).sin() } else { 0.0 });
                        n += 1;
                    }
                    drop(q);
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        let peak = |v: &[f32]| v.iter().fold(0.0f32, |m, x| m.max(x.abs()));

        // Over 1: talking all the way to the release.
        mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(600));
        let during = peak(&tx_iq_out.lock().unwrap().iter().copied().collect::<Vec<_>>());
        mox.store(false, Ordering::Relaxed);
        let at_release = tx_iq_out.lock().unwrap().len();
        talking.store(false, Ordering::Relaxed);
        let start = Instant::now();
        while !tail_queued.load(Ordering::Relaxed) {
            assert!(start.elapsed() < Duration::from_secs(1), "tail_queued never set");
            thread::sleep(Duration::from_millis(1));
        }
        println!("tail queued {:.0} ms after MOX dropped", start.elapsed().as_secs_f64() * 1000.0);
        let out: Vec<f32> = tx_iq_out.lock().unwrap().iter().copied().collect();
        let tail = &out[at_release..];
        let tail_ms = tail.len() as f64 / 2.0 / 192.0;
        let head = peak(&tail[..tail.len().min(2 * 192 * 10)]);
        let last = peak(&tail[tail.len().saturating_sub(2 * 192 * 10)..]);
        println!("during {during:.3}; tail {tail_ms:.0} ms: first 10 ms peak {head:.3}, last 10 ms peak {last:.4}");
        assert!(during > 0.05, "no signal during the over");
        assert!(tail_ms >= 30.0, "tail only {tail_ms:.0} ms");
        assert!(head > 0.05, "the tail doesn't start with the end of the speech");
        assert!(last < 0.01, "the tail doesn't end quiet");

        // Over 2, silent: must not start with over 1's speech.
        tx_iq_out.lock().unwrap().clear();
        thread::sleep(Duration::from_millis(100));
        mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        mox.store(false, Ordering::Relaxed);
        let out: Vec<f32> = tx_iq_out.lock().unwrap().iter().copied().collect();
        let first = peak(&out[..out.len().min(2 * 192 * 100)]);
        println!("next over, silent mic: first 100 ms peak {first:.4}");
        assert!(first < 0.01, "the next over started with the end of the last one");

        // Over 3, Tune: the generator is switched off for the run-out, so
        // the chain empties quickly instead of running to the limit, and
        // nothing of the carrier is queued.
        handle.set_tune(true);
        mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let carrier = peak(&tx_iq_out.lock().unwrap().iter().copied().collect::<Vec<_>>());
        mox.store(false, Ordering::Relaxed);
        let at_release = tx_iq_out.lock().unwrap().len();
        let start = Instant::now();
        while !tail_queued.load(Ordering::Relaxed) {
            assert!(start.elapsed() < Duration::from_secs(1), "tail_queued never set after Tune");
            thread::sleep(Duration::from_millis(1));
        }
        let tune_tail_ms = start.elapsed().as_secs_f64() * 1000.0;
        handle.set_tune(false);
        let queued_after = tx_iq_out.lock().unwrap().len() - at_release;
        println!("Tune: carrier peak {carrier:.3}; run-out {tune_tail_ms:.0} ms, {queued_after} floats queued after");
        assert!(carrier > 0.5, "no Tune carrier");
        assert_eq!(queued_after, 0, "Tune's run-out was queued for sending");

        // Over 4, silent: no carrier left from Tune.
        tx_iq_out.lock().unwrap().clear();
        thread::sleep(Duration::from_millis(100));
        mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        mox.store(false, Ordering::Relaxed);
        let out: Vec<f32> = tx_iq_out.lock().unwrap().iter().copied().collect();
        let first = peak(&out[..out.len().min(2 * 192 * 100)]);
        println!("after Tune, silent mic: first 100 ms peak {first:.4}");
        assert!(first < 0.01, "the next over started with Tune's carrier");

        feeding.store(false, Ordering::Relaxed);
        feeder.join().unwrap();
        drop(handle);
    }
}

#[cfg(test)]
mod mic_level_tests {
    use super::*;

    #[test]
    fn peak_is_largest_magnitude() {
        assert_eq!(peak_of(&[0.1, -0.5, 0.3]), 0.5);
        assert_eq!(peak_of(&[]), 0.0);
    }

    #[test]
    fn level_follows_gain_and_falls() {
        let mut m = MicLevelMeter::new();
        // Half scale with +6 dB of Mic Gain is full scale.
        let db = m.update(0.5, 2.0);
        assert!(db.abs() < 0.01, "{db}");
        // Silence: holds, then falls at MIC_LEVEL_FALL_DB_PER_S.
        m.last -= Duration::from_millis(500);
        let db = m.update(0.0, 2.0);
        assert!((db + MIC_LEVEL_FALL_DB_PER_S * 0.5).abs() < 0.5, "{db}");
        // Never below the floor.
        m.last -= Duration::from_secs(60);
        assert_eq!(m.update(0.0, 1.0), MIC_LEVEL_FLOOR_DB);
    }

    #[test]
    fn vox_keys_at_threshold_and_hangs() {
        let mut p = TxParams::default();
        let mut v = VoxDetector::new_idle();
        // Off: never keyed.
        assert!(!v.update(&p, 0.0, 0.0, false));
        p.vox_enabled = true;
        p.vox_threshold_db = -20.0;
        p.vox_hang_ms = 500;
        assert!(!v.update(&p, -30.0, 0.0, false));
        assert!(v.update(&p, -20.0, 0.0, false));
        // Quiet, within the hang time: still keyed.
        assert!(v.update(&p, -50.0, 0.0, false));
        // Past it: not.
        v.last_above = Some(Instant::now() - Duration::from_millis(600));
        assert!(!v.update(&p, -50.0, 0.0, false));
        // Turned off while keyed: drops at once.
        assert!(v.update(&p, -10.0, 0.0, false));
        p.vox_enabled = false;
        assert!(!v.update(&p, -10.0, 0.0, false));
    }

    #[test]
    fn vox_guard_after_transmitting() {
        let mut p = TxParams::default();
        p.vox_enabled = true;
        p.vox_threshold_db = -20.0;
        p.vox_guard_ms = 500;
        let mut v = VoxDetector::new_idle();
        // Transmitting, then back to receive: a relay click within the
        // guard doesn't key.
        assert!(!v.update(&p, -50.0, 0.0, true));
        assert!(!v.update(&p, -10.0, 0.0, false));
        // Past the guard, it does.
        v.rx_since = Some(Instant::now() - Duration::from_millis(600));
        assert!(v.update(&p, -10.0, 0.0, false));
        // No guard: keys at once.
        p.vox_guard_ms = 0;
        let mut v = VoxDetector::new_idle();
        assert!(!v.update(&p, -50.0, 0.0, true));
        assert!(v.update(&p, -10.0, 0.0, false));
    }

    #[test]
    fn antivox_needs_the_mic_to_beat_the_speakers() {
        let mut p = TxParams::default();
        p.vox_enabled = true;
        p.vox_threshold_db = -20.0;
        p.antivox_enabled = true;
        p.antivox_gain_db = 10.0;
        let mut v = VoxDetector::new_idle();
        // Speakers at -20 dBFS: x +10 dB is about 0.32, so -12 dB (0.25)
        // from the mic doesn't key, and -6 dB (0.5) does: 0.5 - 0.32 =
        // 0.18 is above -20 dB (0.1).
        assert!(!v.update(&p, -12.0, 0.1, false));
        assert!(v.update(&p, -6.0, 0.1, false));
        // Keyed: the hang runs on the mic alone.
        assert!(v.update(&p, -50.0, 0.5, false));
        // Off: -12 dB keys whatever the speakers.
        p.antivox_enabled = false;
        let mut v = VoxDetector::new_idle();
        assert!(v.update(&p, -12.0, 0.1, false));
    }

    #[test]
    fn keep_newest_trims_the_front() {
        let mut q: VecDeque<u32> = (0..10).collect();
        keep_newest(&mut q, 3);
        assert_eq!(q, [7, 8, 9]);
        keep_newest(&mut q, 0);
        assert!(q.is_empty());
    }
}
