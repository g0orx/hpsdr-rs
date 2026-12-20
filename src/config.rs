/*
    Persists user-adjustable settings (mode, filter width, gain, AGC
    mode + tuning, spectrum display range, waterfall palette, last
    tuned frequency) across restarts as a small JSON file.

    One config file per radio, named after its MAC address, so
    different physical radios keep independent saved settings rather
    than sharing/overwriting one config.
*/

use crate::spectrum::{Agc, EqualizerParams, Mode, NoiseBlanker, NoiseReduction};
use crate::{BandSettings, Palette};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Default)]
pub struct Config {
    pub frequency_hz: Option<u32>,
    pub sample_rate: Option<u32>,
    pub mode: Option<Mode>,
    pub width_hz: Option<f64>,
    pub gain: Option<f32>,
    /// Output device for local RX audio playback (Settings -> RX's
    /// "Output device" picker), by name -- e.g. "CABLE Input (VB-Audio
    /// Virtual Cable)" to feed a decoder instead of/alongside real
    /// speakers. `None`/missing (configs saved before this existed)
    /// falls back to the system default, same as this always did before
    /// device selection existed. An unrecognized name (the saved device
    /// no longer present on this machine) also falls back to the
    /// default rather than erroring -- see AudioOutput::start's doc
    /// comment.
    #[serde(default)]
    pub audio_output_device: Option<String>,
    /// Input device for TX mic audio (Settings -> TX's "Input device"
    /// picker), by name -- e.g. "CABLE Output (VB-Audio Virtual Cable)"
    /// to feed TX audio from a virtual cable instead of/alongside a real
    /// mic. Same `None`/unrecognized-name fallback-to-default contract
    /// as `audio_output_device` above -- see MicInput::start's doc
    /// comment.
    #[serde(default)]
    pub mic_input_device: Option<String>,
    /// See spectrum::cw_pitch_hz's doc comment -- a single global
    /// setting (Settings -> CW), not per-receiver. `None` (a config
    /// saved before this existed) falls back to the 600Hz default.
    #[serde(default)]
    pub cw_pitch_hz: Option<f64>,
    pub agc: Option<Agc>,
    pub agc_attack_ms: Option<i32>,
    pub agc_decay_ms: Option<i32>,
    pub agc_hang_ms: Option<i32>,
    pub agc_top_db: Option<f64>,
    pub agc_slope_db: Option<i32>,
    /// AGC Off's gain (spectrum::DemodParams::agc_fixed_db).
    #[serde(default)]
    pub agc_fixed_db: Option<f64>,
    /// See spectrum::DemodParams::meter_calibration_db's own doc
    /// comment. `#[serde(default)]` since older saved configs predate
    /// this field -- missing = 0.0/uncalibrated, the pre-existing
    /// behavior, not a guessed correction.
    #[serde(default)]
    pub meter_calibration_db: Option<f64>,
    pub db_low: Option<f32>,
    pub db_high: Option<f32>,
    /// "Auto" mode for db_low -- see ConnectedState::db_low_auto's doc
    /// comment (main.rs). Missing (a config saved before this existed)
    /// falls back to on -- the default for this feature.
    #[serde(default)]
    pub db_low_auto: Option<bool>,
    /// Waterfall "Auto" -- see ConnectedState::waterfall_auto's doc
    /// comment (main.rs). Missing = on for a new radio, off for a config
    /// saved before it existed (it has hand-set waterfall levels).
    #[serde(default)]
    pub waterfall_auto: Option<bool>,
    /// Its span (High above Low) in dB. Missing = main.rs's
    /// WATERFALL_AUTO_SPAN_DB.
    #[serde(default)]
    pub waterfall_auto_span_db: Option<f32>,
    /// Settings -> Display's Spectrum rate and Waterfall rate, frames a
    /// second (see spectrum::set_display_rates). Missing =
    /// spectrum::DEFAULT_DISPLAY_FPS.
    #[serde(default)]
    pub spectrum_fps: Option<u32>,
    #[serde(default)]
    pub waterfall_fps: Option<u32>,
    pub waterfall_db_low: Option<f32>,
    pub waterfall_db_high: Option<f32>,
    pub waterfall_palette: Option<Palette>,
    /// Spectrum's share (0.0-1.0) of the combined spectrum+waterfall
    /// height -- draggable via the divider between them. Missing falls
    /// back to their old fixed 150/350 proportions.
    pub spectrum_waterfall_ratio: Option<f32>,
    /// Whether the waterfall is drawn at all (Settings -> Display) --
    /// see ConnectedState::waterfall_enabled's doc comment. Missing
    /// (a config saved before this existed) falls back to on, this
    /// feature's default.
    #[serde(default)]
    pub waterfall_enabled: Option<bool>,
    /// Spectrum/waterfall zoom/pan -- see ConnectedState::spectrum_zoom/
    /// spectrum_pan's doc comments (main.rs). Missing (a config saved
    /// before this existed) falls back to zoom 1 / pan 0.0, i.e. the
    /// full sample-rate span, unzoomed -- this feature's own "off" state.
    #[serde(default)]
    pub spectrum_zoom: Option<i32>,
    #[serde(default)]
    pub spectrum_pan: Option<f32>,
    pub adc: Option<u8>,
    /// Legacy single global antenna value, from before per-band RX/TX
    /// antenna existed (see antenna_settings below) -- kept only as a
    /// one-time migration source (see its load site in main.rs) for
    /// configs saved before that. No longer written on save.
    pub antenna: Option<u8>,
    pub rigctl_addr: Option<String>,
    pub tci_addr: Option<String>,
    /// Kenwood TS-2000 CAT emulation address -- see cat.rs's module doc
    /// comment. Same `#[serde(default)]`/missing-means-off treatment as
    /// rigctl_running/tci_running below (this field predates their
    /// addition, so it can't share their attribute, but the same
    /// reasoning applies: a config saved before CAT existed has no
    /// value here).
    #[serde(default)]
    pub cat_addr: Option<String>,
    /// "Mute local audio output while a TCI client is connected" (Settings ->
    /// Network) -- see radio::RadioSession::mute_local_audio_for_tci's
    /// doc comment. Missing/false means unchanged behavior (both local
    /// audio and TCI stream, as before this option existed).
    #[serde(default)]
    pub mute_local_audio_during_tci: Option<bool>,
    /// Whether rigctl/TCI/CAT were running at last save -- since starting
    /// them is now a manual action (Settings -> Network) rather than
    /// automatic, this is what lets a reconnect restore "was running"
    /// state instead of always coming back stopped. `None`/missing
    /// (e.g. configs saved before this existed) is treated as "was
    /// not running", matching the old default-off behavior.
    #[serde(default)]
    pub rigctl_running: Option<bool>,
    #[serde(default)]
    pub tci_running: Option<bool>,
    /// The web client server (Settings -> Network -> Web client; see
    /// web_server.rs): its address, and whether it was running.
    #[serde(default)]
    pub web_addr: Option<String>,
    #[serde(default)]
    pub web_running: Option<bool>,
    /// HTTPS (default) or plain HTTP, and the password clients must give
    /// (empty or missing: none). Kept as typed, like the rest of this file.
    #[serde(default)]
    pub web_https: Option<bool>,
    #[serde(default)]
    pub web_password: Option<String>,
    /// Remote clients may transmit (default yes).
    #[serde(default)]
    pub web_allow_tx: Option<bool>,
    #[serde(default)]
    pub cat_running: Option<bool>,
    /// Debug logging to rigctl_log.txt/tci_log.txt/cat_log.txt (Settings
    /// -> Network) -- see debug_log.rs's own doc comment. Off by default
    /// (missing = `false`), same reasoning as every other Option<bool>
    /// here: a config saved before this existed shouldn't suddenly start
    /// logging.
    #[serde(default)]
    pub rigctl_logging_enabled: Option<bool>,
    #[serde(default)]
    pub tci_logging_enabled: Option<bool>,
    #[serde(default)]
    pub cat_logging_enabled: Option<bool>,
    /// CAT on serial ports (Settings -> Network, "Serial 1-3") -- see
    /// cat.rs's CatSerialPort. Missing (configs saved before these
    /// existed) means none.
    #[serde(default)]
    pub cat_serial: Option<Vec<CatSerialConfig>>,
    /// The web client server's connection log, web_log.txt.
    #[serde(default)]
    pub web_logging_enabled: Option<bool>,
    /// Noise blanker (NB/NB2, mutually exclusive) and noise reduction
    /// (NR/NR2, mutually exclusive) state -- see the field docs on
    /// spectrum::DemodParams and the NoiseBlanker/NoiseReduction enums
    /// for what each one actually does.
    pub noise_blanker: Option<NoiseBlanker>,
    pub nb_threshold: Option<f64>,
    pub noise_reduction: Option<NoiseReduction>,
    /// See spectrum::DemodParams::nnr_mask_floor_db's doc comment.
    /// Missing falls back to WDSP's own documented default (-25.0).
    #[serde(default)]
    pub nnr_mask_floor_db: Option<f64>,
    /// See spectrum::DemodParams::nnr_premium's doc comment.
    #[serde(default)]
    pub nnr_premium: Option<bool>,
    /// SNB ("Spectral Noise Blanker") -- independent of noise_reduction
    /// above, see spectrum::DemodParams::snb's doc comment for why.
    pub snb: Option<bool>,
    /// ANF ("Automatic Notch Filter") -- see spectrum::DemodParams::anf's
    /// doc comment.
    pub anf: Option<bool>,
    /// Main receiver CW Audio Peak Filter on/off -- see
    /// spectrum::DemodParams::apf.
    #[serde(default)]
    pub apf: bool,
    /// The APF's settings, shared by every receiver -- see
    /// spectrum::ApfSettings.
    #[serde(default)]
    pub apf_settings: crate::spectrum::ApfSettings,
    /// TNF and the manual notches, shared by every receiver -- see
    /// spectrum::Notch.
    #[serde(default)]
    pub tnf: bool,
    #[serde(default)]
    pub notches: Vec<crate::spectrum::Notch>,
    /// Main receiver Auto AGC -- see spectrum::DemodParams::agc_auto.
    #[serde(default)]
    pub agc_auto: bool,
    /// Main receiver Mute (the speakers only) -- see
    /// spectrum::DemodParams::muted.
    #[serde(default)]
    pub muted: bool,
    /// Auto AGC's offset above the noise floor, shared by every receiver
    /// -- see spectrum::agc_auto_offset_db. None = the default.
    pub agc_auto_offset_db: Option<f64>,
    /// Main receiver squelch on/off and 0-100 level -- see
    /// spectrum::Squelch.
    pub squelch_enabled: Option<bool>,
    pub squelch_level: Option<f32>,
    /// Binaural ("phasing") RX audio -- see spectrum::DemodParams::
    /// binaural's doc comment.
    pub binaural: Option<bool>,
    /// Main receiver's audio pan, -1.0 (left) to 1.0 (right) -- see
    /// spectrum::DemodParams::audio_pan.
    pub audio_pan: Option<f32>,
    /// Main receiver's graphic EQ -- see spectrum::EqualizerParams's doc
    /// comment. Each extra receiver window persists its own copy
    /// separately, see ExtraReceiverConfig::eq.
    pub rx_eq: Option<EqualizerParams>,
    /// TX mic gain. Deliberately one of very few TX settings persisted
    /// -- whether TX was armed (tx_enabled) is intentionally NOT saved
    /// (see main.rs's auto-arm-on-connect comment).
    pub mic_gain: Option<f32>,
    /// Settings -> TX's Monitor TX Audio level, linear 0.0-1.0 -- see
    /// tx::TxParams::monitor_volume.
    pub tx_monitor_volume: Option<f32>,
    /// VOX threshold, dBFS after Mic gain (see tx::VoxDetector). VOX
    /// itself is off at every start, so isn't saved.
    #[serde(default)]
    pub vox_threshold_db: Option<f32>,
    /// VOX hang time, ms.
    #[serde(default)]
    pub vox_hang_ms: Option<u32>,
    /// Anti-VOX on (see tx::VoxDetector). Missing means off.
    #[serde(default)]
    pub antivox_enabled: Option<bool>,
    /// Anti-VOX gain, dB.
    #[serde(default)]
    pub antivox_gain_db: Option<f32>,
    /// VOX's unkey guard, ms (see tx::VoxDetector). Missing means
    /// tx::VOX_GUARD_DEFAULT_MS.
    #[serde(default)]
    pub vox_guard_ms: Option<u32>,
    /// TX graphic EQ -- see spectrum::EqualizerParams's doc comment.
    pub tx_eq: Option<EqualizerParams>,
    /// Speech Processor (WDSP compressor) on/off -- see
    /// tx::TxParams::compressor_enabled's doc comment.
    #[serde(default)]
    pub tx_compressor_enabled: Option<bool>,
    /// Speech Processor compression level in dB -- see
    /// tx::TxParams::compressor_gain_db's doc comment.
    #[serde(default)]
    pub tx_compressor_gain_db: Option<f32>,
    /// CESSB Overshoot Control on/off -- see
    /// tx::TxParams::cessb_enabled's doc comment.
    #[serde(default)]
    pub tx_cessb_enabled: Option<bool>,
    /// Settings -> TX -> TX Filter -- see TxFilter.
    #[serde(default)]
    pub tx_filter: Option<TxFilter>,
    /// Settings -> TX -> TX Profile: the saved profiles, and the one last
    /// chosen or saved.
    #[serde(default)]
    pub tx_profiles: Vec<TxProfile>,
    #[serde(default)]
    pub tx_profile: Option<String>,
    /// Gain applied specifically to TX audio received from a TCI
    /// client (WSJT-X, TCI Remote, etc.), independent of mic_gain
    /// above -- see radio::RadioSession::tci_tx_gain's doc comment for
    /// why a real test needed these decoupled (WSJT-X's own TCI audio
    /// arrived roughly 700x quieter than mic_gain's range is
    /// calibrated for). Defaults to 1.0 (unchanged behavior) when unset.
    #[serde(default)]
    pub tci_tx_gain: Option<f32>,
    /// TX power target in watts, both protocols -- see
    /// radio::drive_byte_for_watts for how this becomes each protocol's
    /// actual wire-level drive byte. See mic_gain's note -- same
    /// reasoning for persisting this despite TX arming itself not being
    /// saved.
    pub tx_power_watts: Option<u32>,
    /// CW keyer settings (Settings -> CW) for the radio's own built-in/
    /// internal keyer -- see radio::CwKeyerAtomics's doc comment for
    /// defaults/ranges. `None` (a config saved before this existed)
    /// falls back to those same defaults.
    #[serde(default)]
    pub cw_keyer_mode: Option<u32>,
    #[serde(default)]
    pub cw_keyer_speed_wpm: Option<u32>,
    #[serde(default)]
    pub cw_keyer_weight: Option<u32>,
    #[serde(default)]
    pub cw_keyer_sidetone_volume: Option<u32>,
    #[serde(default)]
    pub cw_keyer_sidetone_freq_hz: Option<u32>,
    #[serde(default)]
    pub cw_keyer_hang_time_ms: Option<u32>,
    /// See audio::CwSidetone's doc comment -- separate, additive PC-
    /// side software sidetone (opt-in, off by default) alongside the
    /// radio's own internal-keyer sidetone above. `None`/missing
    /// (a config saved before this existed) falls back to off.
    #[serde(default)]
    pub cw_pc_sidetone_enabled: Option<bool>,
    /// Up to 5 saved CW text messages (Settings -> CW), sent via the
    /// main window's Send CW control at whatever speed/weight is
    /// currently set above -- see tx::TxHandle::send_cw_text's doc
    /// comment for how sending actually works. `None`/missing (a
    /// config saved before this existed) falls back to an empty
    /// string, same as a never-filled-in slot.
    #[serde(default)]
    pub cw_text_messages: [Option<String>; 5],
    /// Which of cw_text_messages the main window's dropdown last had
    /// selected -- purely a UI convenience (which slot to preselect on
    /// reconnect), never affects what actually gets sent (that's
    /// always read fresh from cw_text_messages at Send time). `None`/
    /// out-of-range falls back to 0.
    #[serde(default)]
    pub cw_text_selected: Option<usize>,
    /// The keys a key or paddle plugged into a remote client as a
    /// keyboard types: dit (or a straight key) and dah, each one of
    /// hpsdr_proto::cw::PADDLE_KEY_CHOICES. Missing: `[` and `]`.
    #[serde(default)]
    pub cw_paddle_keys: Option<(char, char)>,
    /// Per-band PA gain (dB) entered via the PA Calibration sliders
    /// (Settings -> TX), keyed by band name (see main.rs's BANDS).
    /// Feeds radio::drive_byte_for_watts in place of the flat
    /// radio::DEFAULT_PA_GAIN_DB fallback -- a band with no entry here
    /// just uses that fallback, same as an out-of-the-box,
    /// never-calibrated install would.
    #[serde(default)]
    pub pa_calibration: std::collections::HashMap<String, f32>,
    /// Per-band drive-level linearization curve (Settings -> TX -> PA
    /// Calibration), 9 dB-adjustment points at 10%/20%/.../90% of the
    /// band's calibrated power, subtracted from pa_calibration's flat
    /// per-band gain -- see main.rs's interpolate_drive_adjust doc
    /// comment for the interpolation and radio::drive_byte_for_watts
    /// for how the result feeds the wire-level drive byte. Ports
    /// Thetis's own per-band drive-linearization table (PAProfile::
    /// _gainAdjust/GetGainForBand, Project Files/Source/Console/
    /// setup.cs) -- confirmed necessary via a real ANAN-8000DLE report:
    /// a single flat gain_db (piHPSDR's own simplified model, which
    /// this project mirrored) can't correct real PA gain non-
    /// uniformity across the drive range -- calibrating exactly at
    /// 100W left 50W/75W commanded measuring only 16W/63W actual. A
    /// missing entry (or all-zero) means no adjustment anywhere,
    /// identical to pre-feature behavior.
    #[serde(default)]
    pub pa_drive_adjust: std::collections::HashMap<String, [f32; 9]>,
    /// Upper bound (watts) for the main panel's TX Power slider --
    /// see main.rs's ConnectedState::max_tx_power_watts doc comment for
    /// why this has to be a per-radio (per-MAC) override rather than a
    /// fixed board-type default: the discovery protocol can't tell a
    /// 100W ANAN-100D and a 200W ANAN-8000DLE apart (both report as
    /// Orion2). Missing (e.g. never set, or configs saved before this
    /// existed) falls back to main.rs's default_max_tx_power_watts.
    pub max_tx_power_watts: Option<u32>,
    /// TX Power used while TUNE or TWO TONE is on, in watts, whatever the
    /// TX Power slider is at (on a Pluto, its TX Drive step, 0 to
    /// pluto::TX_DRIVE_STEPS). Missing: main.rs's default_tune_power.
    /// (Until 0.17 it was tune_power_percent, a percentage of the TX
    /// Power slider; an old config's value is ignored, not converted,
    /// since what it came to depended on where the slider was.)
    #[serde(default)]
    pub tune_power_watts: Option<u32>,
    /// Tune on the TX dial frequency instead of the middle of the TX
    /// filter -- see tx::TxParams::tune_on_dial. Missing = false.
    pub tune_on_dial: Option<bool>,
    /// SWR threshold (e.g. 3.0 = 3:1) above which the TX power meter's
    /// needle/readout turn red -- see main.rs's draw_power_meter. Missing
    /// falls back to 3.0.
    pub max_swr: Option<f32>,
    /// Classic Ozy hardware only (see radio.rs's start_protocol1_ozy_usb)
    /// -- paths to the user-supplied FX2 firmware (.hex) and FPGA
    /// bitstream (.rbf) files, set via Settings' file pickers. Not
    /// bundled in this repo (matches piHPSDR's own approach) -- see
    /// README's Ozy USB section for where to get them.
    pub ozy_firmware_path: Option<String>,
    pub ozy_fpga_path: Option<String>,
    /// RX-888 Mk2 only (see radio.rs's start_rx888_usb) -- path to the
    /// user-supplied Cypress FX3 RAM image (`SDDC_FX3.img`), set via the
    /// Discover window's "RX-888 USB setup" file picker. Deliberately
    /// NOT bundled (unlike Ozy's own firmware, sourced from the user's
    /// own same-license piHPSDR repo) -- this is a different, unverified
    /// third-party upstream, see rx888.rs's module doc comment.
    #[serde(default)]
    pub rx888_firmware_path: Option<String>,
    /// RTL-SDR only -- see rtlsdr::Controls' doc comment. `None` falls
    /// back to radio::RadioSettings' defaults (Q-branch, tuner AGC off).
    #[serde(default)]
    pub rtlsdr_direct_sampling: Option<u8>,
    #[serde(default)]
    pub rtlsdr_tuner_agc: Option<bool>,
    /// MSI.SDR / Pluto only -- radio::RadioSettings::mirisdr_wide.
    #[serde(default)]
    pub mirisdr_wide: Option<bool>,
    /// Ozy only -- see radio::OzyAtlas's doc comment. `None` for the
    /// 122.88 MHz source means automatic; for the 10 MHz one, Atlas.
    #[serde(default)]
    pub ozy_clock_122_88: Option<u8>,
    #[serde(default)]
    pub ozy_clock_10mhz: Option<u8>,
    /// Spectrum/waterfall display range while transmitting -- separate
    /// from db_low/db_high/waterfall_db_low/waterfall_db_high (which
    /// are for receiving) because a locally-picked-up TX signal is
    /// typically far stronger than the weak RX signals those are
    /// normally tuned for. Defaults (when unset) are derived from the
    /// RX range plus headroom, not independent hardcoded values -- see
    /// where these are read in main.rs.
    pub tx_db_low: Option<f32>,
    pub tx_db_high: Option<f32>,
    pub tx_waterfall_db_low: Option<f32>,
    pub tx_waterfall_db_high: Option<f32>,
    #[serde(default)]
    pub band_settings: std::collections::HashMap<String, BandSettings>,
    /// Last filter width used per mode, keyed by Mode::label() (e.g.
    /// "USB") -- see main.rs's width_for_mode. A mode with no entry
    /// here (never used yet, or a config saved before this existed)
    /// falls back to spectrum::default_width_hz(mode), same as if this
    /// map didn't exist at all.
    #[serde(default)]
    pub width_memory: std::collections::HashMap<String, f64>,
    /// The RX filter's low cut per mode, Hz, keyed by Mode::label() (a
    /// mode with none uses its default) -- see main.rs's
    /// track_low_cut_per_mode.
    #[serde(default)]
    pub low_cut_memory: std::collections::HashMap<String, f64>,
    /// Last AF Gain used per mode, keyed by Mode::label() -- see main.rs's
    /// track_gain_per_mode.
    #[serde(default)]
    pub gain_memory: std::collections::HashMap<String, f32>,
    /// Extra receivers (beyond the primary one above), P2 only. On
    /// reconnect these are automatically recreated with their saved
    /// settings, matching however many were active last time.
    #[serde(default)]
    pub extra_receivers: Vec<ExtraReceiverConfig>,
    /// PureSignal (experimental, Phase 1 -- protocol-level feedback
    /// plumbing only, no WDSP predistortion engine wired up yet). Only
    /// takes effect on the NEXT connect -- see radio::RadioSettings's
    /// matching field doc comment for why this can't be a live toggle.
    #[serde(default)]
    pub puresignal_enabled: Option<bool>,
    /// Settings -> PureSignal "Reserve receivers for PureSignal" --
    /// radio::RadioSettings::puresignal_reserve. `None` = reserve (the
    /// long-standing behaviour). Takes effect on the next connect.
    #[serde(default)]
    pub puresignal_reserve: Option<bool>,
    /// TX Settings' "Allow TX outside ham bands" checkbox -- real
    /// request, a safety default against accidentally transmitting
    /// outside the ham bands (e.g. while parked on "Gen"/general
    /// coverage). `None`/`false` = the default, ham-band-only safety
    /// check is enforced (main.rs's tx_frequency_allowed); `Some(true)`
    /// = the operator has explicitly opted into out-of-band TX (e.g.
    /// MARS/CAP or other authorized use). Live -- takes effect
    /// immediately, no reconnect needed, since it's read fresh from
    /// ConnectedState::allow_out_of_band_tx by every PTT path each time.
    #[serde(default)]
    pub allow_out_of_band_tx: Option<bool>,
    /// Settings -> TX "Split off when changing band": a band button turns
    /// Split (and Duplex) off, rather than restoring how that band was
    /// last left (BandSettings::split).
    #[serde(default)]
    pub split_off_on_band_change: Option<bool>,
    /// Diversity reception (2-ADC boards only, Settings -> Diversity) --
    /// see radio::RadioSettings's matching field doc comment. Only takes
    /// effect on the next connect, same as puresignal_enabled (and
    /// mutually exclusive with it) -- see main.rs's Settings UI.
    #[serde(default)]
    pub diversity_enabled: Option<bool>,
    /// Diversity gain (dB, -27.0..27.0) / phase (degrees, -180.0..180.0)
    /// -- unlike diversity_enabled these ARE live-adjustable without a
    /// reconnect (see RadioSession::diversity_gain_db/diversity_phase_deg's
    /// doc comments); saved here purely so the last-tuned values survive
    /// a restart.
    #[serde(default)]
    pub diversity_gain_db: Option<f32>,
    #[serde(default)]
    pub diversity_phase_deg: Option<f32>,
    /// Protocol 1 RX step attenuator (0-31 dB), standard (non-HermesLite)
    /// boards only -- see radio::RadioSession::rx_attenuation's doc
    /// comment. Missing (e.g. configs saved before this existed)
    /// falls back to RadioSession::start's own default rather than the
    /// old hardcoded 0dB.
    pub rx_attenuation: Option<u32>,
    /// PureSignal calibration values (Settings -> PureSignal) -- see
    /// tx::PsParams's field docs for what each one means. Missing
    /// (e.g. configs saved before Phase 3 existed) falls back to the
    /// same reference defaults tx::PsParams::default uses.
    #[serde(default)]
    pub ps_hw_peak: Option<f64>,
    #[serde(default)]
    pub ps_mox_delay: Option<f64>,
    #[serde(default)]
    pub ps_loop_delay: Option<f64>,
    #[serde(default)]
    pub ps_tx_delay_ns: Option<f64>,
    /// PureSignal feedback TX-time step attenuator (0-31 dB, Protocol 1
    /// standard boards only) -- see radio::RadioSession::ps_tx_attenuation's
    /// doc comment. Missing falls back to RadioSettings::default's own
    /// 0dB (no attenuation, matching the old unconditional hardcoded
    /// behavior before this control existed).
    #[serde(default)]
    pub ps_tx_attenuation: Option<u32>,
    /// See radio::RadioSession::send_rx_audio_to_radio's doc comment
    /// (Settings -> RX). Missing/never set falls back to off, same as
    /// the live default.
    #[serde(default)]
    pub send_rx_audio_to_radio: Option<bool>,
    /// See radio::RadioSession::hl2_ak4951_codec's doc comment
    /// (Settings -> RX, HermesLite2 + Protocol 1 only). Missing/never
    /// set falls back to off, same as the live default.
    #[serde(default)]
    pub hl2_ak4951_codec: Option<bool>,
    /// HermesLite2 clock jacks (Settings -> RX, issue #20; see
    /// radio::Hl2Clock): CL1 as an external 10 MHz reference input.
    #[serde(default)]
    pub hl2_cl1_ext_10mhz: Option<bool>,
    /// CL2 as a clock output, and its frequency in kHz (kept while off).
    #[serde(default)]
    pub hl2_cl2_enabled: Option<bool>,
    #[serde(default)]
    pub hl2_cl2_khz: Option<u32>,
    /// See radio::RadioSession::new_pa_board's doc comment (Settings ->
    /// Antenna, Hermes/Angelia/Orion boards only). Missing/never set
    /// falls back to the "old PA board" default, same as the live
    /// default.
    #[serde(default)]
    pub new_pa_board: Option<bool>,
    /// See radio::RadioSession::tx_audio_source's doc comment (Settings
    /// -> TX) -- one of radio::TX_AUDIO_SOURCE_AUTO/RADIO_MIC/LOCAL_MIC.
    /// Missing/never set falls back to Auto, same as the live default.
    /// Renamed from the old `use_radio_mic: Option<bool>` when a third
    /// value was added -- an old saved config with that field just
    /// falls back to Auto once, same as never having been set.
    #[serde(default)]
    pub tx_audio_source: Option<u8>,
    /// See radio::RadioSession::mic_ptt_enabled/mic_bias_enabled/
    /// mic_ptt_on_tip's doc comments (Settings -> TX, standard boards
    /// only). Missing/never set falls back to off/off/"PTT on Ring",
    /// same as the live defaults.
    #[serde(default)]
    pub mic_ptt_enabled: Option<bool>,
    #[serde(default)]
    pub mic_bias_enabled: Option<bool>,
    #[serde(default)]
    pub mic_ptt_on_tip: Option<bool>,
    /// See radio::MIC_BOOST (Settings -> TX). Missing means off.
    #[serde(default)]
    pub mic_boost: Option<bool>,
    /// See radio::HL2_ATU_TUNE (Settings -> TX, HL2 only). Missing means
    /// off.
    #[serde(default)]
    pub hl2_atu_tune: Option<bool>,
    /// Frequency calibration's correction factor -- see
    /// radio::FREQ_CORRECTION (Settings -> RX). Missing means 1.0, none.
    #[serde(default)]
    pub freq_correction: Option<f64>,
    /// The known signal's frequency last used to measure it, Hz.
    #[serde(default)]
    pub freq_cal_known_hz: Option<f64>,
    /// See radio::MIC_XLR (Settings -> TX, G2 only). Missing means the
    /// 3.5 mm jack.
    #[serde(default)]
    pub mic_xlr: Option<bool>,
    /// See radio::RADIO_AUDIO_SWAP (Settings -> RX). Missing means
    /// radio::default_radio_audio_swap.
    #[serde(default)]
    pub radio_audio_swap: Option<bool>,
    /// Main window's position/size as last seen for THIS radio -- keyed
    /// per-MAC (like the rest of this file) rather than globally, so
    /// each physical radio can reopen its window wherever it was last
    /// used, independent of any other radio's window. Applied once, via
    /// an explicit ViewportCommand right after connecting (see main.rs)
    /// -- the main window already exists by then (it's also the
    /// Discovery screen), so unlike a fresh viewport's ViewportBuilder
    /// this can't just be an initial hint.
    #[serde(default)]
    pub window_geometry: Option<WindowGeometry>,
    /// CTUN ("Click to Tune") state for the main receiver -- see
    /// ConnectedState::ctun's doc comment (main.rs) for what this
    /// actually does. `ctun_frequency_hz` is only meaningful/restored
    /// when `ctun` is `Some(true)`; otherwise a fresh connect just uses
    /// the dial frequency (`frequency_hz` above) for both, same as
    /// CTUN's own live "off" behavior.
    #[serde(default)]
    pub ctun: Option<bool>,
    #[serde(default)]
    pub ctun_frequency_hz: Option<u32>,
    /// VFO B / Split -- see ConnectedState::vfo_b_frequency_hz/split's
    /// doc comments (main.rs). `None`/missing falls back to A's
    /// frequency and Split off, respectively -- same "never leave a
    /// frequency field at a meaningless 0, and a config saved before
    /// this existed shouldn't suddenly start in Split" reasoning as
    /// ctun/ctun_frequency_hz above.
    #[serde(default)]
    pub vfo_b_frequency_hz: Option<u32>,
    #[serde(default)]
    pub split: Option<bool>,
    /// FM repeater shift: -1, 0 (simplex) or +1 -- ConnectedState::fm_shift.
    #[serde(default)]
    pub fm_shift: Option<i8>,
    /// CTCSS tone sent in FM, Hz; 0 = none.
    #[serde(default)]
    pub ctcss_hz: Option<f32>,
    /// FM TX peak deviation, Hz (tx::FM_DEVIATION_WIDE_HZ/NARROW_HZ).
    #[serde(default)]
    pub fm_deviation_hz: Option<f64>,
    /// VFO step, Hz (main.rs's VFO_STEPS_HZ): what a front-panel
    /// controller's VFO knob moves by.
    #[serde(default)]
    pub vfo_step_hz: Option<u32>,
    /// VFO step per mode, keyed by Mode::label() -- see main.rs's
    /// track_step_per_mode. `vfo_step_hz` is the current mode's.
    #[serde(default)]
    pub step_memory: std::collections::HashMap<String, u32>,
    /// Repeater offset per band (band_memory key), Hz, where it was
    /// changed from the default (main.rs's default_repeater_offset_hz).
    #[serde(default)]
    pub repeater_offsets: std::collections::HashMap<String, u32>,
    /// Band stacks: BANDSTACK_SIZE entries per band_memory key (None = not
    /// yet used), and which one each band is on. The entry in use lives in
    /// band_settings; see main.rs's step_bandstack.
    #[serde(default)]
    pub bandstacks: std::collections::HashMap<String, Vec<Option<BandSettings>>>,
    #[serde(default)]
    pub bandstack_index: std::collections::HashMap<String, usize>,
    /// See ConnectedState::sat_mode: 0 off, 1 SAT, 2 SATR.
    #[serde(default)]
    pub sat_mode: Option<u8>,
    /// See ConnectedState::vfo_b_xvtr. Some("") is "no transverter";
    /// `None` (a config saved before VFO B had its own) falls back to
    /// active_xvtr, which is what VFO B was displayed through then.
    #[serde(default)]
    pub vfo_b_xvtr: Option<String>,
    /// See ConnectedState::duplex. `None` falls back to off.
    #[serde(default)]
    pub duplex: Option<bool>,
    /// See ConnectedState::vfo_a_lock, vfo_b_lock and vfo_sync. Off when
    /// missing.
    #[serde(default)]
    pub vfo_a_lock: bool,
    #[serde(default)]
    pub vfo_b_lock: bool,
    #[serde(default)]
    pub vfo_sync: bool,
    /// Named setups (the main window's Setups menu), in the order saved.
    #[serde(default)]
    pub setups: Vec<SavedSetup>,
    /// See ConnectedState::cw_decode_enabled's doc comment. `None`
    /// (a config saved before this existed) falls back to true, same
    /// as a fresh connect.
    #[serde(default)]
    pub cw_decode_enabled: Option<bool>,
    /// See ConnectedState::psk_beacon_enabled's doc comment. `None`
    /// falls back to off.
    #[serde(default)]
    pub psk_beacon_enabled: Option<bool>,
    /// The DATV window's settings -- see datv::DatvSettings. `None`
    /// falls back to the QO-100 wideband beacon.
    #[serde(default)]
    pub datv_frequency_hz: Option<u64>,
    #[serde(default)]
    pub datv_symbol_rate: Option<u32>,
    #[serde(default)]
    pub datv_rolloff: Option<f32>,
    #[serde(default)]
    pub datv_udp_addr: Option<String>,
    /// See ConnectedState::lnb_lock_enabled's doc comment. `None` falls
    /// back to off.
    #[serde(default)]
    pub lnb_lock_enabled: Option<bool>,
    /// See ConnectedState::psk_panel_minimized's doc comment. `None`
    /// falls back to not minimized.
    #[serde(default)]
    pub psk_panel_minimized: Option<bool>,
    /// See ConnectedState::controls_minimized. `None` falls back to not
    /// minimized.
    #[serde(default)]
    pub controls_minimized: Option<bool>,
    /// RIT / XIT -- see ConnectedState::rit_enabled/xit_enabled's doc
    /// comments (main.rs). `None`/missing falls back to off with a
    /// zero offset, same "a config saved before this existed shouldn't
    /// suddenly start in RIT/XIT" reasoning as ctun/split above.
    #[serde(default)]
    pub rit_enabled: Option<bool>,
    #[serde(default)]
    pub rit_offset_hz: Option<f64>,
    #[serde(default)]
    pub xit_enabled: Option<bool>,
    #[serde(default)]
    pub xit_offset_hz: Option<f64>,
    /// Configured transverters (up to 8, see main.rs's MAX_XVTRS) -- see
    /// main.rs's Xvtr struct doc comment. An empty `name` marks an unused
    /// slot. `#[serde(default)]` so configs saved before this existed just
    /// load with no transverters defined, same as every other feature
    /// added to this struct.
    #[serde(default)]
    pub xvtrs: Vec<crate::Xvtr>,
    /// Name of the XVTR slot that was active/displayed-through at last
    /// disconnect, if any -- see main.rs's ConnectedState::active_xvtr
    /// doc comment. `#[serde(default)]` so configs saved before this
    /// existed just start with no transverter active, same as every
    /// other feature added to this struct. Restoring this is safe (won't
    /// reintroduce the ambiguity active_xvtr itself exists to avoid)
    /// because it's restored verbatim as explicit state, not re-derived
    /// from the restored frequency -- and if the named slot no longer
    /// exists, or the restored frequency no longer falls within its
    /// range (e.g. its settings changed since), the very first frame's
    /// own auto-clear check (see the per-frame reconciliation block)
    /// clears it right back to None.
    #[serde(default)]
    pub active_xvtr: Option<String>,
    /// Per-band (or XVTR) Open Collector Rx/Tx masks -- see main.rs's
    /// OcMask struct doc comment. Keyed by band/XVTR name, same pattern
    /// as pa_calibration above. `#[serde(default)]` so configs saved
    /// before this existed just load with no OC outputs configured.
    #[serde(default)]
    pub oc_settings: std::collections::HashMap<String, crate::OcMask>,
    /// See radio::RadioSession::filter_board's doc comment. `None`
    /// (a config saved before this existed) falls back to ALEX there,
    /// not FILTER_BOARD_NONE's literal 0 -- see that default's own doc
    /// comment for why.
    #[serde(default)]
    pub filter_board: Option<u8>,
    /// See radio::RadioSession::charly25_preamp1/2's doc comments.
    #[serde(default)]
    pub charly25_preamp1: Option<bool>,
    #[serde(default)]
    pub charly25_preamp2: Option<bool>,
    /// See radio::RadioSession::tx_tail_delay_ms's doc comment. `None`
    /// (a new radio, or a config saved before this existed) falls back
    /// to RadioSettings::default's 75 ms.
    #[serde(default)]
    pub tx_tail_delay_ms: Option<u32>,
    /// See tx::TX_RF_DELAY_MS. `None` (a new radio, or a config saved
    /// before this existed) means main.rs's DEFAULT_TX_RF_DELAY_MS.
    #[serde(default)]
    pub tx_rf_delay_ms: Option<u32>,
    /// What a plain "CW" from CAT/rigctl/TCI means -- see
    /// spectrum::PLAIN_CW. `None` means by band.
    #[serde(default)]
    pub plain_cw: Option<u8>,
    /// Global Open Collector mask ORed into the active band's Tx mask
    /// while TUNE is active -- see main.rs's ConnectedState::oc_tune
    /// doc comment.
    #[serde(default)]
    pub oc_tune: u8,
    /// Per-band (or XVTR) RX/TX antenna port selection -- see main.rs's
    /// AntennaMask struct doc comment. Keyed by band/XVTR name, same
    /// pattern as oc_settings above. `#[serde(default)]` so configs saved
    /// before this existed just load with every band defaulting to ANT1
    /// (matching the single global antenna's old default).
    #[serde(default)]
    pub antenna_settings: std::collections::HashMap<String, crate::AntennaMask>,
    /// Whether the MIDI worker should actually open a device -- see
    /// main.rs's MidiWorker::enabled (a live toggle, no reconnect needed).
    /// `#[serde(default)]` so configs saved before this existed just
    /// start with MIDI disabled.
    #[serde(default)]
    pub midi_enabled: Option<bool>,
    /// Target MIDI input port name, matched by name (see midi.rs's
    /// `connect()` doc comment for why name rather than a backend-
    /// specific port id).
    #[serde(default)]
    pub midi_device_name: Option<String>,
    /// User-configured note/CC-to-action bindings (Settings -> MIDI's
    /// learn mode) -- see crate::midi::MidiBinding. A naturally repeated/
    /// keyed list, same precedent as `xvtrs` above, not a flat field.
    #[serde(default)]
    pub midi_bindings: Vec<crate::midi::MidiBinding>,
    /// Send control changes back to the MIDI device -- see
    /// midi::MidiWorker::feedback. Missing = off.
    #[serde(default)]
    pub midi_feedback: Option<bool>,
    /// Speed up MIDI VFO tuning when a wheel is turned quickly -- see
    /// MidiTuneState in main.rs. Missing = on.
    #[serde(default)]
    pub midi_tune_acceleration: Option<bool>,
}

