//! The ANAN G2 Ultra (G2 MkII) front panel: a microcontroller on a serial
//! line to the radio's own computer, which reports its knobs and buttons
//! as ANDROMEDA CAT commands and lights its LEDs on command.
//!
//! Ported from piHPSDR (rigctl.c's ZZZ commands and andromeda_handler,
//! radio.c's G2 serial port list, g2panel.c; Christoph van Wüllen DL1YCF,
//! GPL-3.0-or-later). Only the G2 Ultra (ANDROMEDA type 5) is handled.
//!
//! From the panel:
//! - `ZZZSttHHsss;` its type, hardware and software version (asked for
//!   with `ZZZS;` until it answers).
//! - `ZZZEppt;` encoder `pp` (1-12; 51-62 the same, counter-clockwise)
//!   turned `t` ticks.
//! - `ZZZPppv;` button `pp` released (v=0), pressed (1) or held (2).
//! - `ZZZUtt;` / `ZZZDtt;` the VFO knob turned up / down `tt` ticks in
//!   20 ms (480 ticks a turn).
//!
//! To the panel: `ZZZIllv;` LED `ll` off (0) or on (1).
//!
//! Its knobs and buttons become controller::ControllerEvents for the same
//! Settings -> Controller bindings as the GPIO panels (ControllerKind::
//! G2UltraPanel): encoders 0-5 are its dual knobs, 6 the VFO, and switch
//! `n` its button `n`.

use crate::controller::{
    ControlId, ControllerConfig, ControllerEvent, G2_ULTRA_BUTTONS, G2_ULTRA_ENCODERS, G2_ULTRA_VFO_ENCODER,
};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Where the G2's panel is, in piHPSDR's order, with its baud rate.
const PORTS: [(&str, u32); 5] = [
    ("/dev/serial/by-id/g2-front-9600", 9600),
    ("/dev/serial/by-id/g2-front-115200", 115_200),
    ("/dev/ttyAMA1", 9600),
    ("/dev/ttyS3", 9600),
    ("/dev/ttyS7", 115_200),
];

/// The G2 Ultra, as its ZZZS reply gives it.
const G2_ULTRA_TYPE: u32 = 5;

/// piHPSDR's VFO speed-up: ticks in one ZZZU/ZZZD (20 ms) to VFO steps.
/// Unchanged up to 1 turn a second, doubled at 2 and quadrupled at 3; over
/// 30 ticks, times 4 (the last entry).
const VFO_SPEEDUP: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 14, 17, 19, 22, 25, 29, 33, 38, 43, 48, 54, 61, 69, 77, 85, 95, 105,
    116, 128, 4,
];

/// What the panel's LEDs show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct G2Leds {
    pub mox: bool,
    pub tune: bool,
    /// LED 3, beside the 2TONE button. piHPSDR lights it for
    /// PureSignal; REAL REPORT (G2 Ultra tester): with PS on it looked
    /// like a 2 Tone lamp stuck on, so here it shows the two-tone test.
    pub two_tone: bool,
    pub rit: bool,
    pub xit: bool,
    /// VFO A's receiver is the active one.
    pub rx1: bool,
    pub lock: bool,
}

impl G2Leds {
    /// As one bit per LED number (the G2 Ultra's: 1 MOX, 2 TUNE, 3 2TONE
    /// (piHPSDR: PS), 4 ATU, 6 RIT, 7 XIT, 8 RX1, 9 LOCK).
    fn bits(self) -> u16 {
        let mut b = 0u16;
        for (led, on) in [
            (1, self.mox),
            (2, self.tune),
            (3, self.two_tone),
            (6, self.rit),
            (7, self.xit),
            (8, self.rx1),
            (9, self.lock),
        ] {
            if on {
                b |= 1 << led;
            }
        }
        b
    }
}

/// The LEDs this program sets (the rest stay off). ATU (4) is included
/// so it's turned off.
const LEDS: [u16; 8] = [1, 2, 3, 4, 6, 7, 8, 9];

/// The running panel: a thread reading the serial line and setting the
/// LEDs. Dropping it stops the thread and closes the port.
pub struct G2Panel {
    stop: Arc<AtomicBool>,
    leds: Arc<AtomicU16>,
    events: Receiver<ControllerEvent>,
    status: String,
    thread: Option<JoinHandle<()>>,
}

