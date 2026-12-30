//! piHPSDR-style front-panel controllers on a Raspberry Pi: rotary
//! encoders (with push buttons) on GPIO lines, and on the Controller 2 /
//! G2 front panel, 16 push switches on an MCP23017 I2C port expander whose
//! interrupt line is another GPIO line.
//!
//! Ported from piHPSDR's gpio.c and i2c.c (John Melton G0ORX, Christoph van
//! Wüllen DL1YCF, GPL): the same controllers, pin assignments, default
//! actions, encoder state table and MCP23017 set-up. GPIO lines are read
//! through the kernel's GPIO character device (uAPI v2, via gpiocdev, which
//! also does the pull-ups and debouncing), the MCP23017 through
//! /dev/i2c-N's SMBus ioctls.
//!
//! Each knob, encoder button and switch is bound to one of the MIDI actions
//! (actions::MidiAction), which the program applies: hpsdr-rs through the
//! same code as a MIDI control (main.rs's dispatch_controller_event),
//! hpsdr-remote by sending the change to the server. This crate turns the
//! hardware into ControllerEvents, and has the settings and their page
//! (settings_ui) both programs show.

// The hardware side is Linux-only; elsewhere only the settings are used.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub mod actions;

pub use actions::{MidiAction, KEY_ACTIONS, KNOB_ACTIONS, WHEEL_ACTIONS};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::path::PathBuf;

mod settings_ui;
pub use settings_ui::settings_ui;

/// Which controller is fitted. Pin assignments and default actions come
/// from piHPSDR (see ControllerConfig::defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ControllerKind {
    #[default]
    None,
    /// 3 encoders + VFO, each small encoder with a push button, and 8
    /// push switches on GPIO lines.
    Controller1,
    /// 4 encoders + VFO, each small one with a push button; 16 switches
    /// on an MCP23017.
    Controller2V1,
    /// Not piHPSDR's: as many encoders (single or dual, each with or
    /// without a push button) and push buttons as the user sets up, all on
    /// GPIO lines of their choosing. Starts as John G0ORX's own: 2
    /// encoders with push buttons (the right one the VFO knob) and 5
    /// buttons. Saved by name; it was "Controller3" before it was made
    /// custom, which still loads.
    #[serde(alias = "Controller3")]
    Custom,
    /// 4 dual (top and bottom) encoders with push buttons + VFO; 16
    /// switches on an MCP23017.
    Controller2V2,
    /// The ANAN G2 front panel: as Controller 2 V2, with other default
    /// actions.
    G2V1Panel,
    /// The ANAN G2 Ultra (G2 MkII) front panel: a microcontroller on a
    /// serial line that reports its knobs and buttons as CAT commands
    /// (hpsdr-rs's g2panel.rs runs it). 6 dual encoders, the VFO knob and
    /// up to 42 numbered buttons.
    G2UltraPanel,
}

impl ControllerKind {
    pub const ALL: [ControllerKind; 7] = [
        ControllerKind::None,
        ControllerKind::Controller1,
        ControllerKind::Controller2V1,
        ControllerKind::Controller2V2,
        ControllerKind::Custom,
        ControllerKind::G2V1Panel,
        ControllerKind::G2UltraPanel,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ControllerKind::None => "None",
            ControllerKind::Controller1 => "Controller 1",
            ControllerKind::Controller2V1 => "Controller 2 V1",
            ControllerKind::Controller2V2 => "Controller 2 V2",
            ControllerKind::Custom => "Custom (GPIO)",
            ControllerKind::G2V1Panel => "G2 V1 front panel",
            ControllerKind::G2UltraPanel => "G2 Ultra front panel (serial)",
        }
    }

    /// Whether it's a panel on a serial line rather than GPIO lines.
    pub fn uses_serial(self) -> bool {
        self == ControllerKind::G2UltraPanel
    }

    /// How many encoder positions and switches its settings hold: for
    /// Custom, the most it may have (it holds as many as are set up).
    pub fn sizes(self) -> (usize, usize) {
        match self {
            ControllerKind::G2UltraPanel => (G2_ULTRA_ENCODERS, G2_ULTRA_BUTTONS),
            ControllerKind::Custom => (MAX_CUSTOM_ENCODERS, MAX_CUSTOM_SWITCHES),
            _ => (MAX_ENCODERS, MAX_SWITCHES),
        }
    }

    /// Whether the user sets how many encoders and switches it has.
    pub fn is_custom(self) -> bool {
        self == ControllerKind::Custom
    }

    /// Whether its switches are on an MCP23017 (I2C) rather than GPIO lines.
    pub fn uses_i2c(self) -> bool {
        matches!(self, ControllerKind::Controller2V1 | ControllerKind::Controller2V2 | ControllerKind::G2V1Panel)
    }
}

/// One rotary encoder: two GPIO lines (A, B), the action it drives, and
/// how its steps are counted.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EncoderLines {
    pub enabled: bool,
    pub pin_a: u32,
    pub pin_b: u32,
    pub action: Option<MidiAction>,
    /// A step on each half cycle (the Controller 2 V2 / G2 panel's small
    /// encoders), rather than one per full cycle of the A/B lines.
    pub half_step: bool,
    /// Multiplies the steps of a tuning (Wheel) action, e.g. lower for a
    /// high-resolution optical VFO encoder: VFO Tune / VFO B Tune move by
    /// the VFO step (VFO-A's box), RIT/XIT 10 Hz a step.
    #[serde(default = "one")]
    pub sensitivity: f32,
    /// Clicks of a tuning (Wheel) encoder that make one step, 1-20: more
    /// for a knob where one step is hard to hit. Before `sensitivity`.
    #[serde(default = "one_click")]
    pub clicks_per_step: u32,
    /// Custom controller: the encoder's lines aren't debounced; otherwise
    /// they are (2 ms). The step decoder ignores contact bounce by itself,
    /// and the Pi's debounce runs in 4 ms ticks, so a fast-turned VFO knob
    /// lost steps when debounced (REAL REPORT). piHPSDR's controllers go
    /// by their action instead: the VFO knob not, the others debounced.
    /// Saved as "optical" before it was renamed.
    #[serde(default, alias = "optical")]
    pub no_debounce: bool,
}

fn one() -> f32 {
    1.0
}

fn one_click() -> u32 {
    1
}

pub const MAX_CLICKS_PER_STEP: u32 = 20;

/// A tuning encoder's clicks to steps: `clicks_per_step` clicks are one
/// step, times `scale` (its `sensitivity`, or 1 where the caller applies
/// that itself). A part step left over waits for the next click the same
/// way; turning back starts afresh, so a step back always takes the same
/// number of clicks.
#[derive(Debug, Default)]
pub struct TuneSteps {
    left: std::collections::HashMap<ControlId, f32>,
}

impl TuneSteps {
    pub fn steps(&mut self, cfg: &ControllerConfig, id: ControlId, clicks: i32, scale: f32) -> i32 {
        if clicks == 0 {
            return 0;
        }
        let per = cfg.clicks_per_step(id).clamp(1, MAX_CLICKS_PER_STEP) as f32;
        let add = clicks as f32 / per * scale;
        let left = self.left.entry(id).or_insert(0.0);
        if *left != 0.0 && left.signum() != add.signum() {
            *left = 0.0;
        }
        *left += add;
        // The small nudge stops three thirds coming to 0.9999999.
        let whole = (*left + left.signum() * 1e-4).trunc();
        *left -= whole;
        whole as i32
    }
}

/// A push button or switch: a GPIO line (or, for MCP23017 switches, a
/// position on the expander) and its action.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwitchLine {
    pub enabled: bool,
    pub pin: u32,
    pub action: Option<MidiAction>,
}

/// An encoder position on the controller: the bottom (or only) encoder,
/// the top one of a dual encoder, and its push button.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EncoderConfig {
    pub bottom: EncoderLines,
    pub top: EncoderLines,
    pub button: SwitchLine,
}