fn default_nb_threshold() -> f64 {
    20.0
}

fn default_nnr_mask_floor_db() -> f64 {
    -25.0
}

/// A named snapshot of the main receiver's VFOs and the buttons that go
/// with them, for the main window's Setups menu (real request: a QO-100
/// setup has VFO A and B, CTUN, Duplex, Split and SAT all set).
///
/// Frequencies are RF -- what's displayed, through each VFO's own
/// transverter (by name; None = none) -- and turned back into IF with the
/// transverter's offset at recall. Not IF: with Lock LNB the offset moves
/// as the LNB drifts, so a saved IF came back somewhere else. REAL REPORT
/// (2026-11-06): QO-100 saved at 10489.750 recalled as 10489.751806.
/// Missing (None) in a setup saved before they were RF, which then leaves
/// that VFO where it is.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SavedSetup {
    pub name: String,
    /// VFO A's hardware frequency -- with CTUN on, where the receiver is
    /// parked, and `ctun_rf_hz` where it's listening.
    #[serde(default)]
    pub vfo_a_rf_hz: Option<u64>,
    pub ctun: bool,
    #[serde(default)]
    pub ctun_rf_hz: Option<u64>,
    pub vfo_a_xvtr: Option<String>,
    pub mode: Mode,
    pub width_hz: f64,
    #[serde(default)]
    pub vfo_b_rf_hz: Option<u64>,
    pub vfo_b_xvtr: Option<String>,
    pub split: bool,
    /// ConnectedState::sat_mode as stored: 0 off, 1 SAT, 2 SATR.
    pub sat_mode: u8,
    pub duplex: bool,
    /// PSK Beacon and its Lock LNB (None in a setup saved before these
    /// were, leaving them as they are).
    #[serde(default)]
    pub psk_beacon: Option<bool>,
    #[serde(default)]
    pub lnb_lock: Option<bool>,
}

