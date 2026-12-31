use crate::bootloader_ui::FirmwareUpdateWindow;
use crate::config::Config;
use crate::discovery::{discover, manual_discovery, Boards, Device};
use eframe::egui;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

/// Render one grid cell as a selectable widget rather than a plain label,
/// so every column in a row participates in click-to-select and shows the
/// same highlight when the row is selected.
fn selectable_cell(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::selectable(selected, text))
}

/// Whether a device is actually startable right now -- the protocol's
/// own `status` byte, AND (RE-ADDED 2026-09-20, after
/// discovery::discover_rx888_usb was changed to actually load firmware
/// before reading the link speed -- see rx888::link_speed_warning's own
/// doc comment) gated on `usb_link_speed_warning` too. This was
/// previously reverted because the discovery-time speed check couldn't
/// reliably tell a genuinely slow link apart from a device that simply
/// hadn't loaded its real firmware yet this session -- a false positive
/// there blocked a working device from connecting at all. Now that
/// discovery brings the device up to the real streaming firmware first
/// (same PID `initialise` itself connects to), the two checks read the
/// SAME underlying speed, so gating here is no longer meaningfully less
/// trustworthy than the connect-time failure it would otherwise just
/// delay -- it just surfaces the same answer earlier.
fn device_available(dev: &Device) -> bool {
    dev.status == 2 && dev.usb_link_speed_warning.is_none()
}

/// Display text for one Ozy firmware/FPGA path row -- an explicit
/// choice always wins; otherwise shows the bundled default's own path
/// (with "(bundled)" so it's clear no action is needed) or "(not
/// found)" if even that's missing (e.g. running a non-packaged build
/// outside its source checkout with no override set yet).
fn effective_path_label(explicit: &Option<String>, default: fn() -> Option<std::path::PathBuf>) -> String {
    if let Some(p) = explicit {
        return p.clone();
    }
    match default() {
        Some(p) => format!("{} (bundled)", p.display()),
        None => "(not found -- use Choose... below)".to_string(),
    }
}

/// What the caller should do after this frame's `show()` call.
pub enum DiscoveryAction {
    None,
    Cancelled,
    /// Start this radio; the bool is whether it's powered on (false:
    /// "Start powered off", see Autostart::powered_off).
    Start(Device, bool),
}