impl Drop for G2Panel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl G2Panel {
    /// Opens the panel's serial port: `cfg.serial_device` at 9600 baud, or
    /// the first of PORTS that exists.
    pub fn start(cfg: &ControllerConfig) -> Result<G2Panel, String> {
        let (port, baud) = if cfg.serial_device.trim().is_empty() {
            PORTS
                .iter()
                .find_map(|&(p, baud)| std::fs::canonicalize(p).ok().map(|real| (real.display().to_string(), baud)))
                .ok_or_else(|| {
                    format!(
                        "No G2 Ultra panel serial port found (looked for {}). Set the port below if it's elsewhere.",
                        PORTS.iter().map(|p| p.0).collect::<Vec<_>>().join(", ")
                    )
                })?
        } else {
            (cfg.serial_device.trim().to_string(), 9600)
        };
        let serial = serialport::new(&port, baud)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::None)
            .timeout(Duration::from_millis(20))
            .open()
            .map_err(|e| format!("Couldn't open {port}: {e} (is your user in the 'dialout' group?)"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let leds = Arc::new(AtomicU16::new(0));
        let (tx, rx) = channel();
        let thread = {
            let (stop, leds) = (stop.clone(), leds.clone());
            std::thread::Builder::new()
                .name("g2-panel".into())
                .spawn(move || run(serial, tx, leds, stop))
                .map_err(|e| e.to_string())?
        };
        let status = format!("Running: G2 Ultra panel on {port} at {baud} baud");
        eprintln!("g2panel: {status}");
        Ok(G2Panel { stop, leds, events: rx, status, thread: Some(thread) })
    }

    /// Events since the last call.
    pub fn poll(&self) -> Vec<ControllerEvent> {
        self.events.try_iter().collect()
    }

    pub fn status(&self) -> String {
        self.status.clone()
    }

    /// What the LEDs should show; sent to the panel when it changes.
    pub fn set_leds(&self, leds: G2Leds) {
        self.leds.store(leds.bits(), Ordering::Relaxed);
    }
}

/// The panel's state as the reading thread keeps it.
struct Panel {
    /// The panel's ZZZS type, once it has answered.
    kind: Option<u32>,
    /// The last button state (piHPSDR keeps one for the whole panel).
    last_v: u8,
    /// Commands not handled, logged once each.
    unknown_logged: std::collections::HashSet<String>,
}

fn run(mut serial: Box<dyn serialport::SerialPort>, tx: Sender<ControllerEvent>, leds: Arc<AtomicU16>, stop: Arc<AtomicBool>) {
    // An Arduino resets when its port is opened, and stays in its boot
    // loader for about half a second (piHPSDR waits 0.7 s).
    std::thread::sleep(Duration::from_millis(700));
    let mut panel = Panel { kind: None, last_v: 0, unknown_logged: Default::default() };
    let mut line = Vec::<u8>::new();
    let mut buf = [0u8; 64];
    // Bits of the LEDs as last sent; None until first sent.
    let mut sent: Option<u16> = None;
    let mut last_ask = Instant::now() - Duration::from_secs(1);
    let mut last_error: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        match serial.read(&mut buf) {
            Ok(n) => {
                last_error = None;
                for &b in &buf[..n] {
                    if b == b';' {
                        let cmd = String::from_utf8_lossy(&line).trim().to_string();
                        line.clear();
                        handle(&cmd, &mut panel, &tx);
                    } else if line.len() < 64 {
                        line.push(b);
                    } else {
                        // Noise with no ';': start again.
                        line.clear();
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => {
                let msg = e.to_string();
                if last_error.as_deref() != Some(msg.as_str()) {
                    eprintln!("g2panel: read failed: {msg}");
                    last_error = Some(msg);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let mut out = String::new();
        match panel.kind {
            // Ask what it is every 0.5 s until it says.
            None => {
                if last_ask.elapsed() >= Duration::from_millis(500) {
                    out.push_str("ZZZS;");
                    last_ask = Instant::now();
                }
            }
            Some(G2_ULTRA_TYPE) => {
                let want = leds.load(Ordering::Relaxed);
                for led in LEDS {
                    let on = want & (1 << led) != 0;
                    if sent.is_none_or(|s| (s & (1 << led) != 0) != on) {
                        out.push_str(&format!("ZZZI{led:02}{};", on as u8));
                    }
                }
                sent = Some(want);
            }
            Some(_) => {}
        }
        if !out.is_empty() {
            if let Err(e) = serial.write_all(out.as_bytes()) {
                let msg = e.to_string();
                if last_error.as_deref() != Some(msg.as_str()) {
                    eprintln!("g2panel: write failed: {msg}");
                    last_error = Some(msg);
                }
            }
        }
    }
}

/// Two decimal digits at `i` of `cmd`.
fn two_digits(cmd: &[u8], i: usize) -> Option<u32> {
    let d = |b: u8| b.is_ascii_digit().then(|| (b - b'0') as u32);
    Some(d(*cmd.get(i)?)? * 10 + d(*cmd.get(i + 1)?)?)
}

/// One command from the panel, without its ';'.
fn handle(cmd: &str, panel: &mut Panel, tx: &Sender<ControllerEvent>) {
    for ev in parse(cmd, panel) {
        let _ = tx.send(ev);
    }
}

fn parse(cmd: &str, panel: &mut Panel) -> Vec<ControllerEvent> {
    let b = cmd.as_bytes();
    let mut events = Vec::new();
    match cmd.get(..4) {
        Some("ZZZS") if b.len() == 11 => {
            let Some(kind) = two_digits(b, 4) else { return events };
            eprintln!("g2panel: panel type {kind}, hardware {}, software {}", &cmd[6..8], &cmd[8..11]);
            if kind != G2_ULTRA_TYPE {
                eprintln!("g2panel: only the G2 Ultra panel (type {G2_ULTRA_TYPE}) is supported; ignoring it");
            }
            panel.kind = Some(kind);
        }
        _ if panel.kind != Some(G2_ULTRA_TYPE) => {}
        Some("ZZZE") if b.len() == 7 => {
            let (Some(mut p), Some(t)) = (two_digits(b, 4), (b[6] as char).to_digit(10)) else { return events };
            let mut ticks = t as i32;
            if p > 50 {
                p -= 50;
                ticks = -ticks;
            }
            let k = (p as usize).wrapping_sub(1) / 2;
            if ticks != 0 && (1..=12).contains(&p) && k < G2_ULTRA_ENCODERS {
                let id = if p % 2 == 1 { ControlId::EncoderBottom(k) } else { ControlId::EncoderTop(k) };
                events.push(ControllerEvent::Turned(id, ticks));
            }
        }
        Some("ZZZP") if b.len() == 7 => {
            let (Some(p), Some(v)) = (two_digits(b, 4), (b[6] as char).to_digit(10)) else { return events };
            let v = v as u8;
            let last = std::mem::replace(&mut panel.last_v, v);
            let id = ControlId::Switch(p as usize);
            if (p as usize) < G2_ULTRA_BUTTONS {
                // 0 -> 1 pressed; 1 -> 0 or (after a hold) 2 -> 0 released.
                if last == 0 && v == 1 {
                    events.push(ControllerEvent::Pressed(id));
                } else if last != 0 && v == 0 {
                    events.push(ControllerEvent::Released(id));
                }
            }
        }
        Some(dir @ ("ZZZU" | "ZZZD")) if b.len() == 6 => {
            let Some(ticks) = two_digits(b, 4) else { return events };
            let steps = if ticks <= 30 {
                VFO_SPEEDUP[ticks as usize] as i32
            } else {
                ticks as i32 * VFO_SPEEDUP[31] as i32
            };
            let steps = if dir == "ZZZD" { -steps } else { steps };
            if steps != 0 {
                events.push(ControllerEvent::Turned(ControlId::EncoderBottom(G2_ULTRA_VFO_ENCODER), steps));
            }
        }
        _ => {
            if panel.unknown_logged.len() < 50 && panel.unknown_logged.insert(cmd.to_string()) {
                eprintln!("g2panel: unhandled command from the panel: {cmd};");
            }
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ultra() -> Panel {
        Panel { kind: Some(G2_ULTRA_TYPE), last_v: 0, unknown_logged: Default::default() }
    }

    #[test]
    fn identifies_and_ignores_until_it_has() {
        let mut p = Panel { kind: None, last_v: 0, unknown_logged: Default::default() };
        assert!(parse("ZZZP071", &mut p).is_empty());
        assert!(parse("ZZZS0501123", &mut p).is_empty());
        assert_eq!(p.kind, Some(5));
        assert_eq!(parse("ZZZP071", &mut p), [ControllerEvent::Pressed(ControlId::Switch(7))]);
    }

    #[test]
    fn encoders_and_vfo() {
        let mut p = ultra();
        assert_eq!(parse("ZZZE033", &mut p), [ControllerEvent::Turned(ControlId::EncoderBottom(1), 3)]);
        assert_eq!(parse("ZZZE542", &mut p), [ControllerEvent::Turned(ControlId::EncoderTop(1), -2)]);
        assert_eq!(parse("ZZZE121", &mut p), [ControllerEvent::Turned(ControlId::EncoderTop(5), 1)]);
        assert!(parse("ZZZE130", &mut p).is_empty());
        let vfo = ControlId::EncoderBottom(G2_ULTRA_VFO_ENCODER);
        assert_eq!(parse("ZZZU05", &mut p), [ControllerEvent::Turned(vfo, 5)]);
        assert_eq!(parse("ZZZD19", &mut p), [ControllerEvent::Turned(vfo, -38)]);
        assert_eq!(parse("ZZZU40", &mut p), [ControllerEvent::Turned(vfo, 160)]);
    }

    #[test]
    fn button_press_hold_release() {
        let mut p = ultra();
        let id = ControlId::Switch(16);
        assert_eq!(parse("ZZZP161", &mut p), [ControllerEvent::Pressed(id)]);
        assert_eq!(parse("ZZZP160", &mut p), [ControllerEvent::Released(id)]);
        // A long press: pressed, held, released.
        assert_eq!(parse("ZZZP071", &mut p), [ControllerEvent::Pressed(ControlId::Switch(7))]);
        assert!(parse("ZZZP072", &mut p).is_empty());
        assert_eq!(parse("ZZZP070", &mut p), [ControllerEvent::Released(ControlId::Switch(7))]);
    }

    #[test]
    fn led_bits() {
        let leds = G2Leds { mox: true, lock: true, ..Default::default() };
        assert_eq!(leds.bits(), (1 << 1) | (1 << 9));
    }
}