/// Settings -> TX -> TX Filter: follow the RX filter (the default, as
/// before this existed), or the TX filter's own audio edges, Hz -- see
/// spectrum::tx_passband_for for how they're placed for each mode.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct TxFilter {
    pub use_rx: bool,
    pub low_hz: f64,
    pub high_hz: f64,
}

impl Default for TxFilter {
    /// The RX filter's own default for USB (150-2700 Hz), so turning
    /// "Use RX filter" off starts where it was.
    fn default() -> Self {
        TxFilter { use_rx: true, low_hz: 150.0, high_hz: 2700.0 }
    }
}

/// The narrowest TX filter (Settings -> TX -> TX Filter, TCI's
/// tx_filter_band_ex): Low goes up to this far below High.
pub const TX_FILTER_MIN_WIDTH_HZ: f64 = 100.0;
/// The TX filter's highest High edge.
pub const TX_FILTER_MAX_HIGH_HZ: f64 = 8000.0;

impl TxFilter {
    /// The edges for tx::TxParams::filter, or None to follow RX.
    pub fn edges(&self) -> Option<(f64, f64)> {
        (!self.use_rx).then_some((self.low_hz, self.high_hz))
    }

    /// Sets the edges from a passband as TCI's tx_filter_band_ex gives it
    /// -- Hz from the carrier, signed as rx_filter_band's: below the
    /// carrier (LSB) is mirrored; one straddling it (AM, FM) sets High
    /// only, from its wider side. Use RX filter goes off. Kept to the
    /// Settings -> TX ranges (Low 0-1000, High 500-8000, 100 Hz apart).
    pub fn set_passband(&mut self, low: f64, high: f64) {
        let (low, high) = if high <= 0.0 {
            (-high, -low)
        } else if low < 0.0 {
            (self.low_hz, high.max(-low))
        } else {
            (low, high)
        };
        self.use_rx = false;
        // Low up to TX_FILTER_MIN_WIDTH_HZ below High's top (it stopped
        // at 1000 Hz); High moves up to keep them that far apart.
        self.low_hz = low.round().clamp(0.0, TX_FILTER_MAX_HIGH_HZ - TX_FILTER_MIN_WIDTH_HZ);
        self.high_hz = high.round().clamp(500.0, TX_FILTER_MAX_HIGH_HZ).max(self.low_hz + TX_FILTER_MIN_WIDTH_HZ);
    }
}