pub const MAX_ENCODERS: usize = 5;
pub const MAX_SWITCHES: usize = 16;

/// The most a Custom controller may have. A Pi has 26 spare GPIO lines,
/// so these are more than will ever be wired.
pub const MAX_CUSTOM_ENCODERS: usize = 8;
pub const MAX_CUSTOM_SWITCHES: usize = 24;

/// GPIO lines offered in turn for a Custom controller's new encoder or
/// switch: the Raspberry Pi's, leaving I2C (2, 3) and the serial port (14,
/// 15) until last, and never 0 and 1 (the HAT EEPROM's).
const CUSTOM_PIN_ORDER: [u32; 26] =
    [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 2, 3, 14, 15];

/// The G2 Ultra panel: encoders 0-5 are its dual knobs (the panel's
/// encoder numbers 1-12: odd the inner knob, here `bottom`, even the
/// outer, `top`), 6 the VFO knob. Switch `n` is the panel's button `n`.
pub const G2_ULTRA_ENCODERS: usize = 7;
pub const G2_ULTRA_VFO_ENCODER: usize = 6;
pub const G2_ULTRA_BUTTONS: usize = 42;

/// The G2 Ultra's knobs by their panel print, as encoders 0-5 above.
/// Encoder 5 is the MULTI 2 knob while the panel's shift is on.
pub const G2_ULTRA_ENCODER_NAMES: [&str; G2_ULTRA_ENCODERS] =
    ["RX2 AF/AGC", "RX1 AF/AGC", "DRIVE/MULTI", "RIT/ATTN", "MULTI 2", "MULTI 2 (shift)", "VFO"];

/// The G2 Ultra's buttons by their panel print, by button number; None
/// for numbers the panel doesn't send. 14-25 are the keypad's function
/// layer and 27-38 the same keys in its band layer.
pub fn g2_ultra_button_name(n: usize) -> Option<&'static str> {
    const KEYPAD: [&str; 12] =
        ["160/MODE+", "80/FIL+", "60/BAND+", "40/MODE-", "30/FIL-", "20/BAND-", "17/A>B", "15/B>A", "12/SPLIT", "10/F1", "6/F2", "LF/HF/F3"];
    Some(match n {
        1 => "RX2 AF/AGC knob push",
        2 => "RX1 AF/AGC knob push",
        3 => "DRIVE/MULTI knob push",
        4 => "ATU",
        5 => "2TONE",
        6 => "TUNE",
        7 => "MOX",
        8 => "CTUNE",
        9 => "LOCK",
        10 => "A/B",
        11 => "RIT/XIT",
        12 => "RIT/ATTN knob push",
        13 => "MULTI 2 knob push",
        14..=25 => KEYPAD[n - 14],
        27..=38 => return Some(["Band: 160/MODE+", "Band: 80/FIL+", "Band: 60/BAND+", "Band: 40/MODE-", "Band: 30/FIL-", "Band: 20/BAND-", "Band: 17/A>B", "Band: 15/B>A", "Band: 12/SPLIT", "Band: 10/F1", "Band: 6/F2", "Band: LF/HF/F3"][n - 27]),
        41 => "MULTI 2 knob push (shift)",
        _ => return None,
    })
}

/// Kept per computer (the controller is wired to it), in controller.json
/// in the program's settings directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControllerConfig {
    pub kind: ControllerKind,
    pub encoders: Vec<EncoderConfig>,
    /// Controller 1: GPIO switches. The others: the MCP23017's 16 inputs,
    /// in piHPSDR's order (SW2..SW17; `pin` unused).
    pub switches: Vec<SwitchLine>,
    pub i2c_device: String,
    pub i2c_address: u8,
    /// The GPIO line the MCP23017's interrupt output is wired to.
    pub i2c_irq_pin: u32,
    /// A serial panel's port (the G2 Ultra's); empty to find it.
    #[serde(default)]
    pub serial_device: String,
}

impl Default for ControllerConfig {
    fn default() -> Self {
        ControllerConfig::defaults(ControllerKind::None)
    }
}

fn enc(enabled: bool, a: u32, b: u32, action: Option<MidiAction>, half_step: bool) -> EncoderLines {
    EncoderLines { enabled, pin_a: a, pin_b: b, action, half_step, sensitivity: 1.0, clicks_per_step: 1, no_debounce: false }
}

fn sw(enabled: bool, pin: u32, action: Option<MidiAction>) -> SwitchLine {
    SwitchLine { enabled, pin, action }
}

const NO_ENC: EncoderLines = EncoderLines {
    enabled: false,
    pin_a: 0,
    pin_b: 0,
    action: None,
    half_step: false,
    sensitivity: 1.0,
    clicks_per_step: 1,
    no_debounce: false,
};
const NO_SW: SwitchLine = SwitchLine { enabled: false, pin: 0, action: None };

