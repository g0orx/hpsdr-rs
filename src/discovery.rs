/*
    Ported from the original GTK4 discovery.rs (Copyright (C) 2025, 2026
    John Melton G0ORX/N6LYT) to be UI-agnostic and thread-safe so it can
    be driven from an egui/eframe background thread instead of GTK's
    single-threaded main loop.

    This program is free software: you can redistribute it and/or modify
    it under the terms of the GNU General Public License as published by
    the Free Software Foundation, either version 3 of the License, or
    (at your option) any later version.
*/

use crate::config::Config;
use crate::ozy;
use crate::rx888;
use crate::mirisdr;
use crate::pluto;
use crate::usb_port;
use crate::rtlsdr;
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DISCOVERY_PORT: u16 = 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_millis(250);
/// The longest one discovery round keeps listening for replies, however
/// many keep arriving or errors come back.
const REPLY_WINDOW: Duration = Duration::from_millis(1500);

/// Whether a recv error means the replies have stopped (the read timed
/// out). Anything else is skipped: Windows reports an ICMP "port
/// unreachable" for an earlier datagram from this socket as a
/// ConnectionReset on the next recv, which used to end the round before
/// a radio's reply was read.
fn quiet(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Boards {
    Metis,
    Hermes,
    Hermes2,
    Angelia,
    Orion,
    Orion2,
    Saturn,
    HermesLite,
    HermesLite2,
    /// The original HPSDR hardware -- Ozy (Cypress FX2 + FPGA) paired
    /// with separate Mercury/Penny boards, reached over raw USB bulk
    /// transfers instead of Ethernet/UDP. Still Protocol 1 framing
    /// (`Device::protocol` is 1 for this board too) -- see ozy.rs and
    /// radio.rs's start_protocol1_ozy_usb.
    Ozy,
    /// RX-888 Mk2 -- a receive-only, direct-sampling HF SDR reached over
    /// raw USB bulk transfers, same as Ozy, but with NO relation to P1/P2
    /// framing at all: it has no on-board DDC, so this project does its
    /// own digital down-conversion in software -- see rx888.rs and
    /// radio.rs's start_rx888_usb. `Device::protocol` is meaningless for
    /// this board (set to 1 only as a harmless placeholder; nothing
    /// reads it for an Rx888 device).
    Rx888,
    /// RTL2832U + R820T/R820T2/R828D "RTL-SDR" dongle (e.g. NooElec
    /// NESDR Smart) -- receive-only, raw USB like Rx888, and like it has
    /// no P1/P2 framing at all; see rtlsdr.rs and radio.rs's
    /// start_usb_dongle. `Device::protocol` is the same meaningless
    /// placeholder 1 as Rx888's.
    RtlSdr,
    /// Mirics MSi2500 + MSi001 ("MSI.SDR" stick, SDRplay RSP1) --
    /// receive-only raw USB, same shape as RtlSdr; see mirisdr.rs and
    /// radio.rs's start_usb_dongle. `Device::protocol` is the same
    /// meaningless placeholder 1.
    MsiSdr,
    /// ADALM-Pluto (AD9363) and its clones -- reached over the network
    /// (iiod on TCP 30431), even when plugged into USB, which gives it
    /// an Ethernet-over-USB link; see pluto.rs and radio.rs's
    /// start_usb_dongle, which it shares with the USB dongles.
    /// `Device::protocol` is the same meaningless placeholder 1.
    Pluto,
    Unknown,
}

impl Default for Boards {
    fn default() -> Self {
        Boards::Unknown
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Device {
    pub address: SocketAddr,
    pub my_address: SocketAddr,
    // Parsed straight off the wire but not consumed by any feature yet
    // -- real protocol data, not scaffolding, so kept (and allowed)
    // rather than thrown away just to quiet the compiler.
    #[allow(dead_code)]
    pub device: u8, // protocol-relative board id
    pub board: Boards, // protocol-independent board identity
    pub protocol: u8, // 1 or 2
    pub version: u8,
    pub status: u8, // 2 = idle/available, 3 = running/in use
    pub mac: [u8; 6],
    pub supported_receivers: u8,
    #[allow(dead_code)]
    pub supported_transmitters: u8,
    pub adcs: u8,
    /// Now consumed by main.rs's band-button rows (and PA Calibration's
    /// per-band list) -- see BANDS::iter() call sites there: a real
    /// report that HermesLite/HermesLite2 don't reach 6m, confirmed
    /// against piHPSDR's own identical frequency_max clamp (its
    /// band_menu.c skips any band button whose range falls outside
    /// radio->frequency_min/frequency_max), which this project already
    /// computed correctly per board_info_p1/p2 above but never actually
    /// used anywhere until now.
    pub frequency_min: u64,
    pub frequency_max: u64,
    /// A short, human-readable reason this device's own USB link looks
    /// too slow to sustain its data rate -- `None` for every board
    /// except a too-slow RX-888. Shown in the Discover window's Status
    /// column AND gates that row's availability there (see
    /// discovery_ui.rs's own device_available) -- safe to gate on since
    /// discover_rx888_usb now brings the device up to its real streaming
    /// firmware before rx888::link_speed_warning reads this (see that
    /// function's own doc comment), the same firmware/PID
    /// rx888::initialise itself connects to, not a guess off the
    /// bootloader. Not meaningful for network-discovered boards, which
    /// have no USB link of their own to warn about.
    pub usb_link_speed_warning: Option<&'static str>,
    /// Found by broadcast, but its address isn't on the subnet of the
    /// interface it answered on -- typically a self-assigned 169.254.x.x
    /// address because the radio got no answer from DHCP (a loose cable,
    /// or the radio powered up before the router). Broadcasts reach it,
    /// so it lists, but this machine has no route to it: Start's packets
    /// go to the default gateway and the radio never sends any data.
    /// REAL CASE (2026-12-22, ANAN-8000DLE at 169.254.236.232, PC on
    /// 192.168.1.0/24): "waiting for samples", nothing else. A warning,
    /// not a block (see discovery_ui.rs): a hand-added route still works.
    pub off_subnet: bool,
}

impl Device {
    /// Parse a Protocol 1 (Metis) discovery reply.
    /// Layout: <0xEF><0xFE><status><MAC 6 bytes><fw version><board id>...
    fn from_p1_reply(buf: &[u8], src: SocketAddr, my_address: SocketAddr) -> Option<Device> {
        if buf.len() < 21 {
            return None;
        }
        let status = buf[2];
        let mac = [buf[3], buf[4], buf[5], buf[6], buf[7], buf[8]];
        let version = buf[9];
        let board_id = buf[10];
        let (board, adcs, supported_receivers, supported_transmitters, frequency_min, frequency_max) =
            board_info_p1(board_id, version, buf[19], buf[20], buf[3..7] == HL2_MAC_PREFIX);

        Some(Device {
            address: src,
            my_address,
            device: board_id,
            board,
            protocol: 1,
            version,
            status,
            mac,
            supported_receivers,
            supported_transmitters,
            adcs,
            frequency_min,
            frequency_max,
            usb_link_speed_warning: None,
            off_subnet: false,
        })
    }

    /// Parse a Protocol 2 discovery reply.
    /// Layout: <seq 4 bytes><status><MAC 6 bytes><board id><...><fw version>
    fn from_p2_reply(buf: &[u8], src: SocketAddr, my_address: SocketAddr) -> Option<Device> {
        if buf.len() < 14 {
            return None;
        }
        let status = buf[4];
        let mac = [buf[5], buf[6], buf[7], buf[8], buf[9], buf[10]];
        let board_id = buf[11];
        let version = buf[13];
        let (board, adcs, table_receivers, supported_transmitters, frequency_min, frequency_max) =
            board_info_p2(board_id);
        // Byte 20 is the number of DDCs the firmware implements (P2 spec;
        // deskHPSDR logs it as such). It wins over the board table, which
        // only knows the board type: REAL REPORT (2026-11-01, Brick2, board
        // id 1 = Hermes, 2 DDCs) -- the table's 5 had us enabling DDCs the
        // radio doesn't have. 0 (or a short reply) falls back to the table.
        let supported_receivers = match buf.get(20) {
            Some(&n) if n > 0 => n,
            _ => table_receivers,
        };

        Some(Device {
            address: src,
            my_address,
            device: board_id,
            board,
            protocol: 2,
            version,
            status,
            mac,
            supported_receivers,
            supported_transmitters,
            adcs,
            frequency_min,
            frequency_max,
            usb_link_speed_warning: None,
            off_subnet: false,
        })
    }
}

/// The first four bytes of every Hermes-Lite 2's MAC address: each
/// gateware variant sets 00:1C:C0:A2 and only the last two bytes differ
/// (hermeslite_core.v, variants/*/hermeslite.v), even with an alternate MAC.
const HL2_MAC_PREFIX: [u8; 4] = [0x00, 0x1C, 0xC0, 0xA2];

/// Whether `radio` is on the subnet of the local interface address `mine`
/// with netmask `mask`. No mask known: assume it is (no warning).
fn on_subnet(radio: IpAddr, mine: IpAddr, mask: Option<std::net::Ipv4Addr>) -> bool {
    match (radio, mine, mask) {
        (IpAddr::V4(radio), IpAddr::V4(mine), Some(mask)) => {
            let m = u32::from(mask);
            u32::from(radio) & m == u32::from(mine) & m
        }
        _ => true,
    }
}

/// What to tell the user about a radio with `off_subnet` set (see that
/// field): a short Status word for the Discover window, and the longer
/// explanation for its hover text and the "No data" warning.
pub fn off_subnet_advice(dev: &Device) -> Option<(&'static str, String)> {
    if !dev.off_subnet {
        return None;
    }
    let radio = dev.address.ip();
    let mine = dev.my_address.ip();
    let self_assigned = matches!(radio, IpAddr::V4(v4) if v4.is_link_local());
    Some(if self_assigned {
        (
            "no DHCP address",
            format!(
                "The radio is at {radio}, an address it gave itself because it got no answer from \
                 DHCP when it powered up, so this computer ({mine}) can't reach it and it will send \
                 no data.\n\nCheck the radio's network cable, then power-cycle the radio with the \
                 router already running. Or give the radio a fixed address on {mine}'s network."
            ),
        )
    } else {
        (
            "different subnet",
            format!(
                "The radio is at {radio}, which is not on the same network as this computer's \
                 address on that connection ({mine}), so this computer can't reach it and it will \
                 send no data.\n\nGive the radio an address on {mine}'s network, or this computer \
                 an address on the radio's."
            ),
        )
    })
}

/// Board characteristics for Protocol 1 board IDs.
/// `buf19` is only meaningful for HermesLite2, which reports its receiver
/// count in that byte (mirrors the original code's `buf[19]` lookup).
/// `hl2_mac` says the MAC address starts with [`HL2_MAC_PREFIX`].
fn board_info_p1(
    board_id: u8,
    version: u8,
    buf19: u8,
    buf20: u8,
    hl2_mac: bool,
) -> (Boards, u8, u8, u8, u64, u64) {
    match board_id {
        0 => (Boards::Metis, 1, 5, 1, 0, 61_440_000),
        // A Hermes-Lite 2 can say it's a Hermes: its gateware sends board
        // id 1 unless "identify as Hermes-Lite" is set, and an HL2b2 build
        // reports version 54 whatever it is (usopenhpsdr1.v,
        // hermeslite_core.v). It still fills in byte 19 (its receiver
        // count) and byte 20 (its hardware revision, BOARD, in the low 6
        // bits). REAL REPORT (issue #7, HL2b2 on 74p2 gateware shown as
        // "Hermes v5.4"): taken for a Hermes, it never got the HL2's
        // PA-enable bit (address 0x09 C2 0x08), so +VPA stayed off though
        // the TX LED lit. But Apache's Hermes gateware fills bytes 19 and
        // 20 too (with 0x01, see the next arm; Thetis reads them as Metis
        // version and receiver count),
        // so those alone took an ANAN-10E for an HL2 (REAL REPORT, v0.12.0):
        // the HL2's MAC prefix has to match as well.
        1 if hl2_mac && (1..=31).contains(&(buf20 & 0x3F)) && (1..=12).contains(&buf19) => {
            (Boards::HermesLite2, 1, buf19, 1, 0, 38_400_000)
        }
        // The discovery reply doesn't say how many receivers a Hermes has:
        // after the MAC and version, Apache's Hermes gateware fills the rest
        // with 0x01 (Tx_MAC.v, "send 50 x 0x01s"), so bytes 19 and 20 are
        // always 1. The version tells them apart. The ANAN-10E and 100B
        // (Hermes10E v1.x, `NR = 2` in Hermes.v) build 2 receivers; Hermes
        // and the ANAN-10/100 (v2.x/v3.x, `NR = 4`) build 4. Hermes v1.x
        // from 2012 had 2 as well. Asking for more than that gets a
        // receiver the FPGA doesn't have. REAL REPORT (2026-11-11, ANAN-10E
        // v1.5): "Add Receiver" offered 5.
        1 if version < 20 => (Boards::Hermes, 1, 2, 1, 0, 61_440_000),
        1 => (Boards::Hermes, 1, 4, 1, 0, 61_440_000),
        4 => (Boards::Angelia, 2, 7, 1, 0, 61_440_000),
        5 => (Boards::Orion, 2, 7, 1, 0, 61_440_000),
        6 => {
            // HL2 receives up to 38.4MHz (half its 76.8MHz ADC clock),
            // beyond its 30MHz TX spec -- same as deskHPSDR's
            // old_discovery.c. Matters for a transverter whose IF runs
            // above 30MHz (e.g. 2m on a 28-32MHz IF), whose button was
            // hidden at the old 30.72MHz cap.
            if version < 42 {
                (Boards::HermesLite, 1, 2, 1, 0, 30_720_000)
            } else {
                (Boards::HermesLite2, 1, buf19, 1, 0, 38_400_000)
            }
        }
        10 => (Boards::Orion2, 2, 7, 1, 0, 61_440_000),
        _ => (Boards::Unknown, 1, 1, 1, 0, 61_440_000),
    }
}

/// Board characteristics for Protocol 2 board IDs.
/// Note: these IDs do NOT share numbering with Protocol 1 -- e.g. board id
/// 6 means HermesLite here but Orion2 there. Keep the tables separate.
fn board_info_p2(board_id: u8) -> (Boards, u8, u8, u8, u64, u64) {
    match board_id {
        0 => (Boards::Metis, 1, 5, 1, 0, 61_440_000), // ATLAS
        1 => (Boards::Hermes, 1, 5, 1, 0, 61_440_000),
        2 => (Boards::Hermes2, 1, 5, 1, 0, 61_440_000),
        3 => (Boards::Angelia, 2, 7, 1, 0, 61_440_000),
        4 => (Boards::Orion, 2, 7, 1, 0, 61_440_000),
        5 => (Boards::Orion2, 2, 7, 1, 0, 61_440_000),
        // Real HermesLite2 hardware supports up to 4 receivers (confirmed
        // by the user), not 5 -- this entry is very likely unreachable in
        // practice anyway, since HermesLite2 only actually speaks Protocol
        // 1 (see board_info_p1's buf19-based dynamic lookup, the path a
        // real HL2 unit's discovery reply takes), but corrected for
        // accuracy rather than left silently wrong.
        6 => (Boards::HermesLite2, 1, 4, 1, 0, 38_400_000),
        10 => (Boards::Saturn, 2, 7, 1, 0, 61_440_000),
        _ => (Boards::Unknown, 1, 1, 1, 0, 61_440_000),
    }
}

/// Shared socket setup for both discovery phases.
fn open_socket(bind_addr: SocketAddr, broadcast: bool) -> std::io::Result<UdpSocket> {
    let setup_socket = Socket::new(Domain::for_address(bind_addr), Type::DGRAM, Some(socket2::Protocol::UDP))?;
    setup_socket.set_broadcast(broadcast)?;
    setup_socket.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    setup_socket.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    setup_socket.set_reuse_address(true)?;
    #[cfg(unix)]
    setup_socket.set_reuse_port(true)?;
    setup_socket.bind(&bind_addr.into())?;
    Ok(setup_socket.into())
}

/// Adds `device` unless the same radio (same address, same protocol) was
/// already found via the same local interface. Needed because each
/// discovery round now sends BOTH the global 255.255.255.255 broadcast
/// and the interface's own directed broadcast (see protocol1_discovery's
/// doc comment) -- a radio reachable by both answers both, which
/// otherwise showed up as two identical rows in the Discover window.
/// Keyed on my_address too so a radio genuinely reachable via two
/// different interfaces still lists once per interface, as before.
fn push_unique(devices: &Arc<Mutex<Vec<Device>>>, device: Device) {
    let mut devices = devices.lock().unwrap();
    if !devices.iter().any(|d| {
        d.address == device.address && d.my_address.ip() == device.my_address.ip() && d.protocol == device.protocol
    }) {
        devices.push(device);
    }
}

/// Broadcast a Protocol 1 discovery packet and collect replies until the
/// read timeout fires with nothing pending.
///
/// `directed_broadcast`: this interface's own subnet-directed broadcast
/// address (e.g. 169.254.255.255 for a 169.254.160.149/255.255.0.0
/// interface), if the OS/`network-interface` crate reported one -- see
/// `discover`'s own call site. Real report: a 169.254.0.0/16 (APIPA/
/// direct-connect, no DHCP) setup with the interface and radio in
/// different /24s but the same /16 (e.g. 169.254.160.149 talking to
/// 169.254.34.92) couldn't discover at all. The global 255.255.255.255
/// broadcast below is still attempted first (unchanged, keeps working
/// for everyone else), but on a multi-homed host (a real NIC with its
/// own default route, PLUS a direct-connect link-local interface),
/// Windows in particular is known to not reliably route a global
/// broadcast out whichever interface a socket happens to be bound to --
/// it's resolved against the routing table same as any other
/// destination, which may not pick the link-local interface at all.
/// The interface's own DIRECTED broadcast doesn't have that ambiguity
/// (there's a real routing-table entry for that specific subnet via
/// that specific interface), so send to both rather than relying on
/// the global address alone.
pub fn protocol1_discovery(
    devices: Arc<Mutex<Vec<Device>>>,
    socket_addr: SocketAddr,
    directed_broadcast: Option<std::net::Ipv4Addr>,
    netmask: Option<std::net::Ipv4Addr>,
) {
    let socket = match open_socket(socket_addr, true) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("protocol1_discovery: failed to open socket: {e}");
            return;
        }
    };

    let mut request = [0u8; 63];
    request[0] = 0xEF;
    request[1] = 0xFE;
    request[2] = 0x02;
    let mut sent = false;
    match socket.send_to(&request, ("255.255.255.255", DISCOVERY_PORT)) {
        Ok(_) => sent = true,
        Err(e) => eprintln!("protocol1_discovery: global broadcast send failed: {e}"),
    }
    if let Some(bcast) = directed_broadcast {
        if bcast != std::net::Ipv4Addr::BROADCAST {
            match socket.send_to(&request, (bcast, DISCOVERY_PORT)) {
                Ok(_) => sent = true,
                Err(e) => eprintln!("protocol1_discovery: directed broadcast ({bcast}) send failed: {e}"),
            }
        }
    }
    if !sent {
        return;
    }

    let local_addr = socket.local_addr().unwrap_or(socket_addr);
    let mut buf = [0u8; 1024];
    let deadline = std::time::Instant::now() + REPLY_WINDOW;
    while std::time::Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((amt, src)) if amt == 60 && src.port() == DISCOVERY_PORT => {
                if let Some(mut device) = Device::from_p1_reply(&buf[..amt], src, local_addr) {
                    device.off_subnet = !on_subnet(src.ip(), local_addr.ip(), netmask);
                    push_unique(&devices, device);
                }
            }
            Ok(_) => continue,
            Err(e) if quiet(&e) => break,
            Err(_) => continue, // see quiet()
        }
    }
}