/// A named set of TX audio settings (Settings -> TX -> TX Profile), as
/// Thetis's TX profiles: mic gain, the TX EQ, the Speech Processor and
/// its compression, CESSB, and the TX filter. Not power, drive or FM
/// settings -- those go with the band and the mode, not the voice.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TxProfile {
    pub name: String,
    pub mic_gain: f32,
    pub eq: EqualizerParams,
    pub compressor_enabled: bool,
    pub compressor_gain_db: f32,
    pub cessb_enabled: bool,
    pub filter: TxFilter,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ExtraReceiverConfig {
    pub frequency_hz: u32,
    pub sample_rate_hz: u32,
    pub adc: u8,
    #[serde(default)]
    pub band_settings: std::collections::HashMap<String, BandSettings>,
    /// This receiver's band stacks -- see Config::bandstacks.
    #[serde(default)]
    pub bandstacks: std::collections::HashMap<String, Vec<Option<BandSettings>>>,
    #[serde(default)]
    pub bandstack_index: std::collections::HashMap<String, usize>,
    /// See Config::width_memory's doc comment -- same thing, per extra
    /// receiver instead of shared across the session.
    #[serde(default)]
    pub width_memory: std::collections::HashMap<String, f64>,
    /// See Config::low_cut_memory.
    #[serde(default)]
    pub low_cut_memory: std::collections::HashMap<String, f64>,
    /// See Config::gain_memory.
    #[serde(default)]
    pub gain_memory: std::collections::HashMap<String, f32>,
    pub mode: Mode,
    pub width_hz: f64,
    pub gain: f32,
    /// See Config::audio_output_device's doc comment -- same thing, this
    /// receiver's own independent output device selection.
    #[serde(default)]
    pub audio_output_device: Option<String>,
    /// Mix this receiver's audio into what's sent to the radio's own
    /// audio output (spectrum::RadioAudioMix). Missing = off.
    #[serde(default)]
    pub send_audio_to_radio: Option<bool>,
    pub agc: Agc,
    pub agc_attack_ms: i32,
    pub agc_decay_ms: i32,
    pub agc_hang_ms: i32,
    pub agc_top_db: f64,
    pub agc_slope_db: i32,
    #[serde(default = "default_agc_fixed_db")]
    pub agc_fixed_db: f64,
    /// See spectrum::DemodParams::meter_calibration_db's own doc
    /// comment. `#[serde(default)]` -- same reasoning as every other
    /// field added to this struct after the ones above it.
    #[serde(default)]
    pub meter_calibration_db: f64,
    pub db_low: f32,
    pub db_high: f32,
    pub waterfall_db_low: f32,
    pub waterfall_db_high: f32,
    pub waterfall_palette: Palette,
    // Added after the fields above -- #[serde(default)] so extra
    // receivers saved by an older build (without these) still load
    // instead of failing the whole Config and losing every setting.
    #[serde(default)]
    pub noise_blanker: NoiseBlanker,
    #[serde(default = "default_nb_threshold")]
    pub nb_threshold: f64,
    #[serde(default)]
    pub noise_reduction: NoiseReduction,
    /// See Config::nnr_mask_floor_db's doc comment.
    #[serde(default = "default_nnr_mask_floor_db")]
    pub nnr_mask_floor_db: f64,
    /// See Config::nnr_premium's doc comment.
    #[serde(default)]
    pub nnr_premium: bool,
    /// See Config::snb's doc comment.
    #[serde(default)]
    pub snb: bool,
    /// See Config::anf's doc comment.
    #[serde(default)]
    pub anf: bool,
    /// See Config::apf's doc comment.
    #[serde(default)]
    pub apf: bool,
    /// See Config::agc_auto's doc comment.
    #[serde(default)]
    pub agc_auto: bool,
    /// See Config::muted's doc comment.
    #[serde(default)]
    pub muted: bool,
    /// See Config::squelch_enabled's doc comment.
    #[serde(default)]
    pub squelch_enabled: bool,
    #[serde(default = "default_squelch_level")]
    pub squelch_level: f32,
    /// See Config::binaural's doc comment.
    #[serde(default)]
    pub binaural: bool,
    /// See Config::audio_pan's doc comment.
    #[serde(default)]
    pub audio_pan: f32,
    /// See Config::spectrum_waterfall_ratio's doc comment.
    #[serde(default = "default_spectrum_waterfall_ratio")]
    pub spectrum_waterfall_ratio: f32,
    /// See Config::waterfall_enabled's doc comment.
    #[serde(default = "default_waterfall_enabled")]
    pub waterfall_enabled: bool,
    /// See Config::rx_eq's doc comment -- same type, this receiver's own
    /// independent copy.
    #[serde(default)]
    pub eq: EqualizerParams,
    /// See Config::window_geometry's doc comment -- same thing, this
    /// receiver's own window. Unlike the main window, an extra
    /// receiver's viewport doesn't exist yet when this is read, so it's
    /// seeded straight into that viewport's initial ViewportBuilder
    /// (see main.rs's spawn_extra_receiver/show_viewport_deferred).
    #[serde(default)]
    pub window_geometry: Option<WindowGeometry>,
    /// See Config::ctun's doc comment -- same thing, this receiver's own.
    #[serde(default)]
    pub ctun: bool,
    #[serde(default)]
    pub ctun_frequency_hz: u32,
    /// See Config::vfo_b_frequency_hz's doc comment -- same thing, this
    /// receiver's own. No Split here -- extra receivers never transmit.
    #[serde(default)]
    pub vfo_b_frequency_hz: Option<u32>,
    /// See Config::cw_decode_enabled's doc comment -- same thing, this
    /// receiver's own.
    #[serde(default)]
    pub cw_decode_enabled: Option<bool>,
    /// See Config::controls_minimized -- same thing, this receiver's own.
    #[serde(default)]
    pub controls_minimized: Option<bool>,
    /// See Config::spectrum_zoom/spectrum_pan's doc comments -- same
    /// thing, this receiver's own.
    #[serde(default = "default_spectrum_zoom")]
    pub spectrum_zoom: i32,
    #[serde(default)]
    pub spectrum_pan: f32,
    /// See Config::db_low_auto's doc comment -- same thing, this
    /// receiver's own.
    #[serde(default = "default_db_low_auto")]
    pub db_low_auto: bool,
    /// See Config::waterfall_auto/waterfall_auto_span_db -- same thing,
    /// this receiver's own.
    #[serde(default)]
    pub waterfall_auto: bool,
    #[serde(default)]
    pub waterfall_auto_span_db: Option<f32>,
    /// See Config::rit_enabled's doc comment -- same thing, this
    /// receiver's own. No XIT here -- extra receivers never transmit.
    #[serde(default)]
    pub rit_enabled: bool,
    #[serde(default)]
    pub rit_offset_hz: f64,
}