impl ControllerConfig {
    /// piHPSDR's pin assignments and default actions for `kind` (gpio.c's
    /// encoders_* and switches_* tables). Its actions that have no
    /// equivalent here (second receiver, diversity gain/phase, PureSignal,
    /// Two Tone, Lock, menus) are mapped to the nearest one or left
    /// unassigned; Controller 1's eight switches, hard-wired to piHPSDR's
    /// toolbar there, get actions of their own.
    pub fn defaults(kind: ControllerKind) -> ControllerConfig {
        use MidiAction::*;
        let (encoders, switches): (Vec<EncoderConfig>, Vec<SwitchLine>) = match kind {
            ControllerKind::None => (
                vec![EncoderConfig { bottom: NO_ENC, top: NO_ENC, button: NO_SW }; MAX_ENCODERS],
                vec![NO_SW; MAX_SWITCHES],
            ),
            ControllerKind::Controller1 => (
                vec![
                    EncoderConfig { bottom: enc(true, 20, 26, Some(AfGain), false), top: NO_ENC, button: sw(true, 25, Some(BandUp)) },
                    EncoderConfig { bottom: enc(true, 16, 19, Some(AgcGain), false), top: NO_ENC, button: sw(true, 8, Some(BandStack)) },
                    EncoderConfig { bottom: enc(true, 4, 21, Some(TxDrive), false), top: NO_ENC, button: sw(true, 7, Some(ModeUp)) },
                    EncoderConfig { bottom: enc(true, 18, 17, Some(VfoTune), false), top: NO_ENC, button: NO_SW },
                    EncoderConfig { bottom: NO_ENC, top: NO_ENC, button: NO_SW },
                ],
                {
                    let mut s = vec![
                        sw(true, 27, Some(Mox)),
                        sw(true, 13, Some(Tune)),
                        sw(true, 12, Some(BandDown)),
                        sw(true, 6, Some(BandUp)),
                        sw(true, 5, Some(ModeDown)),
                        sw(true, 24, Some(ModeUp)),
                        sw(true, 23, Some(NoiseReductionCycle)),
                        sw(true, 22, Some(NoiseBlankerCycle)),
                    ];
                    s.resize(MAX_SWITCHES, NO_SW);
                    s
                },
            ),
            ControllerKind::Controller2V1 => (
                vec![
                    EncoderConfig { bottom: enc(true, 20, 26, Some(AfGain), false), top: NO_ENC, button: sw(true, 22, Some(BandUp)) },
                    EncoderConfig { bottom: enc(true, 4, 21, Some(AgcGain), false), top: NO_ENC, button: sw(true, 27, Some(BandStack)) },
                    EncoderConfig { bottom: enc(true, 16, 19, Some(FilterWidth), false), top: NO_ENC, button: sw(true, 23, Some(ModeUp)) },
                    EncoderConfig { bottom: enc(true, 25, 8, Some(RitAdjust), false), top: NO_ENC, button: sw(true, 24, Some(RitClear)) },
                    EncoderConfig { bottom: enc(true, 18, 17, Some(VfoTune), false), top: NO_ENC, button: NO_SW },
                ],
                i2c_switches(&[
                    Some(Mox),
                    Some(Tune),
                    None, // PS
                    None, // Two Tone
                    Some(NoiseReductionCycle),
                    Some(VfoAtoB),
                    Some(VfoBtoA),
                    Some(ModeDown),
                    Some(BandDown),
                    Some(ModeUp),
                    Some(BandUp),
                    Some(XitToggle),
                    Some(NoiseBlankerCycle),
                    Some(SnbToggle),
                    None, // Lock
                    Some(CtunToggle),
                ]),
            ),
            ControllerKind::Controller2V2 => (
                vec![
                    // ENC2: AGC/AF gain (piHPSDR: RX1's), button RX1.
                    EncoderConfig {
                        bottom: enc(true, 5, 6, Some(AgcGain), true),
                        top: enc(true, 26, 20, Some(AfGain), true),
                        button: sw(true, 22, Some(BandStack)),
                    },
                    // ENC3: piHPSDR's RX2 gains, RX2.
                    EncoderConfig {
                        bottom: enc(true, 9, 7, Some(FilterWidth), true),
                        top: enc(true, 21, 4, Some(TxDrive), true),
                        button: sw(true, 27, Some(ModeUp)),
                    },
                    // ENC4: piHPSDR's diversity gain/phase, DIV.
                    EncoderConfig {
                        bottom: enc(true, 11, 10, Some(CwSpeed), true),
                        top: enc(true, 19, 16, Some(MicGain), true),
                        button: sw(true, 23, Some(DiversityToggle)),
                    },
                    // ENC5: XIT/RIT, piHPSDR's frequency menu.
                    EncoderConfig {
                        bottom: enc(true, 13, 12, Some(XitAdjust), true),
                        top: enc(true, 8, 25, Some(RitAdjust), true),
                        button: sw(true, 24, Some(RitClear)),
                    },
                    EncoderConfig { bottom: enc(true, 18, 17, Some(VfoTune), false), top: NO_ENC, button: NO_SW },
                ],
                i2c_switches(&[
                    Some(Mox),                 // GPB7 SW2
                    Some(Tune),                // GPB6 SW3
                    None,                      // GPB5 SW4 PS
                    None,                      // GPB4 SW5 Two Tone
                    Some(NoiseReductionCycle), // GPA3 SW6
                    Some(NoiseBlankerCycle),   // GPB3 SW14
                    Some(SnbToggle),           // GPB2 SW15
                    Some(XitToggle),           // GPA7 SW13
                    Some(BandUp),              // GPA6 SW12
                    Some(ModeUp),              // GPA5 SW11
                    Some(BandDown),            // GPA4 SW10
                    Some(ModeDown),            // GPA0 SW9
                    Some(VfoAtoB),             // GPA2 SW7
                    Some(VfoBtoA),             // GPA1 SW8
                    None,                      // GPB1 SW16 Lock
                    Some(CtunToggle),          // GPB0 SW17
                ]),
            ),
            // Encoder lines CLK (A) and DT (B); full-cycle (one detent a
            // cycle) mechanical encoders. Only what's fitted: the user adds
            // and removes encoders and switches.
            ControllerKind::Custom => (
                vec![
                    // Left: GPIO 17/27, push 22.
                    EncoderConfig { bottom: enc(true, 17, 27, Some(AfGain), false), top: NO_ENC, button: sw(true, 22, Some(BandStack)) },
                    // Right, the VFO knob: GPIO 23/24, push 25.
                    EncoderConfig {
                        bottom: EncoderLines { no_debounce: true, ..enc(true, 23, 24, Some(VfoTune), false) },
                        top: NO_ENC,
                        button: sw(true, 25, Some(VfoStepSizeUp)),
                    },
                ],
                // Left to right.
                vec![
                    sw(true, 5, Some(Mox)),
                    sw(true, 6, Some(Tune)),
                    sw(true, 13, Some(BandDown)),
                    sw(true, 19, Some(BandUp)),
                    sw(true, 26, Some(ModeUp)),
                ],
            ),
            ControllerKind::G2V1Panel => (
                vec![
                    EncoderConfig {
                        bottom: enc(true, 5, 6, Some(TxDrive), true),
                        top: enc(true, 26, 20, Some(MicGain), true),
                        button: NO_SW_AT(22),
                    },
                    EncoderConfig {
                        bottom: enc(true, 9, 7, Some(AgcGain), true),
                        top: enc(true, 21, 4, Some(AfGain), true),
                        button: NO_SW_AT(27),
                    },
                    EncoderConfig {
                        bottom: enc(true, 11, 10, Some(FilterWidth), true),
                        top: enc(true, 19, 16, Some(CwSpeed), true),
                        button: sw(true, 23, Some(DiversityToggle)),
                    },
                    EncoderConfig {
                        bottom: enc(true, 13, 12, Some(XitAdjust), true),
                        top: enc(true, 8, 25, Some(RitAdjust), true),
                        button: sw(true, 24, Some(RitClear)),
                    },
                    EncoderConfig { bottom: enc(true, 18, 17, Some(VfoTune), false), top: NO_ENC, button: NO_SW },
                ],
                i2c_switches(&[
                    Some(XitToggle),       // GPB7 SW22
                    Some(RitToggle),       // GPB6 SW21
                    None,                  // GPB5 SW20 Function
                    Some(Split),           // GPB4 SW19
                    None,                  // GPA3 SW9 Lock
                    Some(VfoBtoA),         // GPB3 SW18
                    Some(VfoAtoB),         // GPB2 SW17
                    Some(ModeDown),        // GPA7 SW13
                    Some(BandUp),          // GPA6 SW12
                    Some(FilterWidthUp),   // GPA5 SW11
                    Some(ModeUp),          // GPA4 SW10
                    Some(Mox),             // GPA0 SW6
                    Some(CtunToggle),      // GPA2 SW8
                    Some(Tune),            // GPA1 SW7
                    Some(BandDown),        // GPB1 SW16
                    Some(FilterWidthDown), // GPB0 SW15
                ]),
            ),
            ControllerKind::G2UltraPanel => g2_ultra_defaults(),
        };
        ControllerConfig {
            kind,
            encoders,
            switches,
            i2c_device: "/dev/i2c-1".to_string(),
            i2c_address: 0x20,
            i2c_irq_pin: 15,
            serial_device: String::new(),
        }
    }

    /// Reads `path` (controller.json); the default (no controller) if
    /// there's none.
    pub fn load(path: Option<&std::path::Path>) -> ControllerConfig {
        let text = path.and_then(|p| std::fs::read_to_string(p).ok());
        let mut cfg = text
            .as_deref()
            .and_then(|s| serde_json::from_str::<ControllerConfig>(s).ok())
            .unwrap_or_default();
        let (encoders, switches) = cfg.kind.sizes();
        if cfg.kind.is_custom() {
            // Controller 3 went by the action: its VFO knob wasn't
            // debounced. Keep it so (see EncoderLines::no_debounce).
            if text.as_deref().is_some_and(|t| t.contains("\"Controller3\"")) {
                for l in cfg.encoders.iter_mut().flat_map(|e| [&mut e.bottom, &mut e.top]) {
                    l.no_debounce = matches!(l.action, Some(MidiAction::VfoTune) | Some(MidiAction::VfoBTune));
                }
            }
            // As many as are set up. A file saved as Controller 3 held 5
            // encoders and 16 switches, the unused ones off: drop those.
            cfg.encoders.retain(|e| e.bottom.enabled);
            cfg.switches.retain(|s| s.enabled);
            cfg.encoders.truncate(encoders);
            cfg.switches.truncate(switches);
        } else {
            cfg.encoders.resize(encoders, EncoderConfig { bottom: NO_ENC, top: NO_ENC, button: NO_SW });
            cfg.switches.resize(switches, NO_SW);
        }
        cfg
    }