/// Broadcast a Protocol 2 discovery packet and collect replies. See
/// protocol1_discovery's own doc comment for `directed_broadcast`.
pub fn protocol2_discovery(
    devices: Arc<Mutex<Vec<Device>>>,
    socket_addr: SocketAddr,
    directed_broadcast: Option<std::net::Ipv4Addr>,
    netmask: Option<std::net::Ipv4Addr>,
) {
    let socket = match open_socket(socket_addr, true) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("protocol2_discovery: failed to open socket: {e}");
            return;
        }
    };

    let mut request = [0u8; 60];
    request[4] = 0x02;
    let mut sent = false;
    match socket.send_to(&request, ("255.255.255.255", DISCOVERY_PORT)) {
        Ok(_) => sent = true,
        Err(e) => eprintln!("protocol2_discovery: global broadcast send failed: {e}"),
    }
    if let Some(bcast) = directed_broadcast {
        if bcast != std::net::Ipv4Addr::BROADCAST {
            match socket.send_to(&request, (bcast, DISCOVERY_PORT)) {
                Ok(_) => sent = true,
                Err(e) => eprintln!("protocol2_discovery: directed broadcast ({bcast}) send failed: {e}"),
            }
        }
    }
    if !sent {
        return;
    }

    let local_addr = socket.local_addr().unwrap_or(socket_addr);
    let mut buf = [0u8; 1024];
    let deadline = std::time::Instant::now() + REPLY_WINDOW;
    while std::time::Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((amt, src)) if amt == 60 && src.port() == DISCOVERY_PORT => {
                if let Some(mut device) = Device::from_p2_reply(&buf[..amt], src, local_addr) {
                    device.off_subnet = !on_subnet(src.ip(), local_addr.ip(), netmask);
                    push_unique(&devices, device);
                }
            }
            Ok(_) => continue,
            Err(e) if quiet(&e) => break,
            Err(_) => continue, // see quiet()
        }
    }
}