fn default_db_low_auto() -> bool {
    true
}

fn default_spectrum_zoom() -> i32 {
    1
}

fn default_spectrum_waterfall_ratio() -> f32 {
    150.0 / 350.0
}

fn default_waterfall_enabled() -> bool {
    true
}

/// Per-platform settings directory, created if it doesn't exist yet.
/// `config_path`/`ps_corr_path` both build on this rather than each
/// duplicating their own copy of the same platform logic.
///
/// BUG FIX: this used to build `$HOME/.config/hpsdr-rs` unconditionally
/// on every platform -- correct for Linux (matches the XDG convention),
/// but `$HOME` isn't normally set outside an MSYS2 shell on Windows
/// (confirmed via a real Windows/MSVC build+run session: the app ran
/// fine, but had no way to persist settings between runs), and even
/// where it is set, `.config` isn't the native Windows convention
/// anyway. Now branches by `target_os`: Windows uses `%APPDATA%\
/// hpsdr-rs` (the standard per-user roaming-settings location); macOS
/// uses `~/Library/Application Support/hpsdr-rs` (matching WDSP's own
/// C source, which already has a real `__APPLE__` code path -- see
/// build.rs's doc comment -- even though macOS isn't a built/tested
/// target yet); everything else (Linux, BSDs) keeps the original
/// `$HOME/.config/hpsdr-rs` behavior unchanged.
pub(crate) fn settings_dir() -> Option<PathBuf> {
    let mut path = if cfg!(target_os = "windows") {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        let mut p = PathBuf::from(std::env::var_os("HOME")?);
        p.push("Library");
        p.push("Application Support");
        p
    } else {
        let mut p = PathBuf::from(std::env::var_os("HOME")?);
        p.push(".config");
        p
    };
    path.push("hpsdr-rs");
    std::fs::create_dir_all(&path).ok()?;
    Some(path)
}

