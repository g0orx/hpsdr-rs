/*
    PipeWire's (or PulseAudio's) own devices, for the Settings -> Audio
    pickers on Linux.

    cpal 0.17 lists and opens ALSA devices only, and a virtual sink made in
    PipeWire isn't one: REAL REPORT (2026-12-10), virtual sinks shown by
    pavucontrol weren't in the Output device list. ALSA's "pulse" plugin
    can open any of them by name, but cpal can only open a device ALSA
    lists. So each one is given an ALSA name in a small config file of our
    own, in XDG_RUNTIME_DIR, that ALSA reads after its usual one (nothing
    in the user's or system's ALSA config is touched). alsa-lib reads the
    file again when it changes, so devices can come and go.

    The devices come from `pactl` (pulseaudio-utils). Without it, or
    without the plugin (libasound2-plugins), the pickers list what they
    always did.
*/

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// The config file, once init() has told ALSA about it.
static CONFIG_FILE: OnceLock<PathBuf> = OnceLock::new();

const OUTPUT_PREFIX: &str = "hpsdr_out_";
const INPUT_PREFIX: &str = "hpsdr_in_";

/// Whether an ALSA device is one of ours, and if so whether it's an output.
pub fn is_output(pcm_id: &str) -> Option<bool> {
    if pcm_id.starts_with(OUTPUT_PREFIX) {
        Some(true)
    } else if pcm_id.starts_with(INPUT_PREFIX) {
        Some(false)
    } else {
        None
    }
}

/// Points ALSA at our config file as well as its own. Sets an environment
/// variable, so call it from main() before any thread starts. The file is
/// left behind on exit: a program started from here (a DATV player)
/// inherits the variable.
pub fn init() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let plugin = ["/etc/alsa/conf.d/50-pulseaudio.conf", "/usr/share/alsa/alsa.conf.d/50-pulseaudio.conf"];
    if !plugin.iter().any(|p| Path::new(p).exists()) {
        return;
    }
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else { return };
    let base = match std::env::var("ALSA_CONFIG_PATH") {
        Ok(path) if !path.is_empty() => path,
        _ => {
            let path = "/usr/share/alsa/alsa.conf";
            if !Path::new(path).exists() {
                return;
            }
            path.to_string()
        }
    };
    let file = PathBuf::from(dir).join("hpsdr-rs-asound.conf");
    if !file.exists() && std::fs::write(&file, "").is_err() {
        return;
    }
    let ours = file.display().to_string();
    if !base.split(':').any(|p| p == ours) {
        std::env::set_var("ALSA_CONFIG_PATH", format!("{base}:{ours}"));
    }
    let _ = CONFIG_FILE.set(file);
    // Replace cached identifiers from older versions before even the
    // system-default audio path can enumerate ALSA devices.
    refresh();
}

/// Lists the sound server's devices and rewrites the config file if they've
/// changed. Runs pactl, so not for every frame.
pub fn refresh() {
    let Some(file) = CONFIG_FILE.get() else { return };
    static LOCK: Mutex<()> = Mutex::new(());
    let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(sinks), Some(sources)) = (list("sinks"), list("sources")) else { return };
    let config = config_text(&sinks, &sources);
    if std::fs::read_to_string(file).is_ok_and(|old| old == config) {
        return;
    }
    // Renamed into place, so ALSA never reads half a file.
    let new = file.with_extension(format!("{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&new, config).and_then(|()| std::fs::rename(&new, file)) {
        eprintln!("audio: couldn't write {}: {e}", file.display());
    }
}

/// (name, description) of each sink or source. `timeout` so that a stuck
/// sound server can't hang the caller.
fn list(kind: &str) -> Option<Vec<(String, String)>> {
    let out = Command::new("timeout")
        .args(["2", "pactl", "-f", "json", "list", kind])
        // Numbers with a decimal comma would make the JSON invalid.
        .env("LC_ALL", "C.UTF-8")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

fn parse(json: &str) -> Option<Vec<(String, String)>> {
    let devices: serde_json::Value = serde_json::from_str(json).ok()?;
    let devices = devices.as_array()?.iter().filter_map(|d| {
        let name = d["name"].as_str()?;
        let description = d["description"].as_str().filter(|s| !s.is_empty()).unwrap_or(name);
        Some((name.to_string(), description.to_string()))
    });
    Some(devices.collect())
}

fn config_text(sinks: &[(String, String)], sources: &[(String, String)]) -> String {
    let mut text = String::from("# Written by hpsdr-rs: the sound server's devices.\n");
    for (prefix, devices) in [(OUTPUT_PREFIX, sinks), (INPUT_PREFIX, sources)] {
        for (name, description) in devices {
            // The pickers save and look up the description, so two
            // devices mustn't share one.
            let shared = devices.iter().filter(|(_, d)| d == description).count() > 1;
            let label = if shared { format!("{description} ({name})") } else { description.clone() };
            text.push_str(&format!(
                "pcm.{prefix}{} {{\n\ttype pulse\n\tdevice \"{}\"\n\thint {{\n\t\tshow on\n\t\tdescription \"{}\"\n\t}}\n}}\n",
                pcm_name(name),
                quoted(name),
                // '|' separates the fields of an ALSA hint.
                quoted(&label).replace('|', "/"),
            ));
        }
    }
    text
}

/// A stable ALSA identifier, independent of the current device list.
fn pcm_name(name: &str) -> String {
    let mut id = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() {
            id.push(b as char);
        } else {
            id.push_str(&format!("_{b:02x}"));
        }
    }
    // Older alsa-lib enumerates hints through a 128-byte buffer, including
    // "pcm." or card/device suffixes. USB/monitor names can easily exceed it.
    if id.len() > 64 {
        let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
        // "_h" cannot occur in the byte-escaped identifiers above.
        format!("_h{hash:016x}")
    } else {
        id
    }
}