/// Run both discovery phases on every active IPv4 interface.
/// Blocking -- call this from a background thread, not the UI thread.
///
/// `interface_names`: filled in with this machine's own address -> the
/// interface name it belongs to (e.g. "eth0"/"enp3s0") as each interface
/// is probed, so the UI can show a real interface name next to each
/// discovered device's `my_address` (which was previously the only
/// interface-identifying thing shown, despite the discovery window's
/// own "Interface" column heading -- a real report that it was actually
/// just displaying an IP there). Left untouched (not cleared) by
/// `manual_discovery`, which has no interface concept -- a device found
/// that way just won't have an entry here, and the UI falls back to
/// showing its `my_address` alone.
pub fn discover(devices: Arc<Mutex<Vec<Device>>>, interface_names: Arc<Mutex<HashMap<IpAddr, String>>>) {
    devices.lock().unwrap().clear();

    // Called from inside here (after the clear above), not spawned as
    // a separate thread appending to the same `devices` list -- a
    // separate thread racing this function's own `.clear()` could wipe
    // out an Ozy entry that landed first. USB enumeration is fast and
    // independent of the network-interface loop below, so there's no
    // real cost to doing it inline first.
    discover_ozy_usb(&devices);
    discover_rx888_usb(&devices);
    discover_rtlsdr_usb(&devices);
    discover_mirisdr_usb(&devices);
    discover_pluto(&devices);
    discover_saturn_xdma(&devices);

    let interfaces = match NetworkInterface::show() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("discover: failed to enumerate network interfaces: {e}");
            return;
        }
    };

    for itf in interfaces {
        for addr in &itf.addr {
            if let Addr::V4(v4_info) = addr {
                let ip = v4_info.ip;
                // Probe that the interface is actually up/bindable before
                // using it. Port 0 (any free port), as manual_discovery
                // has always used. REAL REPORT (2026-11-12, issue #15):
                // on Windows, discovery found neither of two HL2s that
                // manual addresses reached fine, while Linux found both.
                // This probed fixed port 5000 and discovered from fixed
                // port 50000; Windows reserves UDP port ranges for
                // Hyper-V/WSL/Docker (`netsh int ipv4 show
                // excludedportrange protocol=udp`), commonly taking in
                // 50000, and a failed bind skipped the interface, logged
                // only to a console a Windows GUI app doesn't have. The
                // radios reply to whatever port asked.
                if std::net::UdpSocket::bind((ip, 0)).is_ok() {
                    interface_names.lock().unwrap().insert(IpAddr::V4(ip), itf.name.clone());
                    let socket_address = SocketAddr::new(IpAddr::V4(ip), 0);
                    // See protocol1_discovery's own doc comment --
                    // this interface's own subnet-directed broadcast,
                    // straight from the OS (via the network-interface
                    // crate), not computed/assumed here.
                    protocol1_discovery(Arc::clone(&devices), socket_address, v4_info.broadcast, v4_info.netmask);
                    protocol2_discovery(Arc::clone(&devices), socket_address, v4_info.broadcast, v4_info.netmask);
                } else {
                    eprintln!("discover: interface {} not bindable, skipping", itf.name);
                }
            }
        }
    }
}