pub struct DiscoveryWindow {
    pub open: bool,
    devices: Arc<Mutex<Vec<Device>>>,
    /// See discover()'s own doc comment -- this machine's own address ->
    /// the interface name it belongs to, for the "Interface" column.
    interface_names: Arc<Mutex<HashMap<IpAddr, String>>>,
    discovering: Arc<Mutex<bool>>,
    selected: Option<usize>,
    manual_ip: String,
    manual_error: Option<String>,
    /// When this window was created -- used to keep re-sending a focus
    /// command for a short window after creation (see `show`'s doc
    /// comment on why a single one-shot Focus isn't reliable enough: the
    /// main/root window is a genuinely separate OS window that can get
    /// mapped/raised by the window manager slightly *after* this one,
    /// re-covering it even though this window already received focus a
    /// moment earlier). `None` once that grace period has ended so the
    /// window stops stealing focus back if the user deliberately clicks
    /// the main window during that window.
    focus_deadline: Option<Instant>,
    /// Bootloader-mode radios never answer normal discovery (see
    /// bootloader.rs's own doc comment), so this is a standalone entry
    /// point independent of the `devices` list -- same
    /// `Option<...Window>` toggle idiom as every other secondary window
    /// in this app (e.g. ConnectedState::show_settings_window).
    firmware_update: Option<FirmwareUpdateWindow>,
    /// Classic Ozy hardware's user-supplied FX2 firmware (.hex) / FPGA
    /// bitstream (.rbf) paths -- set here, not in the (post-connect)
    /// Settings window, since Ozy needs them just to complete its very
    /// first connect. Persisted under a fixed sentinel MAC ([0;6],
    /// matching discover_ozy_usb's own synthetic Device.mac) via the
    /// same Config file mechanism every other radio's settings use --
    /// see `save_ozy_paths`.
    ozy_firmware_path: Option<String>,
    ozy_fpga_path: Option<String>,
    /// RX-888 Mk2's own user-supplied FX3 RAM image path -- same
    /// "set here, not post-connect Settings" reasoning as the Ozy paths
    /// above (needed just to complete the very first connect). See
    /// `discovery::RX888_SENTINEL_MAC`'s doc comment for why this uses a
    /// different sentinel MAC than Ozy's.
    rx888_firmware_path: Option<String>,
    /// Real report (issue #5): manually-entered IPs (for radios on a
    /// different subnet/VLAN that broadcast discovery can't reach --
    /// see discovery::manual_discovery's own doc comment) had to be
    /// retyped every single program start, with no way to see or manage
    /// a saved list. Persisted here (see `manual_ips_path`) -- NOT a
    /// per-MAC Config like ozy_firmware_path/rx888_firmware_path above,
    /// since the whole point of manual entry is reaching a radio BEFORE
    /// its MAC (or anything else about it) is known. `Arc<Mutex<...>>`
    /// rather than a plain `Vec` because a successful background
    /// `manual_discovery` (see `spawn_manual`) needs to append to it
    /// and save from its own thread, not just the UI thread.
    manual_ips: Arc<Mutex<Vec<String>>>,
    /// The Autostart tick box and the radio it starts -- see Autostart.
    autostart: Autostart,
    /// Only the window opened when hpsdr-rs starts autostarts: not one
    /// reopened by Stop or after a failed start, or Stop would just
    /// start the radio again. Cleared once used, and by any click on the
    /// list, Rediscover or unticking.
    autostart_armed: bool,
    /// When the radio is started, once it's been found (a short delay so
    /// the tick box can still be cleared, e.g. if the radio's settings
    /// make it misbehave at every start).
    autostart_at: Option<Instant>,
}

/// Delay between finding the autostart radio and starting it.
const AUTOSTART_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// The Discover window's Autostart: when hpsdr-rs starts, the radio last
/// started (by MAC) is started by itself once discovery finds it
/// available. Kept in its own file (autostart.json), like the manual
/// addresses, rather than UiPrefs: HpsdrApp holds its own copy of
/// UiPrefs and saves it whole, which would undo a change made here.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Copy)]
struct Autostart {
    enabled: bool,
    /// The radio last started from this window.
    mac: Option<[u8; 6]>,
    /// "Start powered off": Start (and Autostart, then labelled Auto
    /// select) opens the radio with the main window's Power off, e.g. for
    /// a remote station whose TCI client sends start; when it wants it.
    #[serde(default)]
    powered_off: bool,
}

fn autostart_path() -> Option<std::path::PathBuf> {
    let mut path = crate::config::settings_dir()?;
    path.push("autostart.json");
    Some(path)
}

impl Autostart {
    fn load() -> Self {
        autostart_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        let Some(path) = autostart_path() else { return };
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if let Err(e) = std::fs::write(&path, json) {
                eprintln!("failed to save autostart to {}: {e}", path.display());
            }
        }
    }
}

/// See DiscoveryWindow::manual_ips's own doc comment -- a flat JSON
/// file in the same settings directory as everything else this app
/// persists, same "separate file, own format, same directory" precedent
/// as config::ps_corr_path, since this isn't tied to any one device's
/// MAC the way Config is.
fn manual_ips_path() -> Option<std::path::PathBuf> {
    let mut path = crate::config::settings_dir()?;
    path.push("manual_ips.json");
    Some(path)
}