/// For inside double quotes in an ALSA config file.
fn quoted(s: &str) -> String {
    s.replace(|c: char| c.is_control(), " ").replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_for_virtual_sinks() {
        let sinks = parse(
            r#"[{"name":"virtual_sink_1","description":"Virtual Audio 1"},
                {"name":"a.b","description":"Same"},{"name":"a_b","description":"Same"}]"#,
        )
        .unwrap();
        let sources = parse(r#"[{"name":"virtual_sink_1.monitor","description":"Monitor of \"1\" | x"}]"#).unwrap();
        let text = config_text(&sinks, &sources);
        assert!(text.contains("pcm.hpsdr_out_virtual_5fsink_5f1 {\n\ttype pulse\n\tdevice \"virtual_sink_1\""));
        assert!(text.contains("description \"Virtual Audio 1\""));
        assert!(text.contains("description \"Same (a.b)\"") && text.contains("description \"Same (a_b)\""));
        assert!(text.contains("device \"virtual_sink_1.monitor\""));
        assert!(text.contains(r#"description "Monitor of \"1\" / x""#));
        assert_ne!(pcm_name("a.b"), pcm_name("a_b"));
        assert_eq!(is_output("hpsdr_out_x"), Some(true));
        assert_eq!(is_output("hpsdr_in_x"), Some(false));
        assert_eq!(is_output("pulse"), None);
    }

    #[test]
    fn long_device_names_have_bounded_stable_identifiers() {
        let name = format!("alsa_output.usb-{}.analog-stereo.monitor", "long_USB_device_".repeat(20));
        let other = format!("{name}_other");
        let sources = vec![(name.clone(), "Long USB monitor".to_string()), (other.clone(), "Other monitor".to_string())];
        let text = config_text(&[], &sources);
        for (name, description) in &sources {
            let id = pcm_name(name);
            assert!(format!("pcm.{INPUT_PREFIX}{id}").len() < 128);
            assert!(format!("pcm.{OUTPUT_PREFIX}{id}").len() < 128);
            assert!(text.contains(&format!("pcm.{INPUT_PREFIX}{id} {{")));
            assert!(text.contains(&format!("device \"{name}\"")));
            assert!(text.contains(&format!("description \"{description}\"")));
            assert!(config_text(&[], &[(name.clone(), description.clone())]).contains(&format!("pcm.{INPUT_PREFIX}{id} {{")));
        }
        assert_ne!(pcm_name(&name), pcm_name(&other));
        for name in ["x".repeat(64), "x".repeat(65), "_".repeat(64), "\u{00e9}".repeat(64)] {
            assert!(pcm_name(&name).len() <= 64);
        }
    }
    /// Needs a running PipeWire/PulseAudio: a tone played to a virtual sink
    /// made after the first listing comes back from its monitor.
    #[test]
    #[ignore]
    fn plays_to_and_records_from_a_virtual_sink() {
        use crate::audio::{list_input_devices, list_output_devices, AudioOutput, MicInput};
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        init();
        const NAME: &str = "hpsdr-test-sink";
        const MONITOR: &str = "Monitor of hpsdr-test-sink";
        assert!(!list_output_devices().iter().any(|d| d == NAME));
        let module = Command::new("pactl")
            .args(["load-module", "module-null-sink", "sink_name=hpsdr_test", "sink_properties=device.description=hpsdr-test-sink"])
            .output()
            .unwrap();
        struct Unload(String);
        impl Drop for Unload {
            fn drop(&mut self) {
                let _ = Command::new("pactl").args(["unload-module", &self.0]).status();
            }
        }
        let _unload = Unload(String::from_utf8(module.stdout).unwrap().trim().to_string());
        std::thread::sleep(Duration::from_millis(500));

        let (outputs, inputs) = (list_output_devices(), list_input_devices());
        eprintln!("outputs: {outputs:#?}\ninputs: {inputs:#?}");
        assert!(outputs.iter().any(|d| d == NAME) && !outputs.iter().any(|d| d == MONITOR));
        assert!(inputs.iter().any(|d| d == MONITOR) && !inputs.iter().any(|d| d == NAME));

        let tone = (0..96_000).map(|i| (i as f32 * 0.06).sin() * 0.5).map(|s| (s, s)).collect::<VecDeque<_>>();
        let heard = Arc::new(Mutex::new(VecDeque::new()));
        let mic = MicInput::start(Arc::clone(&heard), Some(MONITOR)).unwrap();
        let out = AudioOutput::start(Arc::new(Mutex::new(tone)), Some(NAME), None).unwrap();
        assert!(!mic.fell_back() && !out.fell_back());
        assert_eq!((out.device(), mic.device()), (NAME, MONITOR));
        let mut peak = 0.0f32;
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(100));
            peak = heard.lock().unwrap().drain(..).fold(peak, |p, s: f32| p.max(s.abs()));
        }
        assert!((0.4..0.6).contains(&peak), "peak {peak}");
    }
}