/// USB-side counterpart to protocol1_discovery/protocol2_discovery --
/// a synthetic `Device` entry for a plugged-in Ozy, since there's no
/// UDP discovery reply to parse for it. `address`/`my_address` have no
/// real meaning here (there's no network address at all) -- every UI
/// site that would otherwise display or use them checks
/// `board == Boards::Ozy` first and substitutes "USB" instead (see
/// discovery_ui.rs's grid and main.rs's About tab). Real version/ADC
/// counts aren't known until `ozy::initialise` actually talks to the
/// device at connect time -- this entry only needs to be enough for
/// the discovery list to show a selectable "Ozy" row, same as any
/// other.
fn discover_ozy_usb(devices: &Arc<Mutex<Vec<Device>>>) {
    if !ozy::discover() {
        return;
    }
    let sentinel = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
    devices.lock().unwrap().push(Device {
        address: sentinel,
        my_address: sentinel,
        device: 0,
        board: Boards::Ozy,
        protocol: 1,
        version: 0,
        status: 2, // available
        mac: [0; 6],
        // Matches old_protocol.c's own documented Ozy cap ("OZY's tend
        // to hang if the..." -- see radio.rs's start_protocol1_ozy_usb
        // doc comment) rather than the 5 a Metis-class board reports.
        supported_receivers: 2,
        supported_transmitters: 1,
        adcs: 2,
        frequency_min: 0,
        frequency_max: 61_440_000,
        usb_link_speed_warning: None,
        off_subnet: false,
    });
}