/// A window's on-screen position and content size, in egui points
/// (matches `egui::ViewportBuilder::with_position`/`with_inner_size`'s
/// units -- see Config::window_geometry/ExtraReceiverConfig::window_geometry).
/// The position is None on Wayland, which never tells an app where its
/// window is nor lets it choose: the compositor places it. REAL REPORT
/// (2026-11-10): with native Wayland the default (since f76d51b), no
/// geometry was saved at all, size included, so windows always opened at
/// their default size.
#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct WindowGeometry {
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    pub width: f32,
    pub height: f32,
}

fn config_path(mac: [u8; 6]) -> Option<PathBuf> {
    let mut path = settings_dir()?;
    let [a, b, c, d, e, f] = mac;
    path.push(format!("config-{a:02x}-{b:02x}-{c:02x}-{d:02x}-{e:02x}-{f:02x}.json"));
    Some(path)
}

/// Per-radio PureSignal correction-table file, same MAC-keyed directory
/// convention as `config_path` -- written/read via WDSP's own
/// `PSSaveCorr`/`PSRestoreCorr` (tx.rs), not this project's own
/// serialization, so the `.dat` extension and internal format are
/// whatever WDSP itself uses, not something to parse here.
pub fn ps_corr_path(mac: [u8; 6]) -> Option<PathBuf> {
    let mut path = settings_dir()?;
    let [a, b, c, d, e, f] = mac;
    path.push(format!("ps_corr-{a:02x}-{b:02x}-{c:02x}-{d:02x}-{e:02x}-{f:02x}.dat"));
    Some(path)
}