    /// Every GPIO line in use: encoders, their buttons and the switches
    /// (GPIO ones), and the MCP23017's interrupt line.
    pub fn used_pins(&self) -> std::collections::HashSet<u32> {
        let mut used = std::collections::HashSet::new();
        for e in &self.encoders {
            for l in [&e.bottom, &e.top] {
                if l.enabled {
                    used.insert(l.pin_a);
                    used.insert(l.pin_b);
                }
            }
            if e.button.enabled {
                used.insert(e.button.pin);
            }
        }
        if self.kind.uses_i2c() {
            used.insert(self.i2c_irq_pin);
        } else {
            used.extend(self.switches.iter().filter(|s| s.enabled).map(|s| s.pin));
        }
        used
    }

    /// GPIO lines used by more than one input, to point out in the tab.
    pub fn duplicate_pins(&self) -> Vec<u32> {
        let mut seen = std::collections::HashMap::<u32, usize>::new();
        let mut note = |p: u32| *seen.entry(p).or_default() += 1;
        for e in &self.encoders {
            for l in [&e.bottom, &e.top] {
                if l.enabled {
                    note(l.pin_a);
                    note(l.pin_b);
                }
            }
            if e.button.enabled {
                note(e.button.pin);
            }
        }
        if !self.kind.uses_i2c() {
            for s in self.switches.iter().filter(|s| s.enabled) {
                note(s.pin);
            }
        }
        let mut dups: Vec<u32> = seen.into_iter().filter(|&(_, n)| n > 1).map(|(p, _)| p).collect();
        dups.sort();
        dups
    }

    /// The first GPIO line, in CUSTOM_PIN_ORDER, not in `used`; taken (added
    /// to `used`). Any line if every one is used: the tab then shows it twice.
    pub fn take_free_pin(used: &mut std::collections::HashSet<u32>) -> u32 {
        let pin = CUSTOM_PIN_ORDER.iter().copied().find(|p| !used.contains(p)).unwrap_or(CUSTOM_PIN_ORDER[0]);
        used.insert(pin);
        pin
    }

    /// Custom: sets the number of encoders and switches, adding new ones on
    /// free GPIO lines (a single encoder with no push button, a switch) with
    /// no action, or removing the last ones.
    pub fn set_custom_counts(&mut self, encoders: usize, switches: usize) {
        let mut used = self.used_pins();
        self.encoders.truncate(encoders.min(MAX_CUSTOM_ENCODERS));
        while self.encoders.len() < encoders.min(MAX_CUSTOM_ENCODERS) {
            let a = Self::take_free_pin(&mut used);
            let b = Self::take_free_pin(&mut used);
            self.encoders.push(EncoderConfig { bottom: enc(true, a, b, None, false), top: NO_ENC, button: NO_SW });
        }
        self.switches.truncate(switches.min(MAX_CUSTOM_SWITCHES));
        while self.switches.len() < switches.min(MAX_CUSTOM_SWITCHES) {
            let pin = Self::take_free_pin(&mut used);
            self.switches.push(sw(true, pin, None));
        }
    }

    pub fn save(&self, path: Option<&std::path::Path>) {
        let Some(path) = path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if let Err(e) = std::fs::write(path, json) {
                eprintln!("controller: couldn't save {}: {e}", path.display());
            }
        }
    }

    /// The parts that need the hardware set up again when they change:
    /// everything but the actions and sensitivities.
    pub fn hardware(&self) -> impl PartialEq {
        let enc = |e: &EncoderLines| (e.enabled, e.pin_a, e.pin_b, e.half_step, e.no_debounce);
        (
            self.kind,
            self.encoders.iter().map(|e| (enc(&e.bottom), enc(&e.top), e.button.enabled, e.button.pin)).collect::<Vec<_>>(),
            self.switches.iter().map(|s| (s.enabled, s.pin)).collect::<Vec<_>>(),
            self.i2c_device.clone(),
            self.i2c_address,
            self.i2c_irq_pin,
            self.serial_device.clone(),
        )
    }
}

/// The G2 Ultra panel's default actions, by its prints. Those with no
/// action here (the second receiver's, MULTI, Two Tone, ATU, Lock, 60m,
/// LF/HF) are left for the user to assign.
fn g2_ultra_defaults() -> (Vec<EncoderConfig>, Vec<SwitchLine>) {
    use MidiAction::*;
    let dual = |inner: Option<MidiAction>, outer: Option<MidiAction>| EncoderConfig {
        bottom: enc(true, 0, 0, inner, false),
        top: enc(true, 0, 0, outer, false),
        button: NO_SW,
    };
    let encoders = vec![
        dual(None, None),                          // RX2 AF/AGC
        dual(Some(AfGain), Some(AgcGain)),         // RX1 AF/AGC
        dual(None, Some(TxDrive)),                 // DRIVE/MULTI
        dual(Some(RitAdjust), Some(RfAttenuation)), // RIT/ATTN
        dual(Some(FilterWidth), None),             // MULTI 2
        dual(None, None),                          // MULTI 2 (shift)
        EncoderConfig { bottom: enc(true, 0, 0, Some(VfoTune), false), top: NO_ENC, button: NO_SW },
    ];
    let mut switches = vec![NO_SW; G2_ULTRA_BUTTONS];
    for (n, s) in switches.iter_mut().enumerate() {
        if g2_ultra_button_name(n).is_some() {
            s.enabled = true;
        }
    }
    for (n, action) in [
        (5, TwoTone),
        (6, Tune),
        (7, Mox),
        (8, CtunToggle),
        (10, VfoSwap),
        (11, RitToggle),
        (12, RitClear),
        (14, ModeUp),
        (15, FilterWidthUp),
        (16, BandUp),
        (17, ModeDown),
        (18, FilterWidthDown),
        (19, BandDown),
        (20, VfoAtoB),
        (21, VfoBtoA),
        (22, Split),
        (23, SnbToggle),
        (24, NoiseBlankerCycle),
        (25, NoiseReductionCycle),
        (27, Band160m),
        (28, Band80m),
        (30, Band40m),
        (31, Band30m),
        (32, Band20m),
        (33, Band17m),
        (34, Band15m),
        (35, Band12m),
        (36, Band10m),
        (37, Band6m),
        (41, DiversityToggle),
    ] {
        switches[n].action = Some(action);
    }
    (encoders, switches)
}

/// A disabled button that still says which line piHPSDR wires it to.
#[allow(non_snake_case)]
fn NO_SW_AT(pin: u32) -> SwitchLine {
    sw(true, pin, None)
}

fn i2c_switches(actions: &[Option<MidiAction>; MAX_SWITCHES]) -> Vec<SwitchLine> {
    actions.iter().map(|&a| sw(false, 0, a)).collect()
}

/// The MCP23017 input (bit in its 16-bit A/B register pair: GPA0-7 low
/// byte, GPB0-7 high byte) of each of the 16 switches, in piHPSDR's order
/// (i2c.c's i2c_sw[]).
pub const I2C_SWITCH_BITS: [u16; MAX_SWITCHES] = [
    0x8000, 0x4000, 0x2000, 0x1000, 0x0008, 0x0800, 0x0400, 0x0080, 0x0040, 0x0020, 0x0010, 0x0001, 0x0004,
    0x0002, 0x0200, 0x0100,
];

/// The board's name for each MCP23017 input, e.g. "GPB7".
pub fn i2c_switch_pin_name(bit: u16) -> String {
    let n = bit.trailing_zeros();
    if n < 8 {
        format!("GPA{n}")
    } else {
        format!("GPB{}", n - 8)
    }
}