/// Sentinel MAC for the synthetic RX-888 `Device` entry below --
/// deliberately different from `discover_ozy_usb`'s `[0; 6]` so the two
/// don't collide (and overwrite each other's persisted Config) if both
/// happen to be plugged in at once.
pub const RX888_SENTINEL_MAC: [u8; 6] = [0, 0, 0, 0, 0, 1];

/// USB-side counterpart to discover_ozy_usb, same reasoning -- no real
/// network address/discovery reply to build a Device from, just a
/// synthetic entry so the RX-888 shows up as a selectable row. Real
/// bring-up (firmware load, ADC rate/attenuator programming) happens at
/// connect time in radio.rs's start_rx888_usb, same as Ozy.
fn discover_rx888_usb(devices: &Arc<Mutex<Vec<Device>>>) {
    if !rx888::discover() {
        return;
    }
    // Best-effort: brings the device up to the streaming PID (if a
    // firmware path is already configured from a prior run) BEFORE the
    // link-speed hint below reads it, so that hint reflects the real
    // firmware's own negotiated speed rather than the bootloader's --
    // see rx888::link_speed_warning's own doc comment for the real
    // report (a warning that never fired) this fixes.
    let firmware_path = Config::load(RX888_SENTINEL_MAC)
        .rx888_firmware_path
        .map(std::path::PathBuf::from)
        .or_else(rx888::default_firmware_path);
    let sentinel = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
    devices.lock().unwrap().push(Device {
        address: sentinel,
        my_address: sentinel,
        device: 0,
        board: Boards::Rx888,
        protocol: 1, // meaningless for this board -- see Boards::Rx888's doc comment
        version: 0,
        status: 2, // available
        mac: RX888_SENTINEL_MAC,
        // ADDED (2026-09-20, real request: "can we have more than 1 DDC
        // for the RX888") -- up from v1's single-receiver-only scope.
        // RAISED from an initial cap of 3 to 8 after real-hardware
        // confirmation ("CPU usage with 3 running is no problem on this
        // PC") once each DDC got its own worker thread (see
        // rx888_receiver_loop's own doc comment) rather than all
        // running sequentially on one -- with that change, this cap is
        // no longer really about single-core CPU budget at all so much
        // as "how many receivers is anyone plausibly going to want on
        // one wideband capture" -- still NOT a hardware limit (unlike a
        // real P1/P2 board's own reported count) -- see start_rx888_usb's
        // own doc comment on the real_receivers sizing it drives.
        supported_receivers: 8,
        supported_transmitters: 0, // receive-only hardware
        adcs: 1,
        frequency_min: 0,
        frequency_max: (rx888::DEFAULT_SAMPLE_RATE_HZ / 2) as u64,
        // See rx888::link_speed_warning's own doc comment -- lets the
        // Discover window's Status column warn about a too-slow USB
        // link/cable before the user ever tries to connect, not just
        // fail clearly once they do (radio.rs's start_rx888_usb hits
        // the same check again at connect time, via rx888::initialise).
        usb_link_speed_warning: rx888::link_speed_warning(firmware_path.as_deref()),
        off_subnet: false,
    });
}