fn load_manual_ips() -> Vec<String> {
    manual_ips_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_manual_ips(ips: &[String]) {
    let Some(path) = manual_ips_path() else { return };
    if let Ok(json) = serde_json::to_string_pretty(ips) {
        if let Err(e) = std::fs::write(&path, json) {
            eprintln!("failed to save manual discovery IPs to {}: {e}", path.display());
        }
    }
}

/// Sentinel MAC discover_ozy_usb's synthetic `Device` uses (Ozy has no
/// real MAC) -- doubles as a stable, dedicated Config-file identity for
/// Ozy's own global (not per-connect) settings.
const OZY_CONFIG_MAC: [u8; 6] = [0; 6];

impl DiscoveryWindow {
    /// Creates the window and immediately kicks off a background discovery
    /// pass, same as the original GTK dialog did on open. `at_launch`: the
    /// window opened when hpsdr-rs starts, the only one that autostarts.
    pub fn new(ctx: &egui::Context, at_launch: bool) -> Self {
        let ozy_cfg = Config::load(OZY_CONFIG_MAC);
        let rx888_cfg = Config::load(crate::discovery::RX888_SENTINEL_MAC);
        let window = Self {
            open: true,
            devices: Arc::new(Mutex::new(Vec::new())),
            interface_names: Arc::new(Mutex::new(HashMap::new())),
            discovering: Arc::new(Mutex::new(false)),
            selected: None,
            manual_ip: String::new(),
            manual_error: None,
            focus_deadline: Some(Instant::now() + std::time::Duration::from_millis(1500)),
            firmware_update: None,
            ozy_firmware_path: ozy_cfg.ozy_firmware_path,
            ozy_fpga_path: ozy_cfg.ozy_fpga_path,
            rx888_firmware_path: rx888_cfg.rx888_firmware_path,
            manual_ips: Arc::new(Mutex::new(load_manual_ips())),
            autostart: Autostart::load(),
            autostart_armed: at_launch,
            autostart_at: None,
        };
        window.spawn_discovery(ctx.clone());
        // Real request (issue #5): re-try every saved manual address in
        // the background on open, same as the normal broadcast
        // discovery just above -- so a radio on a different subnet/VLAN
        // just shows up in the grid like any other, with no re-typing
        // or extra click needed. Deliberately does NOT touch
        // `discovering`/show a spinner for these (see spawn_manual_silent's
        // own doc comment) -- unlike a user's own just-typed "Add"
        // click, a silent background retry of a POSSIBLY-stale saved
        // address shouldn't block the UI on it.
        for ip_str in window.manual_ips.lock().unwrap().clone() {
            if let Ok(ip) = ip_str.parse::<IpAddr>() {
                window.spawn_manual_silent(ctx.clone(), ip);
            }
        }
        window
    }

    fn save_ozy_paths(&self) {
        let mut cfg = Config::load(OZY_CONFIG_MAC);
        cfg.ozy_firmware_path = self.ozy_firmware_path.clone();
        cfg.ozy_fpga_path = self.ozy_fpga_path.clone();
        cfg.save(OZY_CONFIG_MAC);
    }

    fn save_rx888_path(&self) {
        let mut cfg = Config::load(crate::discovery::RX888_SENTINEL_MAC);
        cfg.rx888_firmware_path = self.rx888_firmware_path.clone();
        cfg.save(crate::discovery::RX888_SENTINEL_MAC);
    }

    fn spawn_discovery(&self, ctx: egui::Context) {
        let devices = Arc::clone(&self.devices);
        let interface_names = Arc::clone(&self.interface_names);
        let discovering = Arc::clone(&self.discovering);
        *discovering.lock().unwrap() = true;
        thread::spawn(move || {
            discover(Arc::clone(&devices), interface_names);
            *discovering.lock().unwrap() = false;
            ctx.request_repaint(); // wake the UI thread once results land
        });
    }

    fn spawn_manual(&self, ctx: egui::Context, ip: IpAddr) {
        let devices = Arc::clone(&self.devices);
        let discovering = Arc::clone(&self.discovering);
        let manual_ips = Arc::clone(&self.manual_ips);
        *discovering.lock().unwrap() = true;
        thread::spawn(move || {
            let found = manual_discovery(Arc::clone(&devices), ip);
            *discovering.lock().unwrap() = false;
            if found {
                // Only saved on an actual response, not just a
                // well-formed address -- see manual_ips's own doc
                // comment. Dedup (same address re-added) rather than
                // growing the list with repeats.
                let mut ips = manual_ips.lock().unwrap();
                let ip_str = ip.to_string();
                if !ips.contains(&ip_str) {
                    ips.push(ip_str);
                    save_manual_ips(&ips);
                }
            } else {
                eprintln!("manual_discovery: no radio responded at {ip}");
            }
            ctx.request_repaint();
        });
    }

    /// Same as `spawn_manual` above, but for the background re-try of a
    /// SAVED address on window open (see `new`'s own call site) --
    /// doesn't touch `discovering` (no spinner for a silent retry the
    /// user didn't just ask for) and doesn't re-save on success (it's
    /// already in the saved list, that's why it's being retried).
    fn spawn_manual_silent(&self, ctx: egui::Context, ip: IpAddr) {
        let devices = Arc::clone(&self.devices);
        thread::spawn(move || {
            if !manual_discovery(Arc::clone(&devices), ip) {
                eprintln!("manual_discovery (saved address): no radio responded at {ip}");
            }
            ctx.request_repaint();
        });
    }

    /// Draw the window for this frame. Call every frame while `open` is true.
    /// Takes `&mut Ui` (not `&Context`) to match eframe 0.35's App::ui model.
    pub fn show(&mut self, ui: &mut egui::Ui) -> DiscoveryAction {
        let mut action = DiscoveryAction::None;
        let mut still_open = self.open;

        // Rendered in its own OS-level viewport (like the extra receiver
        // windows and the Settings window -- see its doc comment in
        // main.rs) rather than an embedded egui::Window, so it can be
        // dragged outside the main window's bounds. show_viewport_immediate
        // (not _deferred) since this closure borrows `self`/`action`
        // directly by reference rather than through an Arc<Mutex<>>.
        // Always AlwaysOnTop, for the window's whole lifetime -- a real
        // report: it was only pinned above everything for the brief
        // `focus_deadline` grace period below (originally just to win
        // the initial show/raise race against the main window -- see
        // that field's own doc comment), then dropped back to Normal,
        // letting it get buried behind other windows (a terminal, a
        // browser) while discovery is still running/waiting for a
        // selection. `focus_deadline` still separately controls the
        // one-shot keyboard-focus grab just below -- that's a different
        // concern (focus vs. stacking order) that happens to have
        // shared this same window_level gate before.
        let window_level = egui::WindowLevel::AlwaysOnTop;
        // Under native Wayland a client can neither keep a window on top
        // nor take focus, so this separate window could open hidden behind
        // the (empty, black) main window. There it's drawn inside the main
        // window instead.
        let mut viewport_ui = |ui: &mut egui::Ui, class: egui::ViewportClass| {
                if class != egui::ViewportClass::Root {
                    crate::sync_secondary_viewport_theme(ui.ctx());
                }
                if let Some(deadline) = self.focus_deadline {
                    let focused = ui.input(|i| i.viewport().focused).unwrap_or(false);
                    if focused || Instant::now() >= deadline {
                        self.focus_deadline = None;
                    } else {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                        ui.ctx().request_repaint();
                    }
                }
                if ui.input(|i| i.viewport().close_requested()) {
                    still_open = false;
                    return;
                }
                egui::CentralPanel::default().show(
                    ui,
                    |ui| {
                let discovering = *self.discovering.lock().unwrap();

                if discovering {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Discovering...");
                    });
                    ui.add_space(8.0);
                }

                let devices_snapshot = self.devices.lock().unwrap().clone();

                // Default to the first AVAILABLE device in the list as
                // soon as results land, so a single radio (the common
                // case) is ready to Start immediately without an extra
                // click. Specifically NOT just index 0 -- a radio
                // already in use by another program (status 3) still
                // shows up in the list, and defaulting to it would
                // select something Start can't actually act on (the
                // button is disabled for non-available rows) instead of
                // a real radio that's actually usable right now. Only
                // fires while nothing is selected yet -- Rediscover
                // explicitly resets `selected` to None (below) so this
                // re-applies to the next batch of results rather than
                // fighting a deliberate user selection.
                if self.selected.is_none() {
                    if let Some(i) = devices_snapshot.iter().position(device_available) {
                        self.selected = Some(i);
                    }
                }

                // Autostart (see Autostart): once the radio last started is
                // found and available, select it and start it after
                // AUTOSTART_DELAY.
                if self.autostart_armed && self.autostart.enabled {
                    let found = match self.autostart.mac {
                        Some(mac) => devices_snapshot.iter().position(|d| d.mac == mac && device_available(d)),
                        // No radio remembered yet (ticked before any was
                        // started): the only one found, once discovery
                        // has finished, if it's available.
                        None if !discovering && devices_snapshot.len() == 1 => {
                            devices_snapshot.iter().position(device_available)
                        }
                        None => None,
                    };
                    if let Some(i) = found {
                        self.selected = Some(i);
                        let at = *self.autostart_at.get_or_insert_with(|| Instant::now() + AUTOSTART_DELAY);
                        if Instant::now() >= at {
                            self.autostart_armed = false;
                            self.autostart_at = None;
                            action = DiscoveryAction::Start(devices_snapshot[i], !self.autostart.powered_off);
                        } else {
                            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                        }
                    }
                }

                egui::Grid::new("discovery_grid")
                    .num_columns(7)
                    .striped(true)
                    .min_col_width(70.0)
                    .show(ui, |ui| {
                        for heading in
                            ["Device", "Interface", "IP", "MAC", "Protocol", "Version", "Status"]
                        {
                            ui.label(egui::RichText::new(heading).strong());
                        }
                        ui.end_row();

                        let interface_names = self.interface_names.lock().unwrap();
                        for (i, dev) in devices_snapshot.iter().enumerate() {
                            let available = device_available(dev);
                            let is_selected = self.selected == Some(i);

                            let mut row_clicked = false;
                            // Double-click on an available row starts it
                            // immediately, same as selecting it then
                            // pressing Start -- OR'd across all cells the
                            // same way row_clicked already is, since each
                            // is its own egui widget/Response.
                            let mut row_double_clicked = false;
                            let resp = selectable_cell(
                                ui,
                                format!("{:?}", dev.board),
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            // Real interface name (e.g. "eth0") next to
                            // this machine's own address on it -- a real
                            // report that this column, despite its own
                            // "Interface" heading, was only ever showing
                            // the address. Manually-discovered devices
                            // (manual_discovery has no interface concept)
                            // just fall back to the address alone.
                            // Ozy has no real network address at all (it's
                            // USB) -- `dev.address`/`dev.my_address` are just
                            // sentinels for it (see discover_ozy_usb's doc
                            // comment), so show "USB" instead of formatting
                            // them like a real IP/interface.
                            let interface_cell = if matches!(dev.board, Boards::RtlSdr | Boards::MsiSdr) {
                                // One row per dongle -- see usb_port.rs.
                                format!("USB {}", crate::usb_port::port_label(dev.mac))
                            } else if matches!(dev.board, Boards::Ozy | Boards::Rx888) {
                                "USB".to_string()
                            } else if dev.is_saturn_xdma() {
                                // The G2's FPGA, from its own Pi (saturn.rs).
                                "XDMA".to_string()
                            } else {
                                match interface_names.get(&dev.my_address.ip()) {
                                    Some(name) => format!("{name} ({})", dev.my_address.ip()),
                                    None => dev.my_address.ip().to_string(),
                                }
                            };
                            let resp = selectable_cell(
                                ui,
                                interface_cell,
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            let ip_cell = if matches!(dev.board, Boards::Ozy | Boards::Rx888 | Boards::RtlSdr | Boards::MsiSdr) {
                                "USB".to_string()
                            } else if dev.is_saturn_xdma() {
                                "XDMA".to_string()
                            } else {
                                dev.address.ip().to_string()
                            };
                            let resp = selectable_cell(
                                ui,
                                ip_cell,
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            let resp = selectable_cell(
                                ui,
                                format!("{:02X?}", dev.mac),
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            let resp = selectable_cell(
                                ui,
                                dev.protocol.to_string(),
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            let resp = selectable_cell(
                                ui,
                                format!("{}.{}", dev.version / 10, dev.version % 10),
                                is_selected,
                                available,
                            );
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();
                            let status_text = match dev.status {
                                2 => "Available",
                                3 => "In Use",
                                _ => "Unknown",
                            };
                            // See device_available's own doc comment --
                            // discovery now brings the RX-888 up to its
                            // real streaming firmware before reading this,
                            // so a warning here means the row is actually
                            // disabled (device_available returns false),
                            // not just a soft hint -- worded to match.
                            let status_text = match dev.usb_link_speed_warning {
                                Some(warning) => format!("Too slow ({warning})"),
                                None => status_text.to_string(),
                            };
                            // Off the interface's subnet (see Device::
                            // off_subnet): still startable, but say why it
                            // will most likely sit waiting for samples.
                            let off_subnet = crate::discovery::off_subnet_advice(dev);
                            let status_text = match &off_subnet {
                                Some((short, _)) => egui::RichText::new(format!("{status_text} - {short}"))
                                    .color(crate::readable(ui, egui::Color32::from_rgb(230, 150, 50))),
                                None => egui::RichText::new(status_text),
                            };
                            let mut resp = selectable_cell(ui, status_text, is_selected, available);
                            if let Some((_, long)) = off_subnet {
                                resp = resp.on_hover_text(long);
                            }
                            row_clicked |= resp.clicked();
                            row_double_clicked |= resp.double_clicked();

                            if row_clicked {
                                self.selected = Some(i);
                                // Choosing for yourself stops Autostart.
                                self.autostart_armed = false;
                                self.autostart_at = None;
                            }
                            if row_double_clicked && available {
                                self.selected = Some(i);
                                action = DiscoveryAction::Start(*dev, !self.autostart.powered_off);
                            }

                            ui.end_row();
                        }
                    });

                if devices_snapshot.is_empty() && !discovering {
                    ui.add_space(8.0);
                    ui.weak("No radios found. Try Rediscover or add one manually below.");
                }

                ui.add_space(12.0);
                ui.separator();

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!discovering, egui::Button::new("Rediscover"))
                        .clicked()
                    {
                        self.selected = None;
                        self.autostart_armed = false;
                        self.autostart_at = None;
                        self.spawn_discovery(ui.ctx().clone());
                    }

                    ui.separator();

                    ui.label("Manual IP:");
                    ui.add_enabled(
                        !discovering,
                        egui::TextEdit::singleline(&mut self.manual_ip).desired_width(120.0),
                    );
                    if ui
                        .add_enabled(!discovering, egui::Button::new("Add"))
                        .clicked()
                    {
                        match self.manual_ip.trim().parse::<IpAddr>() {
                            Ok(ip) => {
                                self.manual_error = None;
                                self.spawn_manual(ui.ctx().clone(), ip);
                            }
                            Err(_) => {
                                self.manual_error = Some("Invalid IP address".to_string());
                            }
                        }
                    }
                    // A way out with no title bar (--fullscreen), e.g. on a
                    // touch screen.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Quit").on_hover_text("Close hpsdr-rs").clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });

                if let Some(err) = &self.manual_error {
                    ui.colored_label(crate::readable(ui, egui::Color32::from_rgb(235, 70, 70)), err);
                }

                // Saved manual addresses (issue #5) -- already silently
                // re-tried on window open (see `new`'s own call site),
                // this just shows what's saved and lets the user manage
                // the list: "Retry" re-runs the full (spinner-visible)
                // lookup for one entry on demand (e.g. a radio that was
                // powered off at startup), "Forget" removes it.
                let saved_ips = self.manual_ips.lock().unwrap().clone();
                if !saved_ips.is_empty() {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Saved manual addresses:").weak());
                    let mut forget: Option<String> = None;
                    for ip_str in &saved_ips {
                        ui.horizontal(|ui| {
                            ui.label(ip_str);
                            if ui.add_enabled(!discovering, egui::Button::new("Retry")).clicked() {
                                if let Ok(ip) = ip_str.parse::<IpAddr>() {
                                    self.spawn_manual(ui.ctx().clone(), ip);
                                }
                            }
                            if ui.button("Forget").clicked() {
                                forget = Some(ip_str.clone());
                            }
                        });
                    }
                    if let Some(ip_str) = forget {
                        let mut ips = self.manual_ips.lock().unwrap();
                        ips.retain(|s| s != &ip_str);
                        save_manual_ips(&ips);
                    }
                }

                ui.add_space(12.0);

                ui.horizontal(|ui| {
                    let can_start = self
                        .selected
                        .and_then(|i| devices_snapshot.get(i))
                        .map(device_available)
                        .unwrap_or(false);

                    if ui.add_enabled(can_start, egui::Button::new("Start")).clicked() {
                        if let Some(dev) = self.selected.and_then(|i| devices_snapshot.get(i)) {
                            action = DiscoveryAction::Start(*dev, !self.autostart.powered_off);
                        }
                    }

                    if ui.button("Cancel").clicked() {
                        action = DiscoveryAction::Cancelled;
                    }

                    ui.separator();

                    let last = self
                        .autostart
                        .mac
                        .map(|mac| match devices_snapshot.iter().find(|d| d.mac == mac) {
                            Some(d) => format!("{:?} {:02X?}", d.board, mac),
                            None => format!("{mac:02X?}"),
                        })
                        .unwrap_or_else(|| "the radio you start next, or the only one found".to_string());
                    // Powered off, Autostart only opens the radio: Auto
                    // select.
                    let (auto_label, auto_does) = if self.autostart.powered_off {
                        ("Auto select", "open the radio last started here, powered off,")
                    } else {
                        ("Autostart", "start the radio last started here")
                    };
                    if ui
                        .checkbox(&mut self.autostart.enabled, auto_label)
                        .on_hover_text(format!(
                            "When hpsdr-rs starts, {auto_does} ({last}) by itself, {} seconds \
                             after it's found. Clicking the list or Rediscover stops it for this \
                             time.",
                            AUTOSTART_DELAY.as_secs()
                        ))
                        .changed()
                    {
                        if self.autostart.enabled {
                            // Ticked with a radio selected: that one.
                            if let Some(dev) = self.selected.and_then(|i| devices_snapshot.get(i)) {
                                self.autostart.mac = Some(dev.mac);
                            }
                        } else {
                            self.autostart_armed = false;
                            self.autostart_at = None;
                        }
                        self.autostart.save();
                    }
                    if ui
                        .checkbox(&mut self.autostart.powered_off, "Start powered off")
                        .on_hover_text(
                            "Open the radio with Power off in the main window: nothing is \
                             received or sent until Power (or a TCI client's start) turns it on. \
                             The rigctl/TCI/CAT/web servers start as usual.",
                        )
                        .changed()
                    {
                        self.autostart.save();
                    }
                    if let Some(at) = self.autostart_at {
                        let left = at.saturating_duration_since(Instant::now()).as_secs_f32().ceil();
                        let what = if self.autostart.powered_off { "Opening" } else { "Starting" };
                        ui.label(format!("{what} in {left:.0} s"));
                    }

                    ui.separator();

                    if ui.button("Firmware Update...").on_hover_text(
                        "Update FPGA firmware or change the static IP of a radio in bootloader mode \
                         (Metis/Hermes/Hermes2/Angelia/Orion/Orion2). The radio must already be \
                         physically switched into bootloader mode and power-cycled.",
                    ).clicked() {
                        self.firmware_update = Some(FirmwareUpdateWindow::new_raw_ethernet());
                    }
                });

                if let Some(fw) = &mut self.firmware_update {
                    fw.show(ui);
                    if !fw.open {
                        self.firmware_update = None;
                    }
                }

                ui.add_space(8.0);
                egui::CollapsingHeader::new("Ozy USB setup").show(ui, |ui| {
                    ui.label(
                        "Classic Ozy/Mercury/Penny hardware needs these two files \
                         to connect. hpsdr-rs bundles its own copies (sourced from \
                         piHPSDR) -- only use Choose... below to override with a \
                         different/custom build.",
                    );
                    ui.horizontal(|ui| {
                        ui.label("FX2 firmware (.hex):");
                        ui.label(effective_path_label(&self.ozy_firmware_path, crate::ozy::default_firmware_path));
                        if ui.button("Choose...").clicked() {
                            if let Some(path) =
                                rfd::FileDialog::new().add_filter("Ozy FX2 firmware", &["hex"]).pick_file()
                            {
                                self.ozy_firmware_path = Some(path.display().to_string());
                                self.save_ozy_paths();
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("FPGA bitstream (.rbf):");
                        ui.label(effective_path_label(&self.ozy_fpga_path, crate::ozy::default_fpga_path));
                        if ui.button("Choose...").clicked() {
                            if let Some(path) =
                                rfd::FileDialog::new().add_filter("FPGA firmware", &["rbf"]).pick_file()
                            {
                                self.ozy_fpga_path = Some(path.display().to_string());
                                self.save_ozy_paths();
                            }
                        }
                    });
                });

                ui.add_space(8.0);
                egui::CollapsingHeader::new("RX-888 USB setup").show(ui, |ui| {
                    ui.label(
                        "RX-888 Mk2 needs its own Cypress FX3 RAM image \
                         (SDDC_FX3.img) to connect -- bundled with hpsdr-rs \
                         (MIT-licensed, see assets/rx888/PROVENANCE.md), so \
                         no setup is needed unless you want to point it at \
                         your own copy instead.",
                    );
                    ui.horizontal(|ui| {
                        ui.label("FX3 firmware (.img):");
                        ui.label(effective_path_label(&self.rx888_firmware_path, crate::rx888::default_firmware_path));
                        if ui.button("Choose...").clicked() {
                            if let Some(path) =
                                rfd::FileDialog::new().add_filter("RX-888 FX3 firmware", &["img"]).pick_file()
                            {
                                self.rx888_firmware_path = Some(path.display().to_string());
                                self.save_rx888_path();
                            }
                        }
                    });
                });
                });
        };
        if crate::running_on_wayland() {
            viewport_ui(ui, egui::ViewportClass::Root);
        } else {
            ui.ctx().show_viewport_immediate(
                egui::ViewportId::from_hash_of("discovery_window"),
                egui::ViewportBuilder::default()
                    .with_title("Discover HPSDR Radios")
                    // Widened from 700 -- the Interface column now shows the
                    // interface name alongside its address (e.g. "eth0
                    // (192.168.1.50)"), which combined with the MAC column's
                    // own width was pushing the trailing Status column past
                    // the fixed window edge and clipping it.
                    .with_inner_size([900.0, 500.0])
                    .with_active(true)
                    .with_window_level(window_level),
                viewport_ui,
            );
        }
        self.open = still_open;

        if !still_open {
            action = DiscoveryAction::Cancelled;
        }

        // The radio started (by Start, a double-click or Autostart) is the
        // one Autostart starts next time.
        if let DiscoveryAction::Start(dev, _) = &action {
            if self.autostart.mac != Some(dev.mac) {
                self.autostart.mac = Some(dev.mac);
                self.autostart.save();
            }
        }

        action
    }
}