/// Which control produced an event; the main window looks up its action
/// in the current ControllerConfig, so changing an action needs no restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlId {
    EncoderBottom(usize),
    EncoderTop(usize),
    EncoderButton(usize),
    Switch(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerEvent {
    /// Encoder steps since the last report (100 ms), accelerated as
    /// piHPSDR does for a fast turn; positive clockwise.
    Turned(ControlId, i32),
    Pressed(ControlId),
    Released(ControlId),
}

impl ControllerConfig {
    /// The action bound to the control `id`, if any.
    pub fn action(&self, id: ControlId) -> Option<MidiAction> {
        match id {
            ControlId::EncoderBottom(i) => self.encoders.get(i)?.bottom.action,
            ControlId::EncoderTop(i) => self.encoders.get(i)?.top.action,
            ControlId::EncoderButton(i) => self.encoders.get(i)?.button.action,
            ControlId::Switch(i) => self.switches.get(i)?.action,
        }
    }

    pub fn sensitivity(&self, id: ControlId) -> f32 {
        match id {
            ControlId::EncoderBottom(i) => self.encoders.get(i).map_or(1.0, |e| e.bottom.sensitivity),
            ControlId::EncoderTop(i) => self.encoders.get(i).map_or(1.0, |e| e.top.sensitivity),
            _ => 1.0,
        }
    }

    pub fn clicks_per_step(&self, id: ControlId) -> u32 {
        match id {
            ControlId::EncoderBottom(i) => self.encoders.get(i).map_or(1, |e| e.bottom.clicks_per_step),
            ControlId::EncoderTop(i) => self.encoders.get(i).map_or(1, |e| e.top.clicks_per_step),
            _ => 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Encoder decoding -- piHPSDR's state table, unchanged.

const DIR_CW: u8 = 0x10;
const DIR_CCW: u8 = 0x20;

const R_START: u8 = 0x00;
const R_CW_FINAL: u8 = 0x01;
const R_CW_BEGIN: u8 = 0x02;
const R_CW_NEXT: u8 = 0x03;
const R_CCW_BEGIN: u8 = 0x04;
const R_CCW_FINAL: u8 = 0x05;
const R_CCW_NEXT: u8 = 0x06;
const R_START1: u8 = 0x07;
const R_START0: u8 = 0x08;
const R_CW_BEG1: u8 = 0x09;
const R_CW_BEG0: u8 = 0x0A;
const R_CCW_BEG1: u8 = 0x0B;
const R_CCW_BEG0: u8 = 0x0C;

/// [state][AB levels: 00, 10 (A only), 01 (B only), 11] -> next state, with
/// DIR_CW/DIR_CCW set on a completed step. "1" is a line pulled low (the
/// contact closed). See piHPSDR's gpio.c for the cycles this follows.
const ENCODER_STATE_TABLE: [[u8; 4]; 13] = [
    // Full cycle
    [R_START, R_CW_BEGIN, R_CCW_BEGIN, R_START],
    [R_CW_NEXT, R_START, R_CW_FINAL, R_START | DIR_CW],
    [R_CW_NEXT, R_CW_BEGIN, R_START, R_START],
    [R_CW_NEXT, R_CW_BEGIN, R_CW_FINAL, R_START],
    [R_CCW_NEXT, R_START, R_CCW_BEGIN, R_START],
    [R_CCW_NEXT, R_CCW_FINAL, R_START, R_START | DIR_CCW],
    [R_CCW_NEXT, R_CCW_FINAL, R_CCW_BEGIN, R_START],
    // Half cycles
    [R_START0, R_CW_BEG1, R_CCW_BEG1, R_START1],
    [R_START0, R_CCW_BEG0, R_CW_BEG0, R_START1],
    [R_START0 | DIR_CW, R_CW_BEG1, R_CW_BEG0, R_START1],
    [R_START0, R_CW_BEG1, R_CW_BEG0, R_START1 | DIR_CW],
    [R_START0 | DIR_CCW, R_CCW_BEG0, R_CCW_BEG1, R_START1],
    [R_START0, R_CCW_BEG0, R_CCW_BEG1, R_START1 | DIR_CCW],
];

/// One encoder's decoding state.
#[derive(Debug, Clone, Copy)]
pub struct EncoderState {
    a: u8,
    b: u8,
    state: u8,
    /// Steps not yet reported.
    pub pos: i32,
}

impl EncoderState {
    pub fn new(half_step: bool) -> EncoderState {
        EncoderState { a: 1, b: 1, state: if half_step { R_START1 } else { R_START }, pos: 0 }
    }

    fn step(&mut self) {
        let pins = ((self.b << 1) | self.a) as usize;
        self.state = ENCODER_STATE_TABLE[(self.state & 0x0F) as usize][pins];
        match self.state & 0x30 {
            DIR_CW => self.pos += 1,
            DIR_CCW => self.pos -= 1,
            _ => {}
        }
    }

    /// Line A changed: `level` 1 = pulled low (active).
    pub fn set_a(&mut self, level: u8) {
        self.a = level;
        self.step();
    }

    pub fn set_b(&mut self, level: u8) {
        self.b = level;
        self.step();
    }
}

/// HPSDR_CONTROLLER_TRACE set: log every GPIO edge and each encoder's
/// reported steps, to see what a knob that misbehaves is sending.
pub fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("HPSDR_CONTROLLER_TRACE").is_some())
}

/// piHPSDR's acceleration of a 100 ms step count: unchanged up to 20, then
/// growing about quadratically (50 -> 75, 100 -> 200, 400 -> 1800), so a
/// fast spin of the VFO knob covers ground.
pub fn accelerate(steps: i32) -> i32 {
    if steps > 20 {
        (steps * steps + 138 * steps - 776) / 117
    } else if steps < -20 {
        -(steps * steps - 138 * steps - 776) / 117
    } else {
        steps
    }
}

// ---------------------------------------------------------------------------
// Running the hardware (Linux).

#[cfg(target_os = "linux")]
pub use linux::Controller;

#[cfg(not(target_os = "linux"))]
pub struct Controller;

#[cfg(not(target_os = "linux"))]
impl Controller {
    pub fn start(_cfg: &ControllerConfig, _consumer: &str) -> Result<Controller, String> {
        Err("GPIO controllers are only supported on Linux (e.g. a Raspberry Pi)".to_string())
    }
    pub fn poll(&self) -> Vec<ControllerEvent> {
        Vec::new()
    }
    pub fn status(&self) -> String {
        String::new()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use gpiocdev::line::{Bias, EdgeDetection, EdgeKind, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// What a GPIO line does.
    #[derive(Debug, Clone, Copy)]
    enum LineRole {
        EncoderA(ControlId),
        EncoderB(ControlId),
        Button(ControlId),
        I2cIrq,
    }

    /// The running controller: a thread reading GPIO edges and one
    /// reporting encoder steps (and polling the MCP23017) every 100 ms.
    /// Dropping it stops both and releases the lines.
    pub struct Controller {
        stop: Arc<AtomicBool>,
        events: Receiver<ControllerEvent>,
        status: String,
        threads: Vec<JoinHandle<()>>,
    }

    impl Drop for Controller {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for t in self.threads.drain(..) {
                let _ = t.join();
            }
        }
    }

    impl Controller {
        /// `consumer`: the program's name, shown as the lines' user (e.g.
        /// by gpioinfo).
        pub fn start(cfg: &ControllerConfig, consumer: &str) -> Result<Controller, String> {
            if cfg.kind.uses_serial() {
                return Err(format!("The {} is run by hpsdr-rs on the radio's own computer", cfg.kind.label()));
            }
            let chip = find_gpio_chip()?;
            let mut roles: HashMap<u32, LineRole> = HashMap::new();
            let mut debounce: HashMap<u32, Duration> = HashMap::new();
            let mut encoders: HashMap<ControlId, EncoderState> = HashMap::new();
            let mut warnings = Vec::new();
            let mut add = |pin: u32, role: LineRole, bounce: Duration, warnings: &mut Vec<String>| {
                if roles.contains_key(&pin) {
                    warnings.push(format!("GPIO {pin} used twice"));
                } else {
                    roles.insert(pin, role);
                    debounce.insert(pin, bounce);
                }
            };
            // Push buttons: 50 ms. 25 ms (piHPSDR) let a release bounce
            // through as a second press on a real board.
            let button_bounce = Duration::from_millis(50);
            for (i, e) in cfg.encoders.iter().enumerate() {
                for (lines, id) in [(&e.bottom, ControlId::EncoderBottom(i)), (&e.top, ControlId::EncoderTop(i))] {
                    if !lines.enabled {
                        continue;
                    }
                    // The VFO encoder mustn't be debounced; 2 ms for the
                    // others (piHPSDR). See EncoderLines::no_debounce.
                    let no_debounce = if cfg.kind.is_custom() {
                        lines.no_debounce
                    } else {
                        lines.action == Some(MidiAction::VfoTune)
                    };
                    let bounce = if no_debounce {
                        Duration::ZERO
                    } else {
                        Duration::from_millis(2)
                    };
                    add(lines.pin_a, LineRole::EncoderA(id), bounce, &mut warnings);
                    add(lines.pin_b, LineRole::EncoderB(id), bounce, &mut warnings);
                    encoders.insert(id, EncoderState::new(lines.half_step));
                }
                if e.button.enabled {
                    add(e.button.pin, LineRole::Button(ControlId::EncoderButton(i)), button_bounce, &mut warnings);
                }
            }
            if !cfg.kind.uses_i2c() {
                for (i, s) in cfg.switches.iter().enumerate() {
                    if s.enabled {
                        add(s.pin, LineRole::Button(ControlId::Switch(i)), button_bounce, &mut warnings);
                    }
                }
            }
            let i2c = if cfg.kind.uses_i2c() {
                let mcp = Mcp23017::open(&cfg.i2c_device, cfg.i2c_address)?;
                add(cfg.i2c_irq_pin, LineRole::I2cIrq, Duration::from_millis(1), &mut warnings);
                Some(Arc::new(Mutex::new(mcp)))
            } else {
                None
            };
            if roles.is_empty() {
                return Err("No lines to read: no encoders or switches are enabled".to_string());
            }

            let mut builder = gpiocdev::Request::builder();
            builder.on_chip(&chip).with_consumer(consumer);
            for (&pin, &bounce) in &debounce {
                builder
                    .with_line(pin)
                    .as_input()
                    .with_bias(Bias::PullUp)
                    .with_edge_detection(EdgeDetection::BothEdges)
                    .with_debounce_period(bounce);
            }
            let request = builder.request().map_err(|e| {
                let busy = busy_lines(&chip, debounce.keys().copied());
                if busy.is_empty() {
                    format!(
                        "Couldn't open the GPIO lines on {}: {e} (in use by another program, or not in the \
                         'gpio' group?)",
                        chip.display()
                    )
                } else {
                    format!("Couldn't open the GPIO lines on {}: {}", chip.display(), busy)
                }
            })?;
            // Where each encoder line is now: low (contact closed) is 1.
            for (&pin, role) in &roles {
                let level = match request.value(pin) {
                    Ok(Value::Inactive) => 1,
                    _ => 0,
                };
                match role {
                    LineRole::EncoderA(id) => encoders.get_mut(id).map(|e| e.a = level),
                    LineRole::EncoderB(id) => encoders.get_mut(id).map(|e| e.b = level),
                    _ => None,
                };
            }

            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = channel();
            let encoders = Arc::new(Mutex::new(encoders));
            let mut threads = Vec::new();

            {
                let (stop, tx, encoders, i2c) = (stop.clone(), tx.clone(), encoders.clone(), i2c.clone());
                threads.push(
                    std::thread::Builder::new()
                        .name("controller-gpio".into())
                        .spawn(move || edge_thread(request, roles, encoders, i2c, tx, stop))
                        .map_err(|e| e.to_string())?,
                );
            }
            {
                let (stop, encoders) = (stop.clone(), encoders.clone());
                threads.push(
                    std::thread::Builder::new()
                        .name("controller-tick".into())
                        .spawn(move || tick_thread(encoders, i2c, tx, stop))
                        .map_err(|e| e.to_string())?,
                );
            }

            let mut status = format!(
                "Running: {} lines on {}{}",
                debounce.len(),
                chip.display(),
                if cfg.kind.uses_i2c() {
                    format!(", MCP23017 at 0x{:02X} on {}", cfg.i2c_address, cfg.i2c_device)
                } else {
                    String::new()
                }
            );
            if !warnings.is_empty() {
                status.push_str(&format!(" -- {}", warnings.join(", ")));
            }
            eprintln!("controller: {status}");
            Ok(Controller { stop, events: rx, status, threads })
        }

        /// Events since the last call.
        pub fn poll(&self) -> Vec<ControllerEvent> {
            self.events.try_iter().collect()
        }

        pub fn status(&self) -> String {
            self.status.clone()
        }
    }

    /// Which of `pins` something else already holds, and what: usually a
    /// kernel driver enabled in config.txt (SPI holds GPIO 7/8 as its chip
    /// selects, 1-Wire holds GPIO 4, ...). Empty if none or unreadable.
    fn busy_lines(chip: &std::path::Path, pins: impl Iterator<Item = u32>) -> String {
        let Ok(c) = gpiocdev::chip::Chip::from_path(chip) else { return String::new() };
        let mut pins: Vec<u32> = pins.collect();
        pins.sort_unstable();
        let mut busy = Vec::new();
        let mut spi = false;
        for pin in pins {
            let Ok(info) = c.line_info(pin) else { continue };
            if info.used {
                let who = if info.consumer.is_empty() { "the kernel".to_string() } else { info.consumer.clone() };
                spi |= who.to_ascii_lowercase().contains("spi");
                busy.push(format!("GPIO {pin} is in use by \"{who}\""));
            }
        }
        if busy.is_empty() {
            return String::new();
        }
        let mut s = busy.join(", ");
        if spi {
            s.push_str(
                ". SPI is enabled: turn it off (raspi-config, Interface Options, SPI, or remove \
                 dtparam=spi=on from /boot/firmware/config.txt) and reboot",
            );
        } else {
            s.push_str(". Turn off whatever uses those pins in /boot/firmware/config.txt and reboot");
        }
        s
    }

    /// The Pi's 40-pin header GPIO chip: labelled pinctrl-rp1 on a Pi 5,
    /// pinctrl-bcm2711/2835 on a Pi 4 or earlier (gpiochip4 or gpiochip0,
    /// depending on the kernel). Otherwise the first chip with 28+ lines.
    fn find_gpio_chip() -> Result<PathBuf, String> {
        let chips = gpiocdev::chip::chips().map_err(|e| format!("No GPIO chips: {e}"))?;
        let mut fallback = None;
        for path in chips {
            let Ok(info) = gpiocdev::chip::Chip::from_path(&path).and_then(|c| c.info()) else { continue };
            if info.label.starts_with("pinctrl-rp1") || info.label.starts_with("pinctrl-bcm") {
                return Ok(path);
            }
            if fallback.is_none() && info.num_lines >= 28 {
                fallback = Some(path);
            }
        }
        fallback.ok_or_else(|| "No Raspberry Pi GPIO chip found".to_string())
    }

    fn edge_thread(
        request: gpiocdev::Request,
        roles: HashMap<u32, LineRole>,
        encoders: Arc<Mutex<HashMap<ControlId, EncoderState>>>,
        i2c: Option<Arc<Mutex<Mcp23017>>>,
        tx: Sender<ControllerEvent>,
        stop: Arc<AtomicBool>,
    ) {
        while !stop.load(Ordering::Relaxed) {
            match request.wait_edge_event(Duration::from_millis(100)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    eprintln!("controller: GPIO wait failed: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
            let Ok(ev) = request.read_edge_event() else { continue };
            // Pulled-up lines: falling = contact closed = 1.
            let level = if ev.kind == EdgeKind::Falling { 1 } else { 0 };
            if trace() {
                let role = match roles.get(&ev.offset) {
                    Some(LineRole::EncoderA(id)) => format!("{id:?} A"),
                    Some(LineRole::EncoderB(id)) => format!("{id:?} B"),
                    Some(LineRole::Button(id)) => format!("{id:?}"),
                    _ => "?".to_string(),
                };
                eprintln!(
                    "controller trace: {:.3} ms GPIO {} {} ({role})",
                    ev.timestamp_ns as f64 / 1e6,
                    ev.offset,
                    if level == 1 { "closed" } else { "open" }
                );
            }
            match roles.get(&ev.offset) {
                Some(LineRole::EncoderA(id)) => {
                    if let Some(e) = encoders.lock().unwrap().get_mut(id) {
                        e.set_a(level);
                    }
                }
                Some(LineRole::EncoderB(id)) => {
                    if let Some(e) = encoders.lock().unwrap().get_mut(id) {
                        e.set_b(level);
                    }
                }
                Some(LineRole::Button(id)) => {
                    let _ = tx.send(if level == 1 { ControllerEvent::Pressed(*id) } else { ControllerEvent::Released(*id) });
                }
                Some(LineRole::I2cIrq) => {
                    if level == 1 {
                        if let Some(mcp) = &i2c {
                            mcp.lock().unwrap().service(&tx);
                        }
                    }
                }
                None => {}
            }
        }
    }

    /// Every 100 ms: report the encoders' steps (accelerated), and service
    /// the MCP23017 in case an interrupt was missed -- a pending one leaves
    /// its line low, so no further edge would come (piHPSDR).
    fn tick_thread(
        encoders: Arc<Mutex<HashMap<ControlId, EncoderState>>>,
        i2c: Option<Arc<Mutex<Mcp23017>>>,
        tx: Sender<ControllerEvent>,
        stop: Arc<AtomicBool>,
    ) {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            let turned: Vec<(ControlId, i32)> = encoders
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|(_, e)| e.pos != 0)
                .map(|(id, e)| (*id, std::mem::take(&mut e.pos)))
                .collect();
            for (id, steps) in turned {
                if trace() {
                    eprintln!("controller trace: {id:?} turned {steps:+}");
                }
                let _ = tx.send(ControllerEvent::Turned(id, accelerate(steps)));
            }
            if let Some(mcp) = &i2c {
                mcp.lock().unwrap().service(&tx);
            }
        }
    }

    /// The MCP23017 16-bit I/O expander, as piHPSDR sets it up: all 16
    /// pins inputs with pull-ups, inverted (a closed switch reads 1), an
    /// interrupt on any change, INTA/INTB mirrored and open-drain.
    struct Mcp23017 {
        fd: std::os::fd::OwnedFd,
        last_error: Option<String>,
    }

    const I2C_SLAVE: libc::c_ulong = 0x0703;
    const I2C_SMBUS: libc::c_ulong = 0x0720;
    const I2C_SMBUS_READ: u8 = 1;
    const I2C_SMBUS_WRITE: u8 = 0;
    const I2C_SMBUS_BYTE_DATA: u32 = 2;
    const I2C_SMBUS_WORD_DATA: u32 = 3;

    #[repr(C)]
    union I2cSmbusData {
        byte: u8,
        word: u16,
        block: [u8; 34],
    }

    #[repr(C)]
    struct I2cSmbusIoctlData {
        read_write: u8,
        command: u8,
        size: u32,
        data: *mut I2cSmbusData,
    }

    impl Mcp23017 {
        fn open(device: &str, address: u8) -> Result<Mcp23017, String> {
            use std::os::fd::{AsRawFd, FromRawFd};
            let path = std::ffi::CString::new(device).map_err(|e| e.to_string())?;
            // SAFETY: a plain open(2) of a NUL-terminated path.
            let raw = unsafe { libc::open(path.as_ptr(), libc::O_RDWR) };
            if raw < 0 {
                return Err(format!(
                    "Couldn't open {device}: {} (I2C enabled in raspi-config? in the 'i2c' group?)",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: `raw` is a file descriptor we just opened and own.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
            // SAFETY: I2C_SLAVE takes the 7-bit address as its argument.
            if unsafe { libc::ioctl(fd.as_raw_fd(), I2C_SLAVE as _, address as libc::c_ulong) } < 0 {
                return Err(format!("I2C address 0x{address:02X}: {}", std::io::Error::last_os_error()));
            }
            let mcp = Mcp23017 { fd, last_error: None };
            // piHPSDR's i2c_init(), register by register (IOCON.BANK = 0).
            for (reg, value) in [
                (0x0A, 0x44), // IOCON: MIRROR (INTA = INTB), ODR (open-drain INT)
                (0x0B, 0x44),
                (0x04, 0x00), // GPINTEN off while setting up
                (0x05, 0x00),
                (0x06, 0x00), // DEFVAL
                (0x07, 0x00),
                (0x14, 0x00), // OLAT
                (0x15, 0x00),
                (0x0C, 0xFF), // GPPU: pull-ups
                (0x0D, 0xFF),
                (0x02, 0xFF), // IPOL: inverted, a closed switch reads 1
                (0x03, 0xFF),
                (0x00, 0xFF), // IODIR: inputs
                (0x01, 0xFF),
                (0x08, 0x00), // INTCON: interrupt on any change
                (0x09, 0x00),
                (0x04, 0xFF), // GPINTEN: interrupts on
                (0x05, 0xFF),
            ] {
                mcp.write_byte(reg, value).map_err(|e| {
                    format!("No MCP23017 at 0x{address:02X} on {device} ({e}) -- is the controller connected?")
                })?;
            }
            // Clear anything pending.
            for _ in 0..10 {
                match mcp.read_word(0x0E) {
                    Ok(0) => break,
                    Ok(_) => {
                        let _ = mcp.read_word(0x10);
                    }
                    Err(_) => break,
                }
            }
            Ok(mcp)
        }

        fn smbus(&self, read_write: u8, command: u8, size: u32, data: &mut I2cSmbusData) -> std::io::Result<()> {
            use std::os::fd::AsRawFd;
            let mut args = I2cSmbusIoctlData { read_write, command, size, data };
            // SAFETY: I2C_SMBUS with a valid i2c_smbus_ioctl_data pointing
            // at a live i2c_smbus_data union.
            if unsafe { libc::ioctl(self.fd.as_raw_fd(), I2C_SMBUS as _, &mut args) } < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        fn write_byte(&self, reg: u8, value: u8) -> std::io::Result<()> {
            let mut data = I2cSmbusData { byte: value };
            self.smbus(I2C_SMBUS_WRITE, reg, I2C_SMBUS_BYTE_DATA, &mut data)
        }

        fn read_word(&self, reg: u8) -> std::io::Result<u16> {
            let mut data = I2cSmbusData { word: 0 };
            self.smbus(I2C_SMBUS_READ, reg, I2C_SMBUS_WORD_DATA, &mut data)?;
            // SAFETY: a WORD_DATA read fills `word`.
            Ok(unsafe { data.word })
        }

        /// Reports every switch that changed (INTF, register 0x0E/0x0F)
        /// with its level at the interrupt (INTCAP, 0x10/0x11, which also
        /// clears it), until nothing is pending -- i2c_interrupt().
        fn service(&mut self, tx: &Sender<ControllerEvent>) {
            for _ in 0..16 {
                let flags = match self.read_word(0x0E) {
                    Ok(f) => f,
                    Err(e) => {
                        let msg = e.to_string();
                        if self.last_error.as_deref() != Some(msg.as_str()) {
                            eprintln!("controller: MCP23017 read failed: {msg}");
                            self.last_error = Some(msg);
                        }
                        return;
                    }
                };
                self.last_error = None;
                if flags == 0 {
                    return;
                }
                let ints = self.read_word(0x10).unwrap_or(0);
                for (i, &bit) in I2C_SWITCH_BITS.iter().enumerate() {
                    if flags & bit != 0 {
                        let id = ControlId::Switch(i);
                        let _ = tx.send(if ints & bit != 0 { ControllerEvent::Pressed(id) } else { ControllerEvent::Released(id) });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clicks per step: three clicks a step each way, a turn back starting
    /// afresh, and the sensitivity on top.
    #[test]
    fn clicks_make_steps() {
        let mut cfg = ControllerConfig::defaults(ControllerKind::Controller2V2);
        let id = ControlId::EncoderBottom(0);
        cfg.encoders[0].bottom.clicks_per_step = 3;
        let mut t = TuneSteps::default();
        let got: Vec<i32> = (0..6).map(|_| t.steps(&cfg, id, 1, 1.0)).collect();
        assert_eq!(got, [0, 0, 1, 0, 0, 1]);
        // Two clicks up, then back: three clicks down for a step.
        assert_eq!((t.steps(&cfg, id, 1, 1.0), t.steps(&cfg, id, 1, 1.0)), (0, 0));
        let got: Vec<i32> = (0..3).map(|_| t.steps(&cfg, id, -1, 1.0)).collect();
        assert_eq!(got, [0, 0, -1]);
        // A fast turn in one go, and a sensitivity of 2.
        assert_eq!(t.steps(&cfg, id, 9, 1.0), 3);
        assert_eq!(t.steps(&cfg, id, 3, 2.0), 2);
        // The default, 1 click a step.
        cfg.encoders[0].bottom.clicks_per_step = 1;
        assert_eq!(t.steps(&cfg, id, -1, 1.0), -1);
    }

    /// Drives an encoder through A/B levels (1 = closed).
    fn turn(e: &mut EncoderState, levels: &[(u8, u8)]) {
        for &(a, b) in levels {
            if a != e.a {
                e.set_a(a);
            }
            if b != e.b {
                e.set_b(b);
            }
        }
    }

    #[test]
    fn full_cycle_encoder_counts_one_step_per_cycle_each_way() {
        let mut e = EncoderState::new(false);
        // Clockwise: 11 -> 10 -> 00 -> 01 -> 11 (A then B released, then A, B closed).
        turn(&mut e, &[(1, 0), (0, 0), (0, 1), (1, 1)]);
        assert_eq!(e.pos, 1);
        // Back: 11 -> 01 -> 00 -> 10 -> 11.
        turn(&mut e, &[(0, 1), (0, 0), (1, 0), (1, 1)]);
        assert_eq!(e.pos, 0);
        // Bounce on one line doesn't count.
        turn(&mut e, &[(1, 0), (1, 1), (1, 0), (1, 1)]);
        assert_eq!(e.pos, 0);
    }

    #[test]
    fn half_step_encoder_counts_each_half_cycle() {
        let mut e = EncoderState::new(true);
        turn(&mut e, &[(1, 0), (0, 0), (0, 1), (1, 1)]);
        assert_eq!(e.pos, 2);
        turn(&mut e, &[(0, 1), (0, 0)]);
        assert_eq!(e.pos, 1);
    }

    #[test]
    fn acceleration_matches_pihpsdr() {
        assert_eq!(accelerate(5), 5);
        assert_eq!(accelerate(-20), -20);
        assert_eq!(accelerate(100), (100 * 100 + 13800 - 776) / 117);
        assert_eq!(accelerate(-100), -accelerate(100));
    }

    #[test]
    fn every_controller_has_its_encoders_and_switches() {
        for kind in ControllerKind::ALL {
            let cfg = ControllerConfig::defaults(kind);
            let (encoders, switches) = kind.sizes();
            if kind.is_custom() {
                // As many as are fitted, up to the most.
                assert!(cfg.encoders.len() <= encoders && cfg.switches.len() <= switches);
                continue;
            }
            assert_eq!(cfg.encoders.len(), encoders, "{kind:?}");
            assert_eq!(cfg.switches.len(), switches, "{kind:?}");
        }
        // Every G2 Ultra default is on a button the panel has.
        let g2 = ControllerConfig::defaults(ControllerKind::G2UltraPanel);
        for (n, s) in g2.switches.iter().enumerate() {
            assert_eq!(s.enabled, g2_ultra_button_name(n).is_some(), "button {n}");
            assert!(s.enabled || s.action.is_none(), "button {n}");
        }
        // The MCP23017 switch bits are each used once.
        let mut all = 0u16;
        for bit in I2C_SWITCH_BITS {
            assert_eq!(all & bit, 0);
            all |= bit;
        }
        assert_eq!(all, 0xFFFF);
        assert_eq!(i2c_switch_pin_name(0x8000), "GPB7");
        assert_eq!(i2c_switch_pin_name(0x0001), "GPA0");
    }

    /// The Custom controller's starting lines (John's board), each used once.
    #[test]
    fn custom_starting_lines() {
        let cfg = ControllerConfig::defaults(ControllerKind::Custom);
        assert_eq!((cfg.encoders.len(), cfg.switches.len()), (2, 5));
        let e = &cfg.encoders;
        assert_eq!((e[0].bottom.pin_a, e[0].bottom.pin_b, e[0].button.pin), (17, 27, 22));
        assert_eq!((e[1].bottom.pin_a, e[1].bottom.pin_b, e[1].button.pin), (23, 24, 25));
        assert_eq!(e[1].bottom.action, Some(MidiAction::VfoTune));
        assert!(e[1].bottom.no_debounce && !e[0].bottom.no_debounce);
        let buttons: Vec<u32> = cfg.switches.iter().filter(|s| s.enabled).map(|s| s.pin).collect();
        assert_eq!(buttons, [5, 6, 13, 19, 26]);
        let mut pins: Vec<u32> = e.iter().flat_map(|e| [&e.bottom, &e.top]).filter(|l| l.enabled).flat_map(|l| [l.pin_a, l.pin_b]).collect();
        pins.extend(e.iter().filter(|e| e.button.enabled).map(|e| e.button.pin));
        pins.extend(buttons);
        let n = pins.len();
        pins.sort();
        pins.dedup();
        assert_eq!(pins.len(), n);
        assert!(!ControllerKind::Custom.uses_i2c() && cfg.duplicate_pins().is_empty());
    }

    /// Adding encoders and switches takes free lines; removing drops the
    /// last ones.
    #[test]
    fn custom_counts() {
        let mut cfg = ControllerConfig::defaults(ControllerKind::Custom);
        cfg.set_custom_counts(3, 7);
        assert_eq!((cfg.encoders.len(), cfg.switches.len()), (3, 7));
        // 4 is the first line not already used; then 7, 8, 9.
        assert_eq!((cfg.encoders[2].bottom.pin_a, cfg.encoders[2].bottom.pin_b), (4, 7));
        assert_eq!((cfg.switches[5].pin, cfg.switches[6].pin), (8, 9));
        assert!(cfg.duplicate_pins().is_empty());
        assert_eq!(cfg.encoders[2].bottom.action, None);
        cfg.set_custom_counts(1, 0);
        assert_eq!((cfg.encoders.len(), cfg.switches.len()), (1, 0));
        assert_eq!(cfg.encoders[0].bottom.action, Some(MidiAction::AfGain));
        cfg.switches = vec![sw(true, 17, None)];
        assert_eq!(cfg.duplicate_pins(), [17]);
    }

    /// A file saved when it was Controller 3 (5 encoders, 16 switches, the
    /// unused ones off) loads as Custom with only what's fitted.
    #[test]
    fn controller_3_file_loads_as_custom() {
        let mut old = ControllerConfig::defaults(ControllerKind::Custom);
        // Controller 3 had no such setting: its VFO knob went by the action.
        old.encoders[1].bottom.no_debounce = false;
        old.encoders.resize(MAX_ENCODERS, EncoderConfig { bottom: NO_ENC, top: NO_ENC, button: NO_SW });
        old.switches.resize(MAX_SWITCHES, NO_SW);
        let json = serde_json::to_string(&old).unwrap().replace("\"Custom\"", "\"Controller3\"");
        assert!(json.contains("Controller3"));
        let dir = std::env::temp_dir().join(format!("hpsdr-controller-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("controller.json");
        std::fs::write(&path, json).unwrap();
        let cfg = ControllerConfig::load(Some(&path));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(cfg.kind, ControllerKind::Custom);
        assert_eq!((cfg.encoders.len(), cfg.switches.len()), (2, 5));
        assert!(cfg.encoders[1].bottom.no_debounce && !cfg.encoders[0].bottom.no_debounce);
    }
}