/// A device identified by its USB port (usb_port::port_mac) with no
/// config of its own yet starts from the single shared config every
/// device of its type used before, so upgrading doesn't lose settings.
fn adopt_legacy_config(mac: [u8; 6]) {
    let legacy = usb_port::legacy_mac(mac[5]);
    if !Config::exists(mac) && Config::exists(legacy) {
        Config::load(legacy).save(mac);
    }
}

/// Same idea as discover_rx888_usb: a synthetic row per plugged-in
/// RTL-SDR dongle, each keyed by the USB port it's in (see usb_port.rs
/// for why not its serial). Nothing is opened here -- a dongle is only
/// claimed (and the Linux DVB-T driver detached) at connect time, in
/// rtlsdr::initialise.
fn discover_rtlsdr_usb(devices: &Arc<Mutex<Vec<Device>>>) {
    let sentinel = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
    for mac in rtlsdr::discover() {
        adopt_legacy_config(mac);
        devices.lock().unwrap().push(Device {
            address: sentinel,
            my_address: sentinel,
            device: 0,
            board: Boards::RtlSdr,
            protocol: 1, // meaningless for this board -- see Boards::RtlSdr's doc comment
            version: 0,
            status: 2, // available
            mac,
            // One receiver: unlike the RX-888's whole-HF capture, extra
            // receivers here could only live inside the dongle's own
            // ~1.5MHz window, which isn't wired up (yet).
            supported_receivers: 1,
            supported_transmitters: 0, // receive-only hardware
            adcs: 1,
            // 0, not the tuner's ~24MHz floor: below that, direct sampling
            // (Settings -> RX) covers HF on a modified dongle. Leaving the
            // HF band buttons available is what makes that reachable.
            frequency_min: 0,
            frequency_max: rtlsdr::FREQUENCY_MAX_HZ,
            usb_link_speed_warning: None,
            off_subnet: false,
        });
    }
}

/// Same idea as discover_rtlsdr_usb, for MSi2500 sticks -- one row per
/// stick, each keyed by the USB port it's in. Nothing is opened here --
/// see mirisdr::initialise.
fn discover_mirisdr_usb(devices: &Arc<Mutex<Vec<Device>>>) {
    let sentinel = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
    for (_, mac) in mirisdr::discover() {
        adopt_legacy_config(mac);
        devices.lock().unwrap().push(Device {
            address: sentinel,
            my_address: sentinel,
            device: 0,
            board: Boards::MsiSdr,
            protocol: 1, // meaningless for this board -- see Boards::MsiSdr's doc comment
            version: 0,
            status: 2, // available
            mac,
            // One receiver, same reasoning as discover_rtlsdr_usb.
            supported_receivers: 1,
            supported_transmitters: 0, // receive-only hardware
            adcs: 1,
            // The MSi001's AM path covers HF natively (see mirisdr.rs).
            frequency_min: 0,
            frequency_max: mirisdr::FREQUENCY_MAX_HZ,
            usb_link_speed_warning: None,
            off_subnet: false,
        });
    }
}

/// Probes for a Pluto at its default address, at the .1 of any local
/// subnet where this machine is .10 -- the address the Pluto's own DHCP
/// server hands out, so this also finds one whose config.txt moved it
/// off 192.168.2.1 -- and at whatever answers an mDNS query for iiod
/// (pluto::mdns_discover), which finds one on Ethernet wherever the
/// network put it. A Pluto reachable both ways lists once per address,
/// sharing its settings (they're keyed by its serial).
fn discover_pluto(devices: &Arc<Mutex<Vec<Device>>>) {
    let mut candidates = vec![pluto::DEFAULT_IP];
    let mut local = Vec::new();
    if let Ok(interfaces) = NetworkInterface::show() {
        for itf in interfaces {
            for addr in &itf.addr {
                if let Addr::V4(v4) = addr {
                    local.push(v4.ip);
                    let o = v4.ip.octets();
                    let ip = IpAddr::V4(std::net::Ipv4Addr::new(o[0], o[1], o[2], 1));
                    if o[3] == 10 && !candidates.contains(&ip) {
                        candidates.push(ip);
                    }
                }
            }
        }
    }
    for ip in pluto::mdns_discover(&local) {
        if !candidates.contains(&ip) {
            candidates.push(ip);
        }
    }
    for ip in candidates {
        if let Some(info) = pluto::probe(ip) {
            devices.lock().unwrap().push(pluto_device(&info));
        }
    }
}