/// Settings for this computer rather than for one radio, in
/// `ui_prefs.json` beside the per-radio configs (like the discovery
/// window's manual_ips.json).
#[derive(Serialize, Deserialize, Default)]
pub struct UiPrefs {
    /// egui's zoom factor: the whole interface, every window, scaled on
    /// top of the desktop's own display scale. Set in Settings -> Display
    /// (UI Scale) or with Ctrl - / Ctrl + / Ctrl 0. REAL REPORT: on an RPi
    /// whose desktop scaled everything up, text was so big that extra
    /// receiver windows wouldn't fit on the screen, and egui's Ctrl -
    /// zoom wasn't kept from one run to the next.
    pub zoom: Option<f32>,
    /// Dark, Light or following the computer's own setting (Settings ->
    /// Spectrum). Missing in older files: Dark, as before.
    #[serde(default)]
    pub theme: ThemeChoice,
    /// Settings -> Display's Layout: the compact layout is for small
    /// screens such as the 7" 800x480 Raspberry Pi display (the control
    /// rows open as popups from a toolbar under the spectrum). Auto (the
    /// default) picks it on a small screen.
    #[serde(default)]
    pub layout: LayoutChoice,
    /// Broadcast FM's de-emphasis, microseconds (wfm::DEEMPHASIS_US): 50
    /// in Europe and most of the world, 75 in the Americas. Missing: 50.
    #[serde(default)]
    pub wfm_deemphasis_us: Option<u32>,
    /// Settings -> Display's Fullscreen (also F11): the main window fills
    /// the screen with no title bar. Missing in older files: off.
    /// `--fullscreen` turns it on for that run whatever is saved here.
    #[serde(default)]
    pub fullscreen: bool,
}