/// An ANAN G2 seen from its own Raspberry Pi through XDMA (saturn.rs),
/// rather than over the network through p2app: board Saturn, Protocol 2,
/// with the USB boards' "no address" sentinel -- which is what
/// Device::is_saturn_xdma looks for. In use by another program (p2app,
/// piHPSDR) it's listed as running, so it can't be picked; with firmware
/// saturn.rs doesn't know it's listed with the reason, also unpickable.
fn discover_saturn_xdma(devices: &Arc<Mutex<Vec<Device>>>) {
    let Some(found) = crate::saturn::discover() else { return };
    if let Some(who) = &found.in_use_by {
        eprintln!("discover: Saturn XDMA is in use by {who}");
    }
    let sentinel = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
    devices.lock().unwrap().push(Device {
        address: sentinel,
        my_address: sentinel,
        device: 10,
        board: Boards::Saturn,
        protocol: 2,
        version: found.info.minor_version.min(255) as u8,
        status: if found.in_use_by.is_some() { 3 } else { 2 },
        mac: found.mac,
        // The FPGA's ten DDCs.
        supported_receivers: 10,
        supported_transmitters: 1,
        adcs: 2,
        frequency_min: 0,
        frequency_max: 61_440_000,
        usb_link_speed_warning: found.incompatible.then_some("FPGA firmware not supported"),
        off_subnet: false,
    });
}

impl Device {
    /// An ANAN G2 reached through XDMA -- see discover_saturn_xdma.
    pub fn is_saturn_xdma(&self) -> bool {
        self.board == Boards::Saturn && self.address.port() == 0
    }
}

pub(crate) fn pluto_device(info: &pluto::Info) -> Device {
    Device {
        address: info.addr,
        my_address: info.local_addr,
        device: 0,
        board: Boards::Pluto,
        protocol: 1, // meaningless for this board -- see Boards::Pluto's doc comment
        version: 0,
        status: 2, // available
        mac: info.mac(),
        // One receiver, same reasoning as discover_rtlsdr_usb.
        supported_receivers: 1,
        supported_transmitters: 0, // receive-only so far
        adcs: 1,
        frequency_min: info.frequency_min_hz,
        frequency_max: info.frequency_max_hz,
        usb_link_speed_warning: None,
        off_subnet: false,
    }
}

/// Looks up which local network interface (e.g. "eth0"/"enp3s0")
/// currently owns `ip` -- same lookup `discover`'s own interface_names
/// map is built from, but standalone and side-effect-free (no
/// bindability probing, no discovery traffic), for callers that just
/// want a name for an address they already know is in use (e.g. the
/// About tab showing which interface a connected radio's `my_address`
/// belongs to, after the original discover() call -- and its
/// interface_names map -- is long gone).
pub fn interface_name_for(ip: IpAddr) -> Option<String> {
    let interfaces = NetworkInterface::show().ok()?;
    for itf in interfaces {
        for addr in &itf.addr {
            if let Addr::V4(v4_info) = addr {
                if IpAddr::V4(v4_info.ip) == ip {
                    return Some(itf.name.clone());
                }
            }
        }
    }
    None
}

/// Unicast discovery against a specific IP, trying Protocol 1 then
/// Protocol 2. Returns true and appends to `devices` if either replies.
/// Blocking -- call from a background thread.
pub fn manual_discovery(devices: Arc<Mutex<Vec<Device>>>, target_ip: IpAddr) -> bool {
    let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let socket = match open_socket(bind_addr, false) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("manual_discovery: failed to open socket: {e}");
            return false;
        }
    };
    let local_addr = socket.local_addr().unwrap_or(bind_addr);
    let target_addr = SocketAddr::new(target_ip, DISCOVERY_PORT);

    // Try Protocol 1 first.
    let mut p1_request = [0u8; 63];
    p1_request[0] = 0xEF;
    p1_request[1] = 0xFE;
    p1_request[2] = 0x02;
    if socket.send_to(&p1_request, target_addr).is_ok() {
        let mut buf = [0u8; 1024];
        if let Ok((amt, src)) = socket.recv_from(&mut buf) {
            if amt == 60 && src.ip() == target_ip {
                if let Some(device) = Device::from_p1_reply(&buf[..amt], src, local_addr) {
                    devices.lock().unwrap().push(device);
                    return true;
                }
            }
        }
    }

    // Fall back to Protocol 2.
    let mut p2_request = [0u8; 60];
    p2_request[4] = 0x02;
    if socket.send_to(&p2_request, target_addr).is_ok() {
        let mut buf = [0u8; 1024];
        if let Ok((amt, src)) = socket.recv_from(&mut buf) {
            if amt == 60 && src.ip() == target_ip {
                if let Some(device) = Device::from_p2_reply(&buf[..amt], src, local_addr) {
                    devices.lock().unwrap().push(device);
                    return true;
                }
            }
        }
    }

    // Not an HPSDR radio -- perhaps a Pluto with a non-default address.
    if let Some(info) = pluto::probe(target_ip) {
        devices.lock().unwrap().push(pluto_device(&info));
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An HL2b2 on 74p2 gateware identifying as a Hermes (board id 1,
    /// version 54, per usopenhpsdr1.v): its receiver count (byte 19) and
    /// hardware revision (byte 20) with its MAC prefix give it away, so it's
    /// a Hermes-Lite 2 -- while a real Hermes stays a Hermes (issue #7).
    #[test]
    fn hl2_identifying_as_hermes_is_a_hermes_lite_2() {
        let mut reply = vec![0u8; 60];
        reply[..3].copy_from_slice(&[0xEF, 0xFE, 0x02]);
        reply[3..9].copy_from_slice(&[0x00, 0x1C, 0xC0, 0xA2, 0x13, 0x01]);
        reply[9] = 54;
        reply[10] = 1;
        reply[19] = 4; // NR
        reply[20] = 2; // BOARD = hl2b2, no bandscope bits
        let addr: SocketAddr = "192.168.1.30:1024".parse().unwrap();
        let hl2 = Device::from_p1_reply(&reply, addr, addr).unwrap();
        assert_eq!((hl2.board, hl2.supported_receivers), (Boards::HermesLite2, 4));
        reply[19] = 0;
        reply[20] = 0;
        assert_eq!(Device::from_p1_reply(&reply, addr, addr).unwrap().board, Boards::Hermes);
        // An ANAN-10E fills bytes 19 and 20 too, but isn't an HL2's MAC
        // (REAL REPORT, v0.12.0 showed one as a Hermes-Lite 2).
        let anan10e = apache_hermes_reply(15);
        let device = Device::from_p1_reply(&anan10e, addr, addr).unwrap();
        assert_eq!(device.board, Boards::Hermes);
    }

    /// A discovery reply as Apache's Hermes gateware sends it (Tx_MAC.v):
    /// MAC, version, then 0x01 to the end -- board id 1 included.
    fn apache_hermes_reply(version: u8) -> Vec<u8> {
        let mut reply = vec![0x01u8; 60];
        reply[..3].copy_from_slice(&[0xEF, 0xFE, 0x02]);
        reply[3..9].copy_from_slice(&[0x00, 0x04, 0xA3, 0x12, 0x34, 0x56]);
        reply[9] = version;
        reply
    }

    /// An ANAN-10E/100B (Hermes10E v1.5) has 2 receivers and no room for
    /// PureSignal's feedback on receivers 3 and 4; Hermes and the ANAN-10/100
    /// (v3.3, v3.2) have 4.
    #[test]
    fn hermes_receivers_follow_the_firmware() {
        let addr: SocketAddr = "192.168.1.45:1024".parse().unwrap();
        for (version, receivers) in [(15, 2), (33, 4), (32, 4)] {
            let device = Device::from_p1_reply(&apache_hermes_reply(version), addr, addr).unwrap();
            assert_eq!((device.board, device.supported_receivers), (Boards::Hermes, receivers), "v{version}");
            assert_eq!(
                crate::radio::puresignal_supported(1, device.board, device.supported_receivers),
                receivers == 4,
                "v{version}"
            );
        }
    }

    /// A Brick2's real P2 discovery reply (from a Wireshark capture,
    /// 2026-11-01): board id 1 (Hermes), 2 DDCs in byte 20.
    #[test]
    fn p2_reply_takes_the_ddc_count_from_the_radio() {
        let mut reply = vec![0u8; 60];
        reply[4..24].copy_from_slice(&[
            0x02, 0x00, 0x1c, 0xc0, 0xa2, 0x22, 0x5c, 0x01, 0x26, 0x78, 0, 0, 0, 0, 0, 0, 0x02, 0x01, 0, 0,
        ]);
        let addr: SocketAddr = "192.168.1.22:1024".parse().unwrap();
        let device = Device::from_p2_reply(&reply, addr, addr).unwrap();
        assert_eq!(device.board, Boards::Hermes);
        assert_eq!(device.supported_receivers, 2);
        // Its receivers start at DDC0: no DDC0/DDC1 reservation.
        assert!(!crate::radio::puresignal_supported(2, device.board, device.supported_receivers));
        // A reply without the count keeps the board table's.
        reply[20] = 0;
        assert_eq!(Device::from_p2_reply(&reply, addr, addr).unwrap().supported_receivers, 5);
    }

    /// The real case: an ANAN-8000DLE that missed DHCP answered from
    /// 169.254.236.232 on a 192.168.1.118/24 interface.
    #[test]
    fn radio_off_the_interface_subnet_is_flagged() {
        let ip = |s: &str| -> IpAddr { s.parse().unwrap() };
        let mask24 = Some("255.255.255.0".parse().unwrap());
        assert!(on_subnet(ip("192.168.1.113"), ip("192.168.1.118"), mask24));
        assert!(!on_subnet(ip("169.254.236.232"), ip("192.168.1.118"), mask24));
        // Direct connection, both self-assigned: same /16, different /24.
        assert!(on_subnet(ip("169.254.34.92"), ip("169.254.160.149"), Some("255.255.0.0".parse().unwrap())));
        assert!(on_subnet(ip("10.0.0.1"), ip("192.168.1.118"), None));

        let mut reply = vec![0u8; 60];
        reply[4] = 2;
        reply[11] = 5; // Orion2
        let mine: SocketAddr = "192.168.1.118:40000".parse().unwrap();
        let mut dev = Device::from_p2_reply(&reply, "169.254.236.232:1024".parse().unwrap(), mine).unwrap();
        assert!(off_subnet_advice(&dev).is_none());
        dev.off_subnet = true;
        assert_eq!(off_subnet_advice(&dev).unwrap().0, "no DHCP address");
        dev.address = "10.1.1.5:1024".parse().unwrap();
        assert_eq!(off_subnet_advice(&dev).unwrap().0, "different subnet");
    }
}