/// See UiPrefs::layout.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum LayoutChoice {
    #[default]
    Auto,
    Standard,
    Compact,
}

/// See UiPrefs::theme. Dark by default: hpsdr-rs was always dark, and
/// following the system unasked turned it white on Windows (a real report,
/// see HpsdrApp::new).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ThemeChoice {
    #[default]
    Dark,
    Light,
    System,
}

fn ui_prefs_path() -> Option<PathBuf> {
    let mut path = settings_dir()?;
    path.push("ui_prefs.json");
    Some(path)
}

impl UiPrefs {
    pub fn load() -> UiPrefs {
        ui_prefs_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = ui_prefs_path() else {
            return;
        };
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if let Err(e) = std::fs::write(&path, json) {
                eprintln!("failed to save UI settings to {}: {e}", path.display());
            }
        }
    }
}

impl Config {
    /// Loads the saved config for this specific radio (by MAC address),
    /// or a blank/default one if there isn't one yet (first run for
    /// this radio) or it can't be read/parsed for any reason.
    pub fn load(mac: [u8; 6]) -> Config {
        config_path(mac)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Whether a config file has been saved for `mac` yet.
    pub fn exists(mac: [u8; 6]) -> bool {
        config_path(mac).is_some_and(|p| p.exists())
    }

    pub fn save(&self, mac: [u8; 6]) {
        let Some(path) = config_path(mac) else {
            return;
        };
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if let Err(e) = std::fs::write(&path, json) {
                eprintln!("failed to save config to {}: {e}", path.display());
            }
        }
    }
}

fn default_squelch_level() -> f32 {
    30.0
}

fn default_agc_fixed_db() -> f64 {
    crate::spectrum::DEFAULT_AGC_FIXED_DB
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window's geometry saved with a position (X11, Windows, macOS)
    /// still loads, and one saved without (Wayland) keeps its size.
    #[test]
    fn window_geometry_loads_with_or_without_a_position() {
        let g: WindowGeometry = serde_json::from_str(r#"{"x":10.0,"y":20.0,"width":800.0,"height":400.0}"#).unwrap();
        assert_eq!((g.x, g.y, g.width, g.height), (Some(10.0), Some(20.0), 800.0, 400.0));
        let g: WindowGeometry = serde_json::from_str(r#"{"width":800.0,"height":400.0}"#).unwrap();
        assert_eq!((g.x, g.y, g.width), (None, None, 800.0));
        let json = serde_json::to_string(&g).unwrap();
        let g: WindowGeometry = serde_json::from_str(&json).unwrap();
        assert_eq!((g.x, g.height), (None, 400.0));
    }

    /// TX profiles and the TX filter survive a save and load; a config
    /// written before they existed loads with none, and the TX filter
    /// following RX.
    #[test]
    fn tx_profiles_round_trip_and_old_configs_load() {
        let profile = TxProfile {
            name: "DX".to_string(),
            mic_gain: 1.5,
            eq: EqualizerParams::default(),
            compressor_enabled: true,
            compressor_gain_db: 8.0,
            cessb_enabled: true,
            filter: TxFilter { use_rx: false, low_hz: 200.0, high_hz: 2600.0 },
        };
        let cfg = Config {
            tx_profiles: vec![profile.clone()],
            tx_profile: Some("DX".to_string()),
            tx_filter: Some(profile.filter),
            ..Default::default()
        };
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.tx_profiles, vec![profile]);
        assert_eq!(back.tx_profile.as_deref(), Some("DX"));
        assert_eq!(back.tx_filter.unwrap().edges(), Some((200.0, 2600.0)));

        let old: Config = serde_json::from_str("{}").unwrap();
        assert!(old.tx_profiles.is_empty() && old.tx_profile.is_none());
        assert_eq!(old.tx_filter.unwrap_or_default().edges(), None, "follows RX");
    }

    /// TCI's tx_filter_band_ex passbands, signed as rx_filter_band's,
    /// become the TX filter's own edges, whichever side of the carrier.
    #[test]
    fn tx_filter_from_a_tci_passband() {
        let set = |low, high| {
            let mut f = TxFilter::default();
            f.set_passband(low, high);
            f.edges()
        };
        assert_eq!(set(100.0, 2900.0), Some((100.0, 2900.0)), "USB");
        assert_eq!(set(-2800.0, -200.0), Some((200.0, 2800.0)), "LSB, mirrored");
        assert_eq!(set(-4000.0, 3500.0), Some((150.0, 4000.0)), "AM: High only, Low kept");
        assert_eq!(set(0.0, 20_000.0), Some((0.0, 8000.0)), "kept to the range");
        assert_eq!(set(900.0, 950.0), Some((900.0, 1000.0)), "100 Hz apart");
        assert_eq!(set(2000.0, 2100.0), Some((2000.0, 2100.0)), "Low above 1000 Hz (digital modes)");
        assert_eq!(set(9000.0, 9500.0), Some((7900.0, 8000.0)), "kept to the range");
    }

    /// A named setup survives a save and load, and a config written before
    /// setups existed still loads, with none.
    #[test]
    fn setups_round_trip_and_old_configs_load() {
        let setup = SavedSetup {
            name: "QO-100".to_string(),
            vfo_a_rf_hz: Some(10_489_650_000),
            ctun: true,
            ctun_rf_hz: Some(10_489_750_000),
            vfo_a_xvtr: Some("QO-100".to_string()),
            mode: Mode::Usb,
            width_hz: 2400.0,
            vfo_b_rf_hz: Some(2_400_250_000),
            vfo_b_xvtr: None,
            split: true,
            sat_mode: 1,
            duplex: true,
            psk_beacon: Some(true),
            lnb_lock: Some(true),
        };
        let cfg = Config { setups: vec![setup.clone()], ..Default::default() };
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.setups, vec![setup]);
        let old: Config = serde_json::from_str(r#"{"frequency_hz": 7100000}"#).unwrap();
        assert!(old.setups.is_empty());
        // A setup saved when its frequencies were IF still loads (so the
        // whole config does), without them.
        let if_era: Config = serde_json::from_str(
            r#"{"setups": [{"name": "QO-100", "vfo_a_frequency_hz": 739650000, "ctun": true,
                "ctun_frequency_hz": 739749000, "vfo_a_xvtr": "QO-100", "mode": "Usb",
                "width_hz": 2400.0, "vfo_b_frequency_hz": 2400249000, "vfo_b_xvtr": null,
                "split": true, "sat_mode": 1, "duplex": true}]}"#,
        )
        .unwrap();
        assert_eq!(if_era.setups[0].name, "QO-100");
        assert_eq!((if_era.setups[0].vfo_a_rf_hz, if_era.setups[0].psk_beacon), (None, None));
    }
}

/// One CAT serial port's settings (see Config::cat_serial).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CatSerialConfig {
    #[serde(default)]
    pub port: String,
    #[serde(default = "default_cat_serial_baud")]
    pub baud: u32,
    #[serde(default)]
    pub auto_report: bool,
    /// FA/IF report the TX frequency (default on) -- see
    /// cat::SerialOptions::report_tx.
    #[serde(default = "default_true")]
    pub report_tx: bool,
    #[serde(default)]
    pub ptt_out: crate::cat::PttOut,
    #[serde(default)]
    pub ptt_in: crate::cat::PttIn,
    /// Running when last saved: started again on connecting.
    #[serde(default)]
    pub running: bool,
}

impl CatSerialConfig {
    pub fn options(&self) -> crate::cat::SerialOptions {
        crate::cat::SerialOptions {
            port: self.port.clone(),
            baud: self.baud,
            auto_report: self.auto_report,
            report_tx: self.report_tx,
            ptt_out: self.ptt_out,
            ptt_in: self.ptt_in,
        }
    }

    pub fn from_options(o: &crate::cat::SerialOptions, running: bool) -> Self {
        Self {
            port: o.port.clone(),
            baud: o.baud,
            auto_report: o.auto_report,
            report_tx: o.report_tx,
            ptt_out: o.ptt_out,
            ptt_in: o.ptt_in,
            running,
        }
    }
}

fn default_cat_serial_baud() -> u32 {
    crate::cat::DEFAULT_SERIAL_BAUD
}

fn default_true() -> bool {
    true
}
