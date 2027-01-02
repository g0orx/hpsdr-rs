/*
    Protocol 1 (Metis/old protocol) and Protocol 2 start-and-stream
    implementation.

    RX frame layout and register encoding confirmed against the user's
    own old_protocol.c / new_protocol.c and the official openHPSDR
    Ethernet Protocol v4.3 spec, rather than reconstructed from public
    docs alone -- see inline notes for the handful of RX pieces that
    are still educated assumptions rather than verified.

    TX (MOX/PTT + TX audio/IQ streaming) is NOT held to that same bar.
    None of it has a confirmed reference -- see the module notes on
    fill_tx_payload (P1) and the "Protocol 2 TX (DUC) IQ streaming"
    section (P2) below for exactly what's guessed and how each guess
    is designed to fail closed (no transmission) rather than fail open
    (unintended transmission) if wrong. Bench-test into a dummy load
    at reduced drive before ever keying into an antenna.
*/

use crate::discovery::{Boards, Device};
use crate::ozy;
use crate::mirisdr;
use crate::pluto;
use crate::rtlsdr;
use crate::transponder;
use crate::rx888;
use std::collections::VecDeque;
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA_PORT: u16 = 1024; // same port as discovery, confirmed
const USB_FRAME_SIZE: usize = 512;
const HEADER_SIZE: usize = 8; // 0xEF 0xFE 0x01 <endpoint> <4-byte seq>
const PACKET_SIZE: usize = HEADER_SIZE + USB_FRAME_SIZE * 2; // 1032

const EP_COMMAND_AUDIO: u8 = 0x02; // host -> radio
const EP_IQ_DATA: u8 = 0x06; // radio -> host, narrowband IQ
// Kept for the endpoint-ID reference even though unused -- real
// protocol constant, not scaffolding.
#[allow(dead_code)]
const EP_WIDEBAND: u8 = 0x04; // radio -> host, wideband (ignored for now)

// Protocol 2 -- fixed ports per the openHPSDR Ethernet Protocol v4.3 spec.
const P2_GENERAL_PORT: u16 = 1024;
const P2_DDC_SPECIFIC_PORT: u16 = 1025;
const P2_TX_SPECIFIC_PORT: u16 = 1026;
const P2_HIGH_PRIORITY_PORT: u16 = 1027;
const P2_DDC0_IQ_PORT: u16 = 1035; // DDC1 = 1036, DDC2 = 1037, ...
// Confirmed by the user: separate from P2_TX_SPECIFIC_PORT above, which
// only carries the small TX-specific *config* packet (DAC count, DUC
// rate/size) -- the actual outgoing DUC IQ audio stream itself goes
// here instead. An earlier version of this file guessed 1026 (reusing
// the config port) for this, which was wrong -- see p2_tx_iq_loop.
const P2_TX_IQ_PORT: u16 = 1029;
// Destination port for streaming locally-demodulated RX audio TO the
// radio's own local audio output -- confirmed against piHPSDR's
// new_protocol.c/new_protocol.h (AUDIO_FROM_HOST_PORT). Named "from
// host" from the radio's perspective (audio flowing FROM the host TO
// the radio), the mirror image of P2_TX_IQ_PORT's own naming. See
// p2_rx_audio_loop.
const P2_AUDIO_PORT: u16 = 1028;
// Incoming (radio -> host) source port for the radio's own
// high-priority status packets -- confirmed by the user: the host is
// expected to respond with a fresh outgoing High Priority packet (port
// P2_HIGH_PRIORITY_PORT above) whenever one of these arrives, in
// addition to sending on content change. Same numeric value as
// P2_DDC_SPECIFIC_PORT above by protocol convention, but a completely
// different thing -- that's the *outgoing* DDC-config destination
// port, this is an *incoming* source port. See p2_receiver_loop.
const P2_HP_STATUS_SOURCE_PORT: u16 = 1025;
const P2_PACKET_SIZE: usize = 1444; // General/DDC-specific/High-Priority and DDC IQ -- NOT the TX-specific packet, see P2_TX_SPECIFIC_PACKET_SIZE
const P2_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(250);
const P2_DSP_CLOCK_HZ: f64 = 122_880_000.0; // Hermes/Angelia/Orion; fixed for v1

/// Where a Protocol 2 session's packets go: a network radio's UDP socket,
/// or an ANAN G2's FPGA through XDMA (saturn.rs) when running on the G2's
/// own Pi. The same packets either way -- send_to's port picks what a
/// packet is, and recv_from's source port says what came back -- so the
/// Protocol 2 loops below don't know which they have.
enum P2Socket {
    Udp(UdpSocket),
    Saturn(Arc<crate::saturn::SaturnLink>),
}

impl P2Socket {
    fn try_clone(&self) -> io::Result<P2Socket> {
        Ok(match self {
            P2Socket::Udp(s) => P2Socket::Udp(s.try_clone()?),
            P2Socket::Saturn(link) => P2Socket::Saturn(Arc::clone(link)),
        })
    }

    fn send_to(&self, buf: &[u8], addr: (std::net::IpAddr, u16)) -> io::Result<usize> {
        match self {
            P2Socket::Udp(s) => s.send_to(buf, addr),
            P2Socket::Saturn(link) => {
                link.send(addr.1, buf);
                Ok(buf.len())
            }
        }
    }

    /// Speaker samples queued in a Saturn's FPGA (see p2_rx_audio_loop);
    /// None over the network, where the radio's buffer can't be seen.
    fn speaker_queued_samples(&self) -> Option<u32> {
        match self {
            P2Socket::Udp(_) => None,
            P2Socket::Saturn(link) => Some(link.speaker_queued_samples()),
        }
    }

    /// As UdpSocket::recv_from with the session's 500 ms read timeout.
    fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, std::net::SocketAddr)> {
        match self {
            P2Socket::Udp(s) => s.recv_from(buf),
            P2Socket::Saturn(link) => match link.recv(Duration::from_millis(500)) {
                Some((port, packet)) => {
                    let n = packet.len().min(buf.len());
                    buf[..n].copy_from_slice(&packet[..n]);
                    Ok((n, std::net::SocketAddr::from(([0, 0, 0, 0], port))))
                }
                None => Err(io::Error::from(io::ErrorKind::TimedOut)),
            },
        }
    }
}

/// How many IQ samples to keep buffered per receiver before dropping the
/// oldest. ~2 seconds at 48kHz; tune once real DSP consumption exists.
/// How many IQ samples to keep buffered per receiver before dropping the
/// oldest. Deliberately small (~0.25s at 48kHz) -- this is a FIFO with
/// no catch-up mechanism, so any backlog that accumulates becomes
/// permanent added latency rather than self-correcting. A small cap
/// bounds worst-case latency rather than papering over a timing
/// mismatch by delaying everything.
const IQ_BUFFER_CAPACITY: usize = 12_000;

/// TX-direction counterpart of IQ_BUFFER_CAPACITY -- same "small,
/// drop-oldest" reasoning. Sized generously since TX IQ can be
/// produced at a higher rate (DUC rate, e.g. 192ksps) than RX IQ is
/// consumed from, but still bounded so a stall doesn't grow key-down
/// latency without limit.
const TX_IQ_BUFFER_CAPACITY: usize = 100_000;

/// The end of an over: what is still queued for the radio when MOX drops.
///
/// REAL REPORT (ThetisLink tester, ANAN-7000DLE P2, measured): at PTT
/// release the end of every transmission was missing on air and came out
/// at the start of the next one instead. tx_iq still held the last tens
/// of ms of IQ when MOX dropped, the sender stopped sending it, and it
/// stayed queued until the next key-down; and WDSP's TXA chain still
/// held the end of the speech (tx.rs). Now tx.rs runs the chain out into
/// tx_iq when MOX drops (and sets `tail_queued`), and the sender (P1's
/// sender_loop, P2's p2_tx_iq_loop, through TxDrain) keeps the radio
/// keyed and sending until tx_iq is empty, then unkeys it once.
/// `radio_keyed` says so meanwhile, for the P2 MOX bit and the receivers'
/// mute (which would otherwise open while the radio still transmits).
/// Boards whose sender doesn't drain leave `radio_keyed` false: readers
/// always take `mox || radio_keyed`.
#[derive(Clone, Default)]
pub struct TxEnd {
    /// The radio is keyed: MOX, or still sending the end of the over.
    pub radio_keyed: Arc<AtomicBool>,
    /// Set by tx.rs once the end of the over is in tx_iq (and at once
    /// for an over with nothing to run out); cleared while transmitting.
    pub tail_queued: Arc<AtomicBool>,
    /// RadioSession::force_mox_off: unkey at once, nothing drained.
    /// Cleared by the sender at the next key-down (CAT, TCI and MIDI set
    /// `mox` directly, not through set_mox).
    pub unkey_now: Arc<AtomicBool>,
}

impl TxEnd {
    /// Whether the radio is transmitting: MOX, or the end of the over.
    pub fn transmitting(&self, mox: &AtomicBool) -> bool {
        mox.load(Ordering::Relaxed) || self.radio_keyed.load(Ordering::Relaxed)
    }
}

/// How long the sender waits after MOX drops for tx.rs's run-out of the
/// TXA chain (TxEnd::tail_queued) when tx_iq has run dry first.
const TX_DRAIN_TAIL_WAIT: Duration = Duration::from_millis(100);
/// The most the radio stays keyed after MOX drops, whatever is queued.
pub(crate) const TX_DRAIN_MAX: Duration = Duration::from_millis(400);

/// One sender's view of TxEnd: decides, packet by packet, whether the
/// radio is keyed. See TxEnd.
/// HPSDR_TXEND_TRACE=1: timing lines for the end of each over, on stderr
/// (the TX thread, the drain, the receivers), to compare.
pub fn tx_end_trace(msg: impl FnOnce() -> String) {
    static START: std::sync::OnceLock<Option<Instant>> = std::sync::OnceLock::new();
    if let Some(start) = START.get_or_init(|| std::env::var_os("HPSDR_TXEND_TRACE").map(|_| Instant::now())) {
        eprintln!("txend {:9.1} ms  {}", start.elapsed().as_secs_f64() * 1000.0, msg());
    }
}

/// HPSDR_MIC_TRACE=1: once a second, on stderr, the level of the radio's
/// own mic samples as they arrive (P1 and P2), before anything in
/// hpsdr-rs touches them, with the mic bits last sent to the radio. REAL
/// REPORTS (ANAN-8000DLE on P2, and a G2): Mic level didn't move when
/// Radio Mic Boost was switched on -- this tells the radio not boosting
/// apart from the meter not showing the radio's mic.
fn mic_trace(sample: f32) {
    struct Trace {
        start: Instant,
        samples: u64,
        peak: f32,
        sum: f64,
        sum_sq: f64,
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("HPSDR_MIC_TRACE").is_some()) {
        return;
    }
    static TRACE: Mutex<Option<Trace>> = Mutex::new(None);
    let mut guard = TRACE.lock().unwrap();
    let t = guard.get_or_insert_with(|| Trace { start: Instant::now(), samples: 0, peak: 0.0, sum: 0.0, sum_sq: 0.0 });
    t.samples += 1;
    t.peak = t.peak.max(sample.abs());
    t.sum += sample as f64;
    t.sum_sq += sample as f64 * sample as f64;
    if t.start.elapsed() >= Duration::from_secs(1) {
        let n = t.samples as f64;
        let dc = t.sum / n;
        let rms = (t.sum_sq / n - dc * dc).max(0.0).sqrt();
        let db = |v: f64| if v > 0.0 { format!("{:.1} dBFS", 20.0 * v.log10()) } else { "silent".to_string() };
        let bits = P2_MIC_BITS_SENT.load(Ordering::Relaxed);
        eprintln!(
            "mic trace: {} samples, peak {}, sound {} rms, dc {:+.4}; Mic Boost setting {}, P2 byte 50 last sent {}",
            t.samples,
            db(t.peak as f64),
            db(rms),
            dc,
            if MIC_BOOST.load(Ordering::Relaxed) { "on" } else { "off" },
            if bits > 0xff { "(none yet)".to_string() } else { format!("0x{bits:02x}") },
        );
        *t = Trace { start: Instant::now(), samples: 0, peak: 0.0, sum: 0.0, sum_sq: 0.0 };
    }
}

/// P2 TX-specific byte 50 as last sent, for mic_trace; above 0xff until
/// one has been.
static P2_MIC_BITS_SENT: AtomicU32 = AtomicU32::new(0x100);

struct TxDrain {
    end: TxEnd,
    keyed: bool,
    since: Option<Instant>,
}

impl TxDrain {
    fn new(end: TxEnd) -> Self {
        Self { end, keyed: false, since: None }
    }

    /// Whether the next packet keys the radio (and carries TX IQ).
    /// `packet_floats`: the floats of tx_iq one packet takes; `cw`: CW
    /// unkeys at once, for break-in's turnaround. When the drain ends,
    /// whatever is left in tx_iq is dropped.
    fn keyed(&mut self, mox: bool, cw: bool, tx_iq: &Mutex<VecDeque<f32>>, packet_floats: usize) -> bool {
        if mox {
            if !self.keyed {
                self.keyed = true;
                self.end.unkey_now.store(false, Ordering::Relaxed);
                self.end.radio_keyed.store(true, Ordering::Relaxed);
            }
            self.since = None;
            return true;
        }
        if !self.keyed {
            return false;
        }
        if self.since.is_none() {
            let queued = tx_iq.lock().unwrap().len();
            tx_end_trace(|| format!("drain: MOX dropped, {} IQ pairs queued", queued / 2));
        }
        let elapsed = self.since.get_or_insert_with(Instant::now).elapsed();
        let queued = tx_iq.lock().unwrap().len();
        let more = !cw
            && !self.end.unkey_now.load(Ordering::Relaxed)
            && elapsed < TX_DRAIN_MAX
            && (queued >= packet_floats
                || (queued > 0 && self.end.tail_queued.load(Ordering::Relaxed))
                || (!self.end.tail_queued.load(Ordering::Relaxed) && elapsed < TX_DRAIN_TAIL_WAIT));
        if more {
            return true;
        }
        tx_end_trace(|| {
            format!(
                "drain: radio unkeyed {:.1} ms after MOX dropped, {} pairs left, cw {cw}, unkey_now {}, tail_queued {}",
                elapsed.as_secs_f64() * 1000.0,
                queued / 2,
                self.end.unkey_now.load(Ordering::Relaxed),
                self.end.tail_queued.load(Ordering::Relaxed)
            )
        });
        tx_iq.lock().unwrap().clear();
        self.keyed = false;
        self.since = None;
        self.end.radio_keyed.store(false, Ordering::Relaxed);
        false
    }
}

/// Same "small, bounded, drop-oldest" reasoning as the other buffers
/// here -- a backlog becomes added key-down latency, not something
/// that self-corrects. Mono audio at 48kHz, ~0.5s, matching audio.rs's
/// own MIC_BUFFER_CAPACITY for the same reason (this is the TCI-client
/// counterpart of that local-mic buffer).
const TCI_TX_AUDIO_CAPACITY: usize = 24_000;

/// Same "small, bounded, drop-oldest" reasoning as TCI_TX_AUDIO_CAPACITY
/// above -- radio-sourced mic audio (see RadioSession::radio_mic_audio).
const RADIO_MIC_AUDIO_CAPACITY: usize = 24_000;

/// RadioSession::tx_audio_source values. Auto is the long-standing
/// default (TCI-sourced audio preferred whenever a TCI client is
/// actively sending it, falling back to the local mic otherwise --
/// see tx.rs's run() for the exact priority). LocalMic exists because
/// WSJT-X's own TCI audio generation has a confirmed, real bug (its
/// TCITransceiver.cpp reuses a stale slot in an 8-entry ring buffer
/// roughly 1-in-8 messages) that a real side-by-side recording
/// confirmed by ear: the local mic path -- fed from WSJT-X's own
/// soundcard output via rigctl+pipewire, same audio content, no TCI
/// audio stream involved at all -- was clean, while the TCI-sourced
/// recording of the same transmission was audibly rough. This lets a
/// TCI client (WSJT-X) keep driving frequency/mode/PTT while sidestepping
/// its own broken audio path entirely, routing local mic input (e.g.
/// WSJT-X's own audio output looped back via pipewire) into the TX
/// chain instead -- not just falling back to it on underrun, like Auto
/// already does, but using it exclusively regardless of whether the
/// TCI client is also sending audio.
pub const TX_AUDIO_SOURCE_AUTO: u8 = 0;
pub const TX_AUDIO_SOURCE_RADIO_MIC: u8 = 1;
pub const TX_AUDIO_SOURCE_LOCAL_MIC: u8 = 2;

/// Which analog front-end/filter addon board is physically fitted --
/// same 5-way choice as piHPSDR's own `filter_board` (radio.h), values
/// kept in the same order for easy cross-reference against that
/// reference implementation, though nothing here depends on the actual
/// numbers matching (this is never sent to the radio as-is, only used
/// to decide which bits/bytes p1_build_packet/p2_general_packet set).
/// Default (see RadioSession::filter_board's own doc comment) is ALEX,
/// not NONE -- this project unconditionally enabled Alex's front-end
/// register bits before this setting existed at all, so ALEX is the
/// behavior-preserving default for every existing config; NONE is an
/// explicit opt-out for a plain Hermes/Metis board with no Alex
/// daughterboard fitted at all.
pub const FILTER_BOARD_NONE: u8 = 0;
pub const FILTER_BOARD_ALEX: u8 = 1;
pub const FILTER_BOARD_APOLLO: u8 = 2;
pub const FILTER_BOARD_CHARLY25: u8 = 3;
pub const FILTER_BOARD_N2ADR: u8 = 4;

/// Just an initial-capacity hint for the queue below (like the other
/// constants here) -- the actual enforced drop-oldest bound is
/// spectrum.rs's own AUDIO_BUFFER_CAPACITY (also 14,400, same value),
/// since that's where samples are pushed in. Kept as its own constant
/// rather than importing spectrum.rs's private one, matching this
/// file's existing pattern of not sharing buffer-size constants across
/// modules.
const RX_AUDIO_TO_RADIO_CAPACITY: usize = 14_400;

/// Confirmed against rustyHPSDR: TWO complete rotations before the
/// Start command -- see start_protocol1's pre-config-rotation doc
/// comment. TESTED AND RULED OUT: bumped to 5 as an experiment (raw
/// UDP packet loss/reordering during this one-time window, theorized
/// to explain an intermittent comb-pattern/sawtooth-audio artifact on
/// 2-ADC P1 boards) -- real hardware testing showed no meaningful
/// improvement (~1-in-5 successful connections either way), which
/// rules out packet loss in THIS window as the/a dominant cause: if it
/// were, 5 independent copies of each command instead of 2 should have
/// made failure astronomically unlikely, not left it at ~80%. Reverted
/// to the confirmed reference value rather than leave an unjustified
/// deviation in place.
const PRE_CONFIG_ROTATIONS: u32 = 2;

/// PureSignal feedback IQ arrives at 192ksps on P2 (confirmed fixed
/// rate -- new_protocol.c hardcodes it for the reserved DDC0/DDC1
/// regardless of any receiver's own configured rate) and is only ever
/// produced while transmitting -- same "small, bounded, drop-oldest"
/// reasoning as TX_IQ_BUFFER_CAPACITY, sized the same for consistency
/// since both run at a similar order-of-magnitude rate.
const PS_FEEDBACK_BUFFER_CAPACITY: usize = 100_000;

#[derive(Copy, Clone, Debug)]
pub struct IqSample {
    pub i: i32,
    pub q: i32,
}

#[derive(Clone, Debug)]
pub struct RadioSettings {
    pub frequency_hz: u32,
    pub sample_rate: u32,
    pub receivers: u8,
    /// RadioSession::powered's starting value: false (Discover's "Start
    /// powered off") connects without starting a network radio streaming.
    pub powered: bool,
    /// PureSignal's INITIAL on/off state for this session. The 2 extra
    /// "feedback" pseudo-receivers it needs (TX-DAC loopback + off-air RX
    /// feedback) are reserved unconditionally now, regardless of this
    /// value -- see RadioSession::puresignal_enabled and
    /// ps_feedback_config's doc comments for the full story. This value
    /// only seeds that live flag's starting point; toggling it
    /// afterward is `RadioSession::set_puresignal_enabled`, a true live
    /// setting on both protocols (no reconnect).
    pub puresignal_enabled: bool,
    /// Whether to reserve PureSignal's 2 feedback receivers for this
    /// session at all (set at connect). Off gives them back to "Add
    /// Receiver" -- the board then behaves as if it had no PureSignal
    /// support, and `puresignal_enabled` must be false.
    pub puresignal_reserve: bool,
    /// Initial value for RadioSession::rx_attenuation (P1, standard
    /// boards only) -- see that field's doc comment. main.rs loads
    /// this from Config, falling back to this struct's own default
    /// for a never-saved config.
    pub rx_attenuation: u32,
    /// Initial value for RadioSession::ps_tx_attenuation -- see that
    /// field's doc comment (standard boards only, both protocols; not a
    /// PureSignal-only concept despite the name).
    pub ps_tx_attenuation: u32,
    /// Initial value for RadioSession::diversity_enabled -- see that
    /// field's doc comment. Fixed at session-start time, same as
    /// `puresignal_enabled` (and mutually exclusive with it -- see
    /// main.rs's Settings UI).
    pub diversity_enabled: bool,
    /// Initial values for RadioSession::diversity_gain_db/
    /// diversity_phase_deg -- unlike diversity_enabled these ARE live,
    /// this is just their starting point on connect.
    pub diversity_gain_db: f32,
    pub diversity_phase_deg: f32,
    /// Initial values for RadioSession::rit_enabled/rit_offset_hz/
    /// xit_enabled/xit_offset_hz -- see those fields' doc comments.
    /// Seeded here (rather than left at 0/false and pushed in
    /// afterward) so the shared atomics already match the restored UI
    /// state on the very first frame -- see main.rs's per-frame sync
    /// block for why starting them unequal to the just-restored
    /// ConnectedState fields would incorrectly look like an external
    /// (network) change on that first frame and clobber the restore.
    pub rit_enabled: bool,
    pub rit_offset_hz: i32,
    pub xit_enabled: bool,
    pub xit_offset_hz: i32,
    /// Classic Ozy hardware only (see start_protocol1_ozy_usb) -- paths
    /// to the user-supplied FX2 firmware (.hex) and FPGA bitstream
    /// (.rbf) files, set in Settings and loaded from Config the same
    /// way rx_attenuation is (main.rs's connect flow). Connecting to an
    /// Ozy device with either unset fails immediately with a clear
    /// error rather than attempting anything over USB.
    pub ozy_firmware_path: Option<String>,
    pub ozy_fpga_path: Option<String>,
    /// RX-888 Mk2 only (see start_rx888_usb) -- path to the user-
    /// supplied Cypress FX3 RAM image (SDDC_FX3.img), set in the
    /// Discover window's "RX-888 USB setup" and loaded from Config the
    /// same way ozy_firmware_path is.
    pub rx888_firmware_path: Option<String>,
    /// RTL-SDR only -- initial values for rtlsdr::Controls (see its
    /// doc comment).
    pub rtlsdr_direct_sampling: u8,
    pub rtlsdr_tuner_agc: bool,
    /// MSi2500 / Pluto only: stream at mirisdr::WIDE_SAMPLE_RATE_HZ /
    /// pluto::WIDE_SAMPLE_RATE_HZ (see their doc comments). Read at
    /// connect; the device is never reopened at runtime (see DongleRate).
    pub mirisdr_wide: bool,
    /// Pluto only: run the normal stream at pluto::DIRECT_SAMPLE_RATE_HZ
    /// without the FPGA's rate conversion, on firmware where that
    /// misbehaves -- see pluto::fpga_rate_conversion_ok, which main.rs
    /// runs at connect to set this.
    pub pluto_direct: bool,
    /// Ozy only -- initial values for OzyAtlas (see its doc comment).
    /// `None` = automatic (Penelope if one answers at start-up, else
    /// Mercury).
    pub ozy_clock_122_88: Option<u8>,
    pub ozy_clock_10mhz: u8,
    /// Initial value for RadioSession::filter_board -- see that
    /// field's doc comment.
    pub filter_board: u8,
    /// Initial values for RadioSession::charly25_preamp1/2 -- see
    /// those fields' doc comments.
    pub charly25_preamp1: bool,
    pub charly25_preamp2: bool,
    /// Initial value for RadioSession::tx_tail_delay_ms -- see that
    /// field's doc comment.
    pub tx_tail_delay_ms: u32,
}

impl Default for RadioSettings {
    fn default() -> Self {
        Self {
            frequency_hz: 7_100_000, // 40m, arbitrary sensible default
            sample_rate: 48_000,
            receivers: 1, // hardcoded single-receiver for this first version
            powered: true,
            puresignal_enabled: false,
            puresignal_reserve: true,
            // Non-zero rather than 0dB -- see RadioSession::rx_attenuation's
            // doc comment for why 0dB caused real front-end overload.
            rx_attenuation: 12,
            // Non-zero rather than 0dB, same "real front-end overload"
            // reasoning as rx_attenuation just above -- this protects
            // ADC0 from the radio's OWN TX leakage while transmitting
            // (see this field's own doc comment: not a PureSignal-only
            // concept despite the name), confirmed by a real "ADC0
            // Overload while transmitting" report with PureSignal off,
            // where this defaulting to 0dB meant no protection at all.
            // Still well within PureSignal's own comfortable calibration
            // range (0-31dB, targeting a feedback level around 152) if
            // PureSignal gets enabled later.
            ps_tx_attenuation: 20,
            diversity_enabled: false,
            // Neutral starting point -- matches piHPSDR's own default,
            // user tunes by ear/S-meter after enabling.
            diversity_gain_db: 0.0,
            diversity_phase_deg: 0.0,
            rit_enabled: false,
            rit_offset_hz: 0,
            xit_enabled: false,
            xit_offset_hz: 0,
            ozy_firmware_path: None,
            ozy_fpga_path: None,
            rx888_firmware_path: None,
            // Q-branch: the input the common HF mods (and the RTL-SDR
            // Blog V3's built-in HF path) use.
            rtlsdr_direct_sampling: 2,
            rtlsdr_tuner_agc: false,
            mirisdr_wide: false,
            pluto_direct: false,
            ozy_clock_122_88: None,
            ozy_clock_10mhz: OZY_10MHZ_ATLAS,
            // See RadioSession::filter_board's doc comment -- ALEX is
            // the behavior-preserving default.
            filter_board: FILTER_BOARD_ALEX,
            charly25_preamp1: false,
            charly25_preamp2: false,
            // 75 ms for a radio with no saved value: a G2 tester's
            // request (2026-12), time for an amplifier's or external
            // relay's changeover before RX. Saved configs keep theirs.
            tx_tail_delay_ms: 75,
        }
    }
}

/// PureSignal feedback receiver-index table -- CONFIRMED against
/// piHPSDR (the only implementation with actual hardware behind it
/// checked so far): old_protocol.c's how_many_receivers/
/// rx_feedback_channel/tx_feedback_channel for P1's fixed, board-
/// dependent indices, and new_protocol.c's PS-specific branch
/// (`transmitter->puresignal && isTransmitting()`) for P2's DDC0/DDC1
/// reservation, which is NOT board-dependent the way P1 is.
///
/// Returns `(rx_feedback_idx, tx_feedback_idx, max_real_receivers)`,
/// all 0-based, or `None` if PureSignal isn't known to be supported on
/// this board/protocol combination. `max_real_receivers` differs in
/// meaning by protocol:
/// - P1: a hard, board-dependent CAP on real/user-visible receivers
///   while PS is active -- the total receiver count requested from the
///   radio is fixed per board (e.g. 5 for Angelia/Orion/Orion2, with
///   feedback occupying the last 2), so real RX is capped at
///   `total - 2`. On the smallest boards (Metis/HermesLite, total=2)
///   this is 0 -- no real RX at all while PS is active.
/// - P2: always `None` here -- DDC0/DDC1 are reserved for feedback and
///   real receivers are offset to start at DDC2, but unlike P1 the cap
///   isn't a fixed board constant (P2's DDC count varies by board), so
///   it can't be encoded in this table. BUG FIX: this used to be
///   (wrongly) documented as "bounded only by the board's own
///   supported_receivers maximum" -- it was NOT actually bounded at
///   all: `settings.receivers` (from the board's discovery reply) was
///   used unreduced for both `iq_buffers` sizing and the "Add
///   Receiver" UI cap, while p2_sender_loop separately ADDS 2 reserved
///   DDCs on top whenever PS is active. A user could "Add Receiver" up
///   to the board's full advertised DDC count and PS enabled would
///   then request `count + 2` DDCs -- a real over-request past what
///   the board actually has. Fixed at the call site instead
///   (start_protocol2 reduces `settings.receivers` by 2 up front when
///   PS is active, before it ever reaches `iq_buffers`/"Add Receiver"),
///   since the actual cap value needs the board's live discovered
///   receiver count, which this function doesn't have.
///
/// Both protocols agree on one more thing this function doesn't encode
/// (handled at the call site instead, since it needs the live TX
/// frequency, not just a static table lookup): the feedback DDCs are
/// always tuned to the TX frequency, never an independent RX
/// frequency -- confirmed via old_protocol.c's channel_freq ("all
/// other channels are used for PURESIGNAL and get the TX freq") and
/// new_protocol.c's high-priority packet builder ("Set DDC0 and DDC1
/// (synchronized) to the transmit frequency").
/// Whether this board/protocol can run PureSignal here at all.
/// `receivers` is how many the radio has (Device::supported_receivers).
pub fn puresignal_supported(protocol: u8, board: Boards, receivers: u8) -> bool {
    ps_feedback_config(protocol, board, receivers).is_some()
}

/// The most a Protocol 1 IQ stream may use of 100 Mbit Ethernet.
const P1_MAX_STREAM_BITS_PER_SEC: f64 = 95e6;

/// Whether `receivers` Protocol 1 receivers at `sample_rate` fit on
/// 100 Mbit Ethernet. P1 sends every receiver at the one sample rate in
/// the same stream. A 1032-byte packet carries two 512-byte frames of
/// (512 - 8) / (6 * receivers + 2) samples each; with the UDP, IP and
/// Ethernet overhead each packet is about 1098 bytes on the wire.
pub fn p1_stream_fits(receivers: u8, sample_rate: u32) -> bool {
    let n = receivers.max(1) as usize;
    let samples_per_frame = (USB_FRAME_SIZE - 8) / (6 * n + 2);
    let packets_per_sec = sample_rate as f64 / (2 * samples_per_frame) as f64;
    packets_per_sec * 1098.0 * 8.0 <= P1_MAX_STREAM_BITS_PER_SEC
}

/// Whether PureSignal's receivers can be reserved for a session at this
/// sample rate. On Protocol 1 the reservation makes the radio send every
/// reserved receiver all the time (5 on an Angelia/Orion), so it is
/// skipped when that won't fit. REAL REPORT (2026-12-03, ANAN-100D, P1,
/// firmware 6.0): 384K gave "frame sync lost" with the reservation on
/// (5 x 384K is ~112 Mbit/s) and was fine with it off. The sample rate
/// can't add receivers mid-session, so main.rs also refuses 384K while
/// a reservation that wouldn't fit there is in place.
pub fn puresignal_reservable(protocol: u8, board: Boards, receivers: u8, sample_rate: u32) -> bool {
    match ps_feedback_config(protocol, board, receivers) {
        Some((_, tx_idx, _)) if protocol == 1 => p1_stream_fits(tx_idx + 1, sample_rate),
        Some(_) => true,
        None => false,
    }
}

fn ps_feedback_config(protocol: u8, board: Boards, receivers: u8) -> Option<(u8, u8, Option<u8>)> {
    match protocol {
        1 => match board {
            // piHPSDR feeds PureSignal through RX1 on these 2-receiver
            // boards, but this project reserves feedback slots for the
            // whole session, which left them NO normal receiver: an
            // empty iq_buffers and a crash on connect (issue #12, Metis).
            // A Metis with Mercury/Penny has no feedback path anyway.
            Boards::Metis | Boards::HermesLite => None,
            // The feedback goes to receivers 3 and 4, so the radio has to
            // have them. An ANAN-10E/100B has 2 (see discovery.rs's
            // board_info_p1); piHPSDR/deskHPSDR feed its PureSignal through
            // receivers 1 and 2 like a Metis ("anan10E ? 0 : 2"), which the
            // whole-session reservation here can't do -- see Metis above.
            Boards::Hermes | Boards::Hermes2 | Boards::HermesLite2 if receivers >= 4 => Some((2, 3, Some(2))),
            Boards::Hermes | Boards::Hermes2 | Boards::HermesLite2 => None,
            Boards::Angelia | Boards::Orion | Boards::Orion2 => Some((3, 4, Some(3))),
            // Classic Ozy+Mercury+Penny hardware has no PureSignal
            // feedback ADC wiring in this project's scope (see
            // start_protocol1_ozy_usb's doc comment) -- no reservation.
            // RX-888: receive-only hardware, no TX/feedback path at all
            // (see start_rx888_usb's doc comment).
            Boards::Saturn
            | Boards::Ozy
            | Boards::Rx888
            | Boards::RtlSdr
            | Boards::MsiSdr
            | Boards::Pluto
            | Boards::Unknown => None,
        },
        // P2: DDC0/DDC1 are reserved, with receivers from DDC2, only on
        // the boards piHPSDR/deskHPSDR offset (new_protocol.c: "for
        // HERMES, receiver[i] is associated with DDC(i) but beyond (that
        // is, ANGELIA, ORION, ORION2) receiver[i] is associated with
        // DDC(i+2)"; deskHPSDR adds Saturn). This used to apply to every
        // P2 board. REAL REPORT (2026-11-01, Brick2: Hermes, 2 DDCs): its
        // one receiver went to DDC2, which it doesn't have, and no IQ came
        // back. On Hermes-class boards piHPSDR shares DDC0/DDC1 between
        // the receivers and PureSignal's feedback during TX, which this
        // project's whole-session reservation doesn't do -- so no
        // PureSignal there on P2 for now.
        2 => match board {
            Boards::Angelia | Boards::Orion | Boards::Orion2 | Boards::Saturn => Some((0, 1, None)),
            _ => None,
        },
        _ => None,
    }
}

/// Configuration for the radio's own built-in/internal CW keyer --
/// see RadioSession::cw_keyer's doc comment for the full picture
/// (Settings -> CW in main.rs). Bundled into one struct, rather than
/// following tx_power_watts's own "one loose Arc<AtomicU32> field"
/// pattern six separate times, purely to avoid adding six more
/// parameters to the P1/P2 packet-builder functions below, several of
/// which already have long signatures -- still atomic-based/lock-free
/// internally, same read/write characteristics as tx_power_watts,
/// just threaded as one Arc instead of six.
///
/// Values and defaults match piHPSDR's own CW menu (a known-working
/// reference for this exact radio family) rather than being invented,
/// except Sidetone level's range -- see CwKeyerValues::ptt_delay_byte's
/// doc comment for why deskHPSDR's own CW menu (0-127 on BOTH
/// protocols) is trusted over piHPSDR mainline's here (0-127 on
/// Protocol 1 / 0-255 on Protocol 2): Speed 1-60 WPM (default 16),
/// Weight 0-100 (default 50), Sidetone level 0-127 (default 50, still
/// clamped at the point each byte is actually built, not here),
/// Sidetone frequency 300-1200Hz (Thetis's range) (default 800), Hang time (labeled
/// "Break-in delay" in the UI -- matches piHPSDR's own CW menu wording
/// for this exact value) 0-1000ms (default 500).
pub struct CwKeyerAtomics {
    /// 0 = Straight, 1 = Iambic A, 2 = Iambic B -- see CwKeyerMode.
    pub mode: AtomicU32,
    pub speed_wpm: AtomicU32,
    pub weight: AtomicU32,
    pub sidetone_volume: AtomicU32,
    pub sidetone_freq_hz: AtomicU32,
    pub hang_time_ms: AtomicU32,
    /// Live keying from a remote client -- see CwLive.
    pub live: CwLive,
}

/// Live CW keying from a remote client's key or paddles: remote.rs's
/// client thread schedules key transitions on the transmitter's own CW
/// sample clock, and tx.rs's CwLiveGen plays them -- a shaped carrier, as
/// for CW text. Straight from the network thread to the transmitter, so
/// keying doesn't wait on the UI.
#[derive(Default)]
pub struct CwLive {
    /// Transitions to play, in order: (sample on `clock`, key down).
    pub events: Mutex<VecDeque<(u64, bool)>>,
    /// Samples the transmitter has generated on this clock so far. It
    /// only advances while keying, which is all the scheduling needs.
    pub clock: AtomicU64,
    /// The clock's rate (the DUC rate), set by the transmitter; 0 until
    /// it starts.
    pub rate: AtomicU32,
    /// A client is keying: the transmitter plays `events`.
    pub active: AtomicBool,
    /// A key at this station (a MIDI CW key) is down, as it arrives: the
    /// PC sidetone (audio.rs's CwSidetone) follows it. A remote client
    /// plays its own sidetone, so its keying doesn't set this.
    pub sidetone_key: AtomicBool,
}

/// 0 = Straight, 1 = Iambic A, 2 = Iambic B -- matches piHPSDR's
/// KEYER_STRAIGHT/KEYER_MODE_A/KEYER_MODE_B values exactly (radio.h),
/// which is also the numbering both protocols' own keyer-mode bits
/// are built from below (see p1_build_packet's command 5 and
/// p2_tx_specific_packet's byte 5).
pub const CW_KEYER_MODE_STRAIGHT: u32 = 0;
pub const CW_KEYER_MODE_IAMBIC_A: u32 = 1;
pub const CW_KEYER_MODE_IAMBIC_B: u32 = 2;

impl Default for CwKeyerAtomics {
    fn default() -> Self {
        Self {
            mode: AtomicU32::new(CW_KEYER_MODE_IAMBIC_A),
            speed_wpm: AtomicU32::new(16),
            weight: AtomicU32::new(50),
            sidetone_volume: AtomicU32::new(50),
            sidetone_freq_hz: AtomicU32::new(800),
            hang_time_ms: AtomicU32::new(500),
            live: CwLive::default(),
        }
    }
}

/// Plain snapshot of CwKeyerAtomics's values, taken once per packet
/// cycle by each sender loop -- same "load the atomics once, pass
/// plain values down into the packet builder" convention this file
/// already uses for tx_power_watts_val/pa_gain_db etc., just bundled
/// into one struct instead of six more scalar parameters.
#[derive(Clone, Copy)]
struct CwKeyerValues {
    mode: u32,
    speed_wpm: u32,
    weight: u32,
    sidetone_volume: u32,
    sidetone_freq_hz: u32,
    hang_time_ms: u32,
}

impl CwKeyerValues {
    fn load(atomics: &CwKeyerAtomics) -> Self {
        Self {
            mode: atomics.mode.load(Ordering::Relaxed),
            speed_wpm: atomics.speed_wpm.load(Ordering::Relaxed),
            weight: atomics.weight.load(Ordering::Relaxed),
            sidetone_volume: atomics.sidetone_volume.load(Ordering::Relaxed),
            sidetone_freq_hz: atomics.sidetone_freq_hz.load(Ordering::Relaxed),
            hang_time_ms: atomics.hang_time_ms.load(Ordering::Relaxed),
        }
    }

    /// P1 command 7's C3 / P2 tx_specific_packet's byte 13 -- the
    /// keyer's internal "RF delay"/PTT-lead byte. piHPSDR's own
    /// mainline reference hardcodes this to a fixed 20ms (P1) or
    /// leaves it at 0 entirely (P2, `transmit_specific_buffer[13]=0`)
    /// -- but deskHPSDR (a more actively hardware-tested fork, see
    /// reference_sources_local memory) sends this exact computed value
    /// on BOTH protocols with the comment "This is a quirk working
    /// around a bug in the FPGA iambic keyer", clamping the configured
    /// PTT delay to `900 / speed_wpm`. A real report matches this
    /// precisely: Iambic A/B produced no audible individual elements
    /// (radio's own local sidetone) at any speed down to 5 WPM, while
    /// straight key (which never engages the FPGA's iambic engine at
    /// all) worked correctly the whole time -- strong evidence this
    /// project was hitting exactly the bug deskHPSDR's workaround
    /// exists for, having previously left P2's byte 13 at 0 entirely
    /// and P1's C3 unclamped. Uses deskHPSDR's own 30ms default (its
    /// mainline piHPSDR counterpart, 20ms, predates this workaround and
    /// was never validated against the bug it's meant to avoid).
    fn ptt_delay_byte(&self) -> u8 {
        const CW_KEYER_PTT_DELAY_MS: u32 = 30;
        let rfmax = 900 / self.speed_wpm.max(1);
        CW_KEYER_PTT_DELAY_MS.min(rfmax).min(u8::MAX as u32) as u8
    }
}

/// Whether the radio's own CW keyer may key the transmitter now: CW mode,
/// transmit enabled and the TX frequency allowed, set by main.rs every
/// frame. Protocol 2 then sends the drive level while receiving too, so
/// the radio has it when a key or paddle on its own jack goes down,
/// before this app hears about it and raises MOX. Out of band it stays 0,
/// as deskHPSDR's new_protocol.c does. REAL REPORT (2026-12-10): with the
/// drive 0 until MOX, the first element of every over was clipped.
pub static KEYER_DRIVE_ALLOWED: AtomicBool = AtomicBool::new(false);

/// 20 dB boost on the radio's own mic input (Settings -> TX), as
/// piHPSDR's "Radio Mic Boost": off by default, set from the radio's saved
/// settings when it's started. P1: command 0x12's C2 bit 0x01, not sent to
/// a Hermes Lite, whose C2 bits mean other things. P2 (and the G2 over
/// XDMA, which decodes the same packet): TX-specific byte 50 bit 0x02.
pub static MIC_BOOST: AtomicBool = AtomicBool::new(false);

/// "HL2 ATU Tune support" (Settings -> TX, Hermes Lite 2 only): off by
/// default, set from the radio's saved settings when it's started. When
/// on, Tune sets command 0x12's C2 bit 0x10 (register 0x09 bit 20), which
/// starts the HL2 gateware's Icom AH-4 tuning sequence (exttuner.v): TX
/// inhibited for about 0.6 s, then up to 4.1 s of carrier waiting for the
/// ATU to say it has finished, then TX inhibited until Tune is released
/// if it never does. REAL REPORT (2026-12-18, HL2 with no AH-4): Tune gave
/// 5 W, then 0 W after about 5 seconds; MOX was fine. As deskHPSDR's
/// enable_hl2_atu_gateware (also off by default; piHPSDR always sets it).
pub static HL2_ATU_TUNE: AtomicBool = AtomicBool::new(false);

/// Frequency calibration, as Thetis's (Setup -> General -> Calibration,
/// NetworkIO.FreqCorrectionFactor): every frequency sent to the radio --
/// each receiver's and the transmitter's, P1 and P2 -- is multiplied by
/// this factor (as f64 bits), to make up for the radio's clock being off.
/// 1.0 is no correction. The frequencies shown, and reported over CAT and
/// TCI, aren't changed. REAL REQUEST (2026-12-20). Set from the radio's
/// saved settings when it's started; see freq_cal.rs for measuring it.
pub static FREQ_CORRECTION: AtomicU64 = AtomicU64::new(0x3FF0_0000_0000_0000); // 1.0

pub fn freq_correction() -> f64 {
    f64::from_bits(FREQ_CORRECTION.load(Ordering::Relaxed))
}

pub fn set_freq_correction(factor: f64) {
    FREQ_CORRECTION.store(factor.to_bits(), Ordering::Relaxed);
}

/// `hz` as it's sent to the radio, after FREQ_CORRECTION.
fn corrected_hz(hz: u32) -> u32 {
    let factor = freq_correction();
    if factor == 1.0 {
        hz
    } else {
        (hz as f64 * factor).round().clamp(0.0, u32::MAX as f64) as u32
    }
}

/// Whether frequency calibration (FREQ_CORRECTION) applies to `board`:
/// the openHPSDR radios, P1 and P2, not the USB dongles or the Pluto.
pub fn has_freq_correction(board: Boards) -> bool {
    !matches!(board, Boards::Rx888 | Boards::RtlSdr | Boards::MsiSdr | Boards::Pluto)
}

/// The G2's mic input (Settings -> TX): its front-panel XLR socket
/// instead of the 3.5 mm jack. Off (3.5 mm) by default, set from the
/// radio's saved settings when it's started. P2 TX-specific byte 50 bit
/// 0x20, as deskHPSDR's mic_input_xlr and Thetis's SetMicXlr (whose
/// network.h names the bit mic_xlr); both offer it for the G2 only.
pub static MIC_XLR: AtomicBool = AtomicBool::new(false);

/// Send RX audio to radio: right first, then left (Settings -> RX "Swap
/// left and right"; default_radio_audio_swap). REAL REPORTS: Audio Pan
/// came out reversed in an ANAN-8000DLE's headphones on P2 when sent left
/// first, as deskHPSDR and piHPSDR do, and correct on an ANAN-100D on P1.
pub static RADIO_AUDIO_SWAP: AtomicBool = AtomicBool::new(false);

/// RADIO_AUDIO_SWAP until the operator sets it, as Thetis: its audio
/// buffer reaches the network code right first, which it swaps for every
/// radio on P1 ("swap L & R audio; firmware bug fix", networkproto1.c)
/// and, on P2, only for the Hermes-class radios (clsHardwareSpecific.cs's
/// LRAudioSwap(1): Hermes, ANAN-10/10E/100/100B). So right goes first on
/// P2 for every other radio -- matching both reports.
pub fn default_radio_audio_swap(board: Boards, protocol: u8) -> bool {
    protocol == 2 && !matches!(board, Boards::Metis | Boards::Hermes | Boards::Hermes2 | Boards::HermesLite | Boards::HermesLite2)
}

#[cfg(test)]
mod radio_audio_swap_tests {
    use super::*;

    /// As Thetis, and the two real radios: the 8000DLE on P2 swapped, the
    /// 100D on P1 not.
    #[test]
    fn swap_defaults_follow_thetis() {
        assert!(default_radio_audio_swap(Boards::Orion2, 2), "8000DLE, P2");
        assert!(!default_radio_audio_swap(Boards::Angelia, 1), "100D, P1");
        assert!(default_radio_audio_swap(Boards::Angelia, 2));
        assert!(default_radio_audio_swap(Boards::Saturn, 2));
        assert!(!default_radio_audio_swap(Boards::Hermes, 2));
        assert!(!default_radio_audio_swap(Boards::Hermes2, 2));
        assert!(!default_radio_audio_swap(Boards::Orion2, 1));
        assert!(!default_radio_audio_swap(Boards::HermesLite2, 1));
    }
}

/// Whether MIC_XLR applies: the G2 (Saturn), the one board with an XLR
/// mic input.
pub fn has_mic_xlr(board: Boards) -> bool {
    board == Boards::Saturn
}

/// Whether MIC_BOOST does anything on this board: the same list as
/// piHPSDR's tx_menu.c, plus the G2. An Ozy's Penny sets its codec over
/// I2C instead (ozy.rs's init_penny_codec, always with the boost).
pub fn has_mic_boost(board: Boards) -> bool {
    matches!(
        board,
        Boards::Metis
            | Boards::Hermes
            | Boards::Hermes2
            | Boards::Angelia
            | Boards::Orion
            | Boards::Orion2
            | Boards::Saturn
    )
}

pub struct RadioSession {
    pub iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>>,
    pub frequency_hz: Arc<AtomicU32>,
    /// The frequency actually programmed into the radio's TX
    /// register/NCO -- separate from `frequency_hz` (the RX0/dial
    /// frequency the hardware LO stays parked at) specifically so CTUN
    /// can be honored for TX: while CTUN is on, this tracks
    /// ConnectedState::ctun_frequency_hz (the frequency you're actually
    /// listening to within the passband) rather than the parked dial
    /// frequency, so pressing PTT transmits where you're listening, not
    /// wherever the LO happens to be sitting. Kept in sync once per
    /// frame from main.rs's dial_freq_hz (see the CTUN block in ui())
    /// rather than at each individual call site that can change
    /// ctun_frequency_hz, so no call site can forget to update it.
    /// Equals `frequency_hz` whenever CTUN is off, preserving this
    /// project's existing simplex-only assumption (see p1_build_packet's
    /// TX-frequency command / p2_high_priority_packet's tx_freq_hz doc
    /// comments) for the common case -- EXCEPT in Cwl/Cwu, where main.rs
    /// also applies a +/- CW Pitch offset on top (see that same per-
    /// frame update site's own doc comment): this project's CW RX
    /// convention (spectrum::passband_for) tunes the filter, not the
    /// dial/LO, by that pitch, so a matching TX-side offset is needed
    /// for a zero-beat reply to actually land on the other station's
    /// frequency -- confirmed against piHPSDR's own old_protocol.c
    /// (get_tx_vfo's frequency resolution does exactly this).
    pub tx_frequency_hz: Arc<AtomicU32>,
    /// The frequency the user should currently perceive as "where I am"
    /// -- `ConnectedState::ctun_frequency_hz` while CTUN is on, otherwise
    /// equal to `frequency_hz`. Same "kept in sync once per frame from
    /// main.rs's dial_freq_hz" reasoning as `tx_frequency_hz` above, but
    /// for reporting purposes rather than driving TX: rigctl/CAT/TCI's
    /// "get frequency" queries read this instead of the raw `frequency_hz`
    /// so they report the CTUN'd listen frequency (what's actually being
    /// heard) rather than the parked hardware LO. See
    /// `requested_frequency_hz` below for the "set" side of this.
    pub rx_frequency_hz: Arc<AtomicU64>,
    /// The active transverter's RF offset (RF = IF + this; 0 without
    /// one), kept in sync every frame alongside rx_frequency_hz -- so
    /// TCI can report the hardware LO (`dds`) in the same RF space as
    /// the VFO.
    pub rx_rf_offset_hz: Arc<AtomicI64>,
    /// VFO B for TCI -- see VfoBShared.
    pub vfo_b: Arc<VfoBShared>,
    /// N2ADR HL2 IO board state -- see Hl2IoBoardShared. Only P1
    /// (HermesLite2) sessions ever probe for or write to one.
    pub hl2_io_board: Arc<Hl2IoBoardShared>,
    /// Where rigctl/CAT/TCI's "set frequency" commands write their
    /// request, instead of `frequency_hz` directly -- CTUN state
    /// (`ConnectedState::ctun`/`ctun_frequency_hz`) lives in the UI layer,
    /// not here, so a server thread can't apply CTUN-aware clamping
    /// itself. main.rs's per-frame update loop watches this for changes
    /// (comparing against `ConnectedState::last_requested_frequency_hz`)
    /// and reconciles them the same way any other UI-driven frequency
    /// change is handled -- via `resolve_tune`, moving the CTUN target
    /// (clamped to the current passband) if CTUN is on, or retuning the
    /// real hardware directly if not. ROOT CAUSE FIX for a real report:
    /// network clients setting frequency while CTUN was on used to
    /// retune the real LO out from under CTUN, corrupting its offset
    /// tracking (the RXA shift is computed from `ctun_frequency_hz -
    /// frequency_hz`, so moving `frequency_hz` alone desyncs it) as well
    /// as ignoring the user's CTUN intent entirely.
    pub requested_frequency_hz: Arc<AtomicU64>,
    pub sample_rate: Arc<AtomicU32>,
    /// Which ADC (0-indexed) the primary receiver's DDC pulls from.
    pub adc: Arc<AtomicU32>,
    /// Antenna port selection while receiving (0=ANT1, 1=ANT2, 2=ANT3).
    /// This is a single shared value, not per-receiver -- Alex's antenna
    /// relays are one physical shared resource, only meaningful when ADC0
    /// is in use (only ADC0's signal path runs through the Alex relay
    /// bank on this board family). Whichever receiver last changes it
    /// affects every receiver sharing ADC0. Independently selectable from
    /// `tx_antenna` (see that field's doc comment) -- both resolve onto
    /// the identical wire bits based on mox state at packet-build time
    /// (P1's sender_loop/ozy_sender_loop, P2's p2_sender_loop), matching
    /// piHPSDR's own alexRxAntenna/alexTxAntenna split.
    pub rx_antenna: Arc<AtomicU32>,
    /// Antenna port selection while transmitting -- same encoding/scope
    /// as `rx_antenna` above, but only takes effect while keyed. Lets an
    /// operator receive on one antenna (e.g. a receive-only loop) and
    /// transmit on another without manually switching between them.
    pub tx_antenna: Arc<AtomicU32>,
    /// Set by main.rs, once per frame, from whether the currently active
    /// transverter (if any -- see main.rs's Xvtr::disable_pa doc comment)
    /// wants the internal PA/antenna-relay left alone while transmitting,
    /// so a transverter's low-level IF input never sees full PA drive or
    /// gets routed through the internal PA's TX relay path. Read by both
    /// protocol sender loops -- see p2_general_packet's `disable_pa` param
    /// and alex0_word's, and p1_build_packet's HermesLite PA-enable
    /// branch.
    pub disable_pa: Arc<std::sync::atomic::AtomicBool>,
    /// Set by main.rs, once per frame, from `ConnectedState::tune_active`
    /// (the Tune button, NOT two-tone -- see p1_build_packet's HermesLite2
    /// branch doc comment for why the two are kept separate, matching
    /// piHPSDR exactly). P1/HermesLite2 only for now -- standard boards'
    /// PA doesn't need a separate "tune mode" signal, and HermesLite2 is
    /// P1-only hardware (P2 sender loop never reads this).
    pub tune_active: Arc<std::sync::atomic::AtomicBool>,
    /// Live CW keyer settings (Speed/Mode/Weight/Sidetone/Break-in
    /// delay) -- see CwKeyerAtomics's own doc comment. Read by both
    /// protocol sender loops and sent to the radio on every packet
    /// cycle regardless of mode (same "always sent, only meaningful
    /// while active" convention as tx_power_watts) -- see
    /// cw_mode_active below for the actual CW-enable gating.
    pub cw_keyer: Arc<CwKeyerAtomics>,
    /// Set by main.rs, once per frame, from whether the receiver's
    /// current mode is Cwl/Cwu (spectrum::Mode) -- radio.rs has no
    /// concept of demod modes itself (that's SpectrumHandle's), same
    /// "main.rs pushes down whatever it already knows" reasoning as
    /// tune_active above. Gates the CW-enable bit in both protocols'
    /// packet builders (P1 command 7 C1 bit0, P2 tx_specific byte 5
    /// bit 0x02) -- true only actually keys anything once the radio's
    /// OWN paddle contacts close, this alone just arms the radio's
    /// internal keyer to respond if they do.
    pub cw_mode_active: Arc<std::sync::atomic::AtomicBool>,
    /// Set by main.rs, once per frame, from the currently active band's
    /// (or XVTR's) configured Open Collector Rx mask -- see main.rs's
    /// OcMask struct and its per-frame OC resolution block. Bits 0-6 =
    /// OC1-OC7 (matches piHPSDR's oc_menu.c encoding). Read by both
    /// protocol sender loops while not transmitting.
    pub oc_rx: Arc<AtomicU8>,
    /// Same as oc_rx, but the Tx mask -- already has the global Tune
    /// mask ORed in while TUNE is active (see main.rs's resolution
    /// block), so the sender loops use this value directly while keyed,
    /// with no separate Tune handling needed at the protocol layer.
    pub oc_tx: Arc<AtomicU8>,
    /// One field, reused across both protocols and two genuinely
    /// different board-specific controls:
    ///
    /// - P1: command 4's C4 byte (see p1_build_packet's own command-4
    ///   match arm). This project has no separate TX-time value for
    ///   either case there, so the same live setting applies whether
    ///   receiving or transmitting.
    /// - P2: the High Priority packet's byte 1443 (ADC0) and 1442
    ///   (ADC1), see p2_high_priority_packet -- ALWAYS the plain 0-31 dB
    ///   meaning there, even on a HermesLite2, since P2's packet layout
    ///   has no equivalent of P1's bit-6 "this is a HermesLite gain
    ///   value" wire-sharing quirk (confirmed against piHPSDR's
    ///   new_protocol.c, which has no have_rx_gain-style special case
    ///   for this byte at all). Masked to 5 bits at the point of use as
    ///   a defensive guard against a stray >31 value left over from a
    ///   prior P1-HermesLite session on the same radio (config is
    ///   per-MAC, and this field's OTHER valid range there is 0-60).
    ///
    /// Standard (non-HermesLite) boards: RX step attenuator, 0-31 dB,
    /// stored and displayed directly, encoded as `0x20 | attenuation`
    /// (bit 5 = attenuator-enable, confirmed against piHPSDR's
    /// old_protocol.c: `output_buffer[C4] = 0x20 | ((int)adc[0].gain &
    /// 0x1F)` while receiving). ROOT CAUSE FIX: this was previously
    /// hardcoded to a fixed 0x20 (0dB, no attenuation at all) --
    /// confirmed via real hardware testing (ANAN-100D/Angelia on a real
    /// HF antenna) that this causes genuine front-end overload from
    /// ordinary band signals.
    ///
    /// HermesLite/HermesLite2: a different control entirely, "RX Gain"
    /// -- confirmed against piHPSDR's old_protocol.c/sliders.c: that
    /// board has no step attenuator at all, instead a -12..+48 dB front-
    /// end gain value (negative = attenuation, positive = extra gain),
    /// encoded as `0x40 | (gain_db + 12)` (bit 6 = "this is a HermesLite
    /// gain value, not a standard attenuator" flag the firmware itself
    /// checks, 6 value bits spanning the offset 0-60 range). Stored here
    /// as that same 0-60 WIRE value (not the signed dB value main.rs's
    /// UI displays) purely because this field is `u32` -- main.rs's "RX
    /// Gain" slider does the +/-12 conversion at the UI boundary. ROOT
    /// CAUSE FIX: this was previously hardcoded to a fixed 0x40 (wire
    /// value 0, i.e. -12dB, maximum attenuation) with no UI at all, on
    /// the mistaken assumption that piHPSDR always sends 0 there -- a
    /// real report (RX Gain control expected, same as other HPSDR
    /// radios' RX Attenuation) plus direct source inspection showed
    /// piHPSDR exposes a live, user-adjustable slider for this exact
    /// value (`sliders.c`'s "RX GAIN - ADC-%d (dB)" dialog).
    pub rx_attenuation: Arc<AtomicU32>,
    /// TX-time step attenuator (0-31 dB) applied to ADC0's input while
    /// transmitting, on both protocols. Standard (non-HermesLite) boards
    /// only. Despite the name (kept for now to avoid a config-schema
    /// rename -- see RadioSettings::ps_tx_attenuation), this protects
    /// ADC0's front end from the radio's OWN TX leakage generally, not
    /// just during PureSignal calibration -- ADC0 is always the main
    /// receiver's ADC (PureSignal's feedback just happens to share it
    /// during TX on this board family), so it needs protecting from TX
    /// leakage whether or not PureSignal is in use. Exposed in the UI
    /// both under Settings -> TX ("TX ADC0 Attenuation", the general
    /// framing) and Settings -> PureSignal ("Feedback Attenuation", the
    /// calibration framing) -- same underlying value either way.
    /// Defaults to 20dB (RadioSettings::default), not 0dB -- confirmed by
    /// a real "ADC0 Overload while transmitting" report with PureSignal
    /// off, where this had never been touched (only reachable from
    /// PureSignal's own tab at the time) and so stayed at 0dB, i.e. no
    /// protection at all.
    ///
    /// P1: encoded into command 6 (0x1C)'s C3 byte -- confirmed against
    /// piHPSDR's old_protocol.c: `output_buffer[C3] |=
    /// transmitter->attenuation; // Step attenuator of first ADC, value
    /// used when TXing`.
    /// P2: encoded into the High Priority packet's byte 1443 -- confirmed
    /// against piHPSDR's new_protocol.c: `high_priority_buffer_to_radio[1443]
    /// = transmitter->attenuation;` while transmitting (byte 1442, ADC1's
    /// attenuator, is separately forced to 31/max while transmitting "to
    /// protect RX2 in DIVERSITY setups").
    ///
    /// hpsdr-rs previously never implemented either byte at all
    /// (hardcoded 0x00/unwritten) -- a real, confirmed gap on BOTH
    /// protocols: with no attenuation control on the feedback path at
    /// all, the feedback signal is far stronger than WDSP's PS engine
    /// expects (confirmed via real hardware testing on both P1/Angelia
    /// and P2/Orion2: raw feedback amplitude 40-50% of full ADC scale,
    /// pinning GetPSInfo's reported feedback level at its maximum
    /// regardless of drive level or the HW Peak calibration constant).
    /// piHPSDR's own "Auto Attenuate" logic targets a feedback level
    /// near 152 (its comment: "175 means 1.2dB too strong, 132 means
    /// 1.2dB too weak") by adjusting exactly this value -- not by
    /// touching HW Peak, which is a fixed per-hardware-model reference
    /// constant, not a per-session tuning knob.
    pub ps_tx_attenuation: Arc<AtomicU32>,
    /// Additional receivers beyond the first -- works on both protocols
    /// (P1's classic Metis/Ozy DDC round-robin genuinely supports
    /// independent per-receiver tuning too, see p1_build_packet's
    /// ozy_command==2 branch; this doc comment previously said P1 had no
    /// confirmed way to do this, which was stale even before this file's
    /// own "Add Receiver" UI gating was corrected -- see main.rs).
    /// Index 0 here corresponds to receiver index 1 overall (receiver
    /// 0 is frequency_hz/sample_rate/adc above). Pre-sized up to
    /// whatever the board reported supporting; active_receiver_count
    /// tracks how many of these are actually turned on right now.
    pub extra_frequencies_hz: Vec<Arc<AtomicU32>>,
    pub extra_sample_rates_hz: Vec<Arc<AtomicU32>>,
    pub extra_adcs: Vec<Arc<AtomicU32>>,
    pub active_receiver_count: Arc<AtomicU32>,
    /// Diversity reception (2-ADC boards only) -- combines ADC1's IQ into
    /// ADC0's before demodulation to help null multipath fades/local
    /// noise that hit each antenna differently. Ported from piHPSDR's own
    /// diversity feature (`~/github/pihpsdr/diversity_menu.c`,
    /// `receiver.c: add_div_iq_samples`), which the user originally wrote.
    ///
    /// Live on BOTH protocols -- see `RadioSession::set_diversity_enabled`.
    /// Enabling reserves wire index 1 as a hidden ADC1-only feed (forced
    /// ADC via p1_build_packet's command 6/extra_adcs override, or P2's
    /// equivalent; its frequency/rate track `frequency_hz`/`sample_rate`
    /// directly, never independently tunable). `active_receiver_count`
    /// gets bumped to at least 2 when this turns on, keeping "Add
    /// Receiver" from handing wire 1 out to the user.
    ///
    /// P1: `sender_loop` watches this itself (comparing against the value
    /// it last saw) and, on a change, replays the whole preconfig-
    /// rotations+250ms+Start burst on its OWN existing socket, exactly
    /// mirroring piHPSDR's own `diversity_cb` (`old_protocol_stop()` +
    /// flip + `old_protocol_run()` -> `metis_restart()`, all on the one
    /// socket/thread the app has had since startup, never recreated).
    /// Confirmed via extensive real-hardware testing that the OLD
    /// approach here -- a full session teardown+rebuild through
    /// `connect_to_device()`, mirroring PureSignal's own "Enable"
    /// checkbox (see commit 7853f60) -- reliably hung this board's P1/
    /// Metis firmware within about a second, every time, regardless of
    /// direction (enabling OR disabling), while a fresh connect to
    /// either state ran indefinitely; four separate wire-level fixes
    /// (the sync bit itself, ADC1 forcing, preconfig/ongoing receiver-
    /// count mismatch, the pre-Start settle delay) and a same-port Stop
    /// packet made no difference, isolating the actual cause to the full
    /// reconnect's new socket (new ephemeral port) and full subsystem
    /// teardown (mic/audio/rigctl/TCI/spectrum) -- neither of which
    /// piHPSDR's own diversity toggle ever does.
    ///
    /// P2: `p2_sender_loop`/`p2_receiver_loop` just read this fresh every
    /// cycle -- P2 has no discrete preconfig/Start handshake to replay
    /// at all (it continuously sends updated General/DDC-specific/High-
    /// Priority packets on a timer regardless), so nothing beyond a
    /// live read was ever needed here.
    pub diversity_enabled: Arc<AtomicBool>,
    /// PureSignal on/off -- live on BOTH protocols, following exactly the
    /// same precedent as `diversity_enabled` just above (same real bug:
    /// the old "Enable PureSignal" checkbox did a full session teardown+
    /// rebuild through `connect_to_device()`, referenced in
    /// `diversity_enabled`'s own doc comment as the approach diversity
    /// moved away from -- it drops rigctl/TCI client connections on every
    /// toggle, and shares the same P1/Metis firmware-hang risk class).
    ///
    /// Unlike diversity, PureSignal's 2 feedback-receiver wire slots
    /// (`ps_feedback_config`) are now reserved UNCONDITIONALLY at connect
    /// time on any board that supports it, regardless of this flag's
    /// initial value -- turning PS off live doesn't free that wire
    /// capacity back up (see `ps_feedback_config`'s doc comment for the
    /// "Add Receiver" capacity cost this trades for a true live toggle in
    /// both directions). So unlike `set_diversity_enabled`, flipping this
    /// never needs to touch `active_receiver_count` -- it's a pure flag
    /// flip against wire capacity that's already there.
    ///
    /// P1: `sender_loop` watches this the same way it watches
    /// `diversity_enabled` -- comparing against the last-seen value and,
    /// on a change, replaying the Stop+preconfig-rotations+250ms+Start
    /// burst on the existing socket (a separate, independent check from
    /// diversity's own -- if both change in the same tick, two back-to-
    /// back replay bursts are harmless).
    ///
    /// P2: `p2_sender_loop`/`p2_receiver_loop` read this fresh every
    /// cycle, exactly like `diversity_enabled` -- no replay needed, DDC0/
    /// DDC1's config-table entries are already sent unconditionally
    /// (wire capacity is always reserved now), only their enable bits
    /// depend on this flag's live value.
    pub puresignal_enabled: Arc<AtomicBool>,
    /// Gain (dB) and phase (degrees) of the ADC1-aux rotate-and-add --
    /// see the combiner thread (spawned in `RadioSession::start`) for the
    /// exact formula, identical to piHPSDR's `set_gain_phase()`/
    /// `add_div_iq_samples`. Bit-cast f32 in an AtomicU32, same pattern
    /// as `pa_gain_db` -- these ARE truly live, no reconnect needed to
    /// retune them (the combiner reads them fresh every pass). Range
    /// -27.0..27.0 dB / -180.0..180.0 degrees, matching piHPSDR's own
    /// slider ranges. Meaningless (not read) while diversity_enabled is
    /// false.
    pub diversity_gain_db: Arc<AtomicU32>,
    pub diversity_phase_deg: Arc<AtomicU32>,
    /// Wire 0's (ADC0/main) raw IQ, redirected here instead of
    /// `iq_buffers[0]` by the demux while diversity is enabled -- the
    /// combiner thread is the ONLY consumer (mirrors
    /// `ps_rx_feedback_iq`'s "own dedicated queue, not a second reader"
    /// shape). The combiner pairs this with `iq_buffers[1]` (wire 1's raw
    /// ADC1 feed, otherwise unused while reserved) and pushes the
    /// combined result into `iq_buffers[0]` -- so `SpectrumHandle` for
    /// receiver 0 needs no changes at all, it just finds the combined
    /// signal where ADC0's raw signal would normally be. Unused (never
    /// written to) while diversity_enabled is false.
    pub diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    /// PureSignal feedback IQ -- see ps_feedback_config's doc comment
    /// for which receiver/DDC index these actually come from per
    /// protocol/board. Raw ADC-scale IqSample, same as every other
    /// receiver's buffer above (not yet normalized to float) --
    /// intentionally NOT part of `iq_buffers`, which is sized to
    /// user-visible receivers only and drives the Add Receiver UI;
    /// these are a separate, always-present pair of dedicated queues
    /// (matching the tx_iq/tci_tx_audio convention: never share a
    /// queue between two independent consumers). The wire-level
    /// plumbing that feeds these is now reserved for the whole session
    /// on any board that supports PS, regardless of `puresignal_enabled`'s
    /// live value (see that field's doc comment) -- so these queues
    /// keep filling even while PS is live-toggled off; simply empty/
    /// harmless if nothing (tx.rs, when its own live flag is off) is
    /// draining them.
    ///
    /// On Protocol 2, both this and `ps_tx_feedback_iq` are populated
    /// TOGETHER from the same single DDC0 packet stream (see
    /// p2_parse_ps_feedback_packet's doc comment) -- DDC1 is never
    /// independently enabled, its samples arrive interleaved within
    /// DDC0's own packets instead, hardware-synchronized. This is what
    /// makes tx.rs's drain_ps_feedback's simple positional 1:1 pairing
    /// correct: both queues fill in lockstep from one source, not from
    /// two independently-timed streams.
    pub ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    pub ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    /// PTT/MOX state. Read by both protocols' sender loops (to decide
    /// whether to key the radio and stream TX audio/IQ instead of
    /// silence), and by tx.rs's TXA thread (to decide whether to
    /// actually run mic audio through TXA or idle). Written from the
    /// UI's PTT control and from rigctl/TCI's set_ptt/trx commands.
    pub mox: Arc<AtomicBool>,
    /// The end of an over, after MOX drops -- see TxEnd.
    pub tx_end: TxEnd,
    /// Real request (issue #6): "a TX tail delay is needed... to keep
    /// the TX closed until the signal finishes the transmit" -- a
    /// residual beep from Tune's own tone was audible in RX audio right
    /// after releasing it, because `mox` (and therefore RX audio
    /// muting -- see spectrum.rs's own mox-gating) dropped the instant
    /// the button was released, before whatever was still in flight
    /// through WDSP's own TX processing latency (e.g. the TX bandpass
    /// filter's own group delay) and the actual over-the-wire/RF
    /// transmission had genuinely finished.
    ///
    /// In milliseconds, 0 = off (no behavior change, matches every
    /// existing config). Applied inside `set_mox` itself -- see that
    /// method's own doc comment for the actual delay mechanism -- so
    /// every one of its many callers (UI PTT, Tune/Two-Tone, CW keyer,
    /// CAT/rigctl/TCI PTT, the out-of-band safety interlock) gets this
    /// for free with no change needed at any call site. Applies ONLY
    /// to the true->false (key-up) transition; key-down is always
    /// immediate.
    pub tx_tail_delay_ms: Arc<AtomicU32>,
    /// See `set_mox`'s own doc comment -- bumped on every call
    /// (key-down AND key-up) so a delayed key-up's background timer
    /// can tell, when it eventually fires, whether anything newer
    /// (a re-key, or another release) has superseded it in the
    /// meantime, and skip clobbering `mox` if so.
    mox_tail_generation: Arc<AtomicU32>,
    /// Mutes the MAIN receiver's local audio_out tap (spectrum.rs's
    /// SpectrumHandle::run, same mechanism as its own `mox`-gating
    /// param) while true. Computed fresh each UI frame from
    /// `Settings::mute_local_audio_during_tci` (the user's own toggle)
    /// AND whether a TCI client is actually connected -- see main.rs's
    /// update loop. Added after a real report: with a local audio
    /// output device also routed into WSJT-X (e.g. a virtual audio
    /// cable, from before TCI was in use, or for local monitoring),
    /// WSJT-X received the SAME receive audio twice -- once via TCI,
    /// once via that device -- producing a doubled/offset waterfall
    /// segment and fuzzy-sounding decodes. TCI's OWN audio tap
    /// (tci_audio_out) is deliberately NOT gated by this -- only the
    /// local speaker path is muted, TCI clients keep receiving audio
    /// normally. Threaded to every SpectrumHandle::start call (main
    /// receiver, extra receivers, TX spectrum tap) the same way `mox`
    /// itself is -- harmless where a receiver's own audio_out isn't
    /// wired to real playback anyway.
    pub mute_local_audio_for_tci: Arc<AtomicBool>,
    /// RIT ("Receiver Incremental Tuning") on/off and its offset (Hz,
    /// clamped to +-9999 -- matching main.rs's own UI clamp). Same
    /// direct-write pattern as `mox` above: written straight from
    /// wherever changes it (the main window's RIT button/scroll/Clear,
    /// or rigctl's j/J/u RIT/U RIT, CAT's RT/RC/RD/RU, or TCI's
    /// rit_offset/rit_enable commands), with no separate "requested"
    /// staging Arc -- unlike frequency, RIT/XIT have no CTUN-style
    /// clamping complexity that would need main.rs's per-frame loop to
    /// reconcile a write against. main.rs's own per-frame block still
    /// polls these once, comparing against its last-seen local copy, so
    /// an externally (network-)driven change gets reflected in the UI
    /// and persisted to Config -- see that block's own doc comment.
    pub rit_enabled: Arc<AtomicBool>,
    pub rit_offset_hz: Arc<AtomicI32>,
    /// XIT ("Transmitter Incremental Tuning") -- same pattern as
    /// rit_enabled/rit_offset_hz just above, but nudges the real TX
    /// frequency instead of a WDSP RX shift (see main.rs's
    /// ConnectedState::xit_enabled doc comment for why). CAT's Kenwood
    /// emulation only exposes XIT's on/off state (XT), matching real
    /// Kenwood TS-2000 behavior -- there's no Kenwood command to set an
    /// absolute XIT value, only RIT's RC/RD/RU -- so xit_offset_hz is
    /// only reachable via rigctl (z/Z) and TCI (xit_offset), not CAT.
    pub xit_enabled: Arc<AtomicBool>,
    pub xit_offset_hz: Arc<AtomicI32>,
    /// TX audio/IQ produced by tx.rs, consumed by whichever sender
    /// loop(s) below are currently keyed. See tx.rs and
    /// fill_tx_payload's module notes for the confidence caveats on
    /// what format this actually needs to be in per protocol.
    pub tx_iq: Arc<Mutex<VecDeque<f32>>>,
    /// TX audio *received from a TCI client* (mono, downmixed from the
    /// stereo wire format) -- see tx.rs's run() for how this takes
    /// priority over the local mic_buffer on any chunk where it has
    /// data, and tci.rs's TX_AUDIO_STREAM handling for how it gets
    /// filled. Long-lived here (like mox/tx_iq above) so it stays
    /// stable across TX arm/disarm cycles and TCI server restarts,
    /// rather than being recreated each time either does.
    pub tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    /// Gain applied to tci_tx_audio content in tci.rs, before it's
    /// pushed into the queue above -- separate from tx.rs's mic_gain
    /// (WDSP's TXAPanelGain1, applied uniformly to whichever source
    /// fed `chunk` that cycle) because a real test against WSJT-X
    /// showed its TCI TX audio arriving at roughly 1/700th the
    /// amplitude mic_gain's existing 0.0..=2.0 range is calibrated
    /// for (WSJT-X's own TCITransceiver.cpp confirmed this isn't an
    /// hpsdr-rs decode bug -- its Pwr slider was already at 0dB/max in
    /// the test that found this). Defaults to 1.0 (no change from
    /// prior behavior) rather than a guessed large value, matching
    /// Audio Gain's precedent of needing real-hardware dialing-in
    /// rather than a hardcoded constant.
    pub tci_tx_gain: Arc<Mutex<f32>>,
    /// Mic audio digitized by the RADIO'S OWN mic input (as opposed to
    /// this PC's local mic/sound card) and sent to the host as part of
    /// the normal incoming stream -- confirmed against piHPSDR's
    /// old_protocol.c/new_protocol.c (`local_microphone` flag: false =
    /// use this radio-sourced sample instead of the local one). P1:
    /// interleaved into the SAME per-sample-group 2-byte slot as every
    /// other RX IQ sample (parse_iq_stream already skipped past this
    /// slot before this feature existed -- see its own doc comment).
    /// P2: a dedicated incoming UDP stream on P2_TX_SPECIFIC_PORT
    /// (source port, distinct from that same port's OUTGOING use for
    /// TX-specific config -- see p2_receiver_loop). Always filled
    /// regardless of `tx_audio_source` below, same "cheap to fill, gate
    /// consumption instead" convention as rx_audio_to_radio.
    pub radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    /// Live TX audio source selector (Settings -> TX) -- one of
    /// TX_AUDIO_SOURCE_AUTO/RADIO_MIC/LOCAL_MIC (see those constants'
    /// doc comment for what each one means and why LOCAL_MIC exists).
    /// Defaults to Auto, matching every other opt-in feature added so
    /// far. Previously a plain bool named `use_radio_mic` before a
    /// third value was added -- see git history if that name shows up
    /// in an old comment/commit.
    pub tx_audio_source: Arc<AtomicU8>,
    /// Set (and cleared) by tci.rs's `trx` command handler from that
    /// command's optional 3rd argument, per the official TCI Protocol
    /// spec (v2.0, section 4.2, TRX command): "arg3 - signal source
    /// (optional): tci - take signal from TCI audio stream; mic1/mic2/
    /// micPC/ecoder2 - take signal from that input... If an argument is
    /// absent, the signal is taken from the microphone." True only when
    /// a client explicitly names a non-TCI source (mic1/mic2/micPC/
    /// ecoder2); false when it says `tci`, or omits arg3 entirely.
    /// Consulted only by tx.rs's Auto branch (TX_AUDIO_SOURCE_AUTO) to
    /// skip tci_tx_audio even if it currently has content -- explicit
    /// user selections in Settings -> TX (RADIO_MIC/LOCAL_MIC above)
    /// already bypass tci_tx_audio unconditionally and don't consult
    /// this. Deliberately does NOT flip Auto's default the other way
    /// (i.e. arg3 absent does not disable tci_tx_audio) -- TCI Remote,
    /// this project's one confirmed-working TCI TX-audio client, never
    /// sends arg3 at all, so defaulting to "spec-literal: no arg3 means
    /// don't use TCI audio" would silently break that already-working
    /// path for the sake of a stricter reading with no reference client
    /// known to need it.
    pub tci_wants_mic: Arc<AtomicBool>,
    /// Radio's mic-jack PTT input enabled/disabled -- confirmed against
    /// piHPSDR (`mic_ptt_enabled`, its own default off). Standard
    /// (Angelia/Orion/Orion2) boards only. P1: command 4 (0x14)'s C1
    /// bit 0x40 -- inverted logic, set means DISABLED (this project
    /// previously hardcoded that bit permanently set, i.e. permanently
    /// disabled, before this control existed -- see p1_build_packet's
    /// command-4 doc comment). P2: TX-specific packet byte 50 bit 0x04,
    /// same inverted logic, confirmed against new_protocol.c.
    pub mic_ptt_enabled: Arc<AtomicBool>,
    /// Radio's mic-jack bias voltage (for electret mic elements)
    /// enabled/disabled -- confirmed against piHPSDR (`mic_bias_enabled`,
    /// its own default off). Standard boards only. P1: command 4's C1
    /// bit 0x20. P2: TX-specific packet byte 50 bit 0x10.
    pub mic_bias_enabled: Arc<AtomicBool>,
    /// Mic connector wiring: false (default, matches piHPSDR's own
    /// default) = "PTT on Ring, Mic and Bias on Tip"; true = "PTT on
    /// Tip, Mic and Bias on Ring" -- confirmed against piHPSDR
    /// (`mic_ptt_tip_bias_ring`, radio_menu.c's own exact button
    /// labels). Standard boards only. P1: command 4's C1 bit 0x10. P2:
    /// TX-specific packet byte 50 bit 0x08.
    pub mic_ptt_on_tip: Arc<AtomicBool>,
    /// Locally-demodulated audio for the radio's own audio output: the
    /// main receiver's, with any extra receivers sent to the radio mixed
    /// in (radio_audio_mix -- the radio has one audio output), fed directly by
    /// spectrum.rs's analyzer thread (see SpectrumHandle::start's
    /// `rx_audio_to_radio` parameter) whenever this session's main
    /// SpectrumHandle was built with it wired up. Consumed by P1's
    /// sender_loop (interleaved into the same per-sample slot
    /// fill_tx_payload uses while transmitting -- see
    /// fill_rx_audio_payload) and P2's p2_rx_audio_loop (a dedicated
    /// UDP stream to P2_AUDIO_PORT, confirmed against piHPSDR's
    /// new_protocol.c). Always filled regardless of
    /// `send_rx_audio_to_radio` below (the queue is capacity-bounded,
    /// drop-oldest, so leaving it unread when the feature is off just
    /// means it sits idle) -- only whether it's actually SENT is gated.
    pub rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    /// Live toggle for streaming rx_audio_to_radio back to the radio's
    /// own local audio output (Settings -> RX -- "Send RX audio to
    /// radio"). Default off: most setups have no use for a radio-side
    /// headphone/speaker jack and this adds continuous extra traffic.
    ///
    /// P1's sender_loop ALSO requires `hl2_ak4951_codec` (below) to be
    /// set before actually sending real audio to a HermesLite/
    /// HermesLite2 -- see that field's own doc comment for why. P2 has
    /// no such restriction at all (separate UDP stream, doesn't share
    /// bytes with anything else).
    pub send_rx_audio_to_radio: Arc<AtomicBool>,
    /// Extra receivers' audio mixed into rx_audio_to_radio by the main
    /// receiver -- see spectrum::RadioAudioMix.
    pub radio_audio_mix: Arc<crate::spectrum::RadioAudioMix>,
    /// Live toggle (Settings -> RX, HermesLite2 + Protocol 1 only --
    /// "HL2+ Audio Codec (AK4951)") declaring that a real add-on board
    /// (an AK4951 codec providing PHONES/MIC/KEY jacks, emulating a
    /// standard HPSDR radio's local audio I/O, running its own dedicated
    /// firmware build) is physically present. There is no way to detect
    /// this from discovery -- same board/discovery response either way
    /// -- so, matching deskhpsdr's own `hl2_audio_codec` RADIO-menu
    /// setting (`old_protocol.c`), this has to be an explicit opt-in the
    /// user sets, not an assumption.
    ///
    /// Two effects while this is on, both P1/command-4 only, ported
    /// directly from deskhpsdr: (1) `send_rx_audio_to_radio` above is
    /// actually allowed to send real samples to a HermesLite/
    /// HermesLite2 (see sender_loop's own send_rx_audio computation) --
    /// while OFF, those bytes are always sent as zero instead, matching
    /// deskhpsdr's own precaution ("The HL2 makes no use of audio
    /// samples, but instead uses them to write to extended addrs which
    /// we do not want to do un-intentionally... special variants of the
    /// HL2 *do* have an audio codec"); (2) command 4's C3 byte gets
    /// `LT2208_DITHER_ON` (0x08) forced on permanently, in
    /// p1_build_packet -- the addon's gateware apparently uses that bit
    /// as its own "codec present" flag, unrelated to any actual dither/
    /// random-generator setting (this project doesn't implement real
    /// ADC dither/random bits at all yet). Deliberately does NOT cover
    /// deskhpsdr's third option, "SQUARE SDR 2" (a different addon that
    /// repurposes the very same bit to switch an internal loudspeaker
    /// instead) -- out of scope until this project has real per-ADC
    /// dither/random UI to hang that on.
    pub hl2_ak4951_codec: Arc<AtomicBool>,
    /// Live toggle (Settings -> Antenna, Hermes/Angelia/Orion boards
    /// only -- "ANAN 100/200 new PA board") declaring which of two
    /// incompatible PA board revisions the ANAN-10/100/200 family
    /// shipped with is physically installed. There is no way to detect
    /// this from discovery, matching piHPSDR's own `new_pa_board`
    /// setting (ant_menu.c) -- it changes which relay bits actually
    /// route the EXT1/EXT2/XVTR-in jacks to RX (see p1_build_packet's
    /// and alex0_word's antenna sections for the exact bit differences).
    /// Meaningless (ignored) on Orion2-family boards, which use a
    /// different, unambiguous bit layout regardless of this setting --
    /// see is_orion2's doc comment at each of those call sites.
    pub new_pa_board: Arc<AtomicBool>,
    /// Live selector (Settings -> Open Collector) for which analog
    /// front-end/filter addon board is physically fitted -- one of the
    /// FILTER_BOARD_* constants above, matching piHPSDR's own
    /// `filter_board` setting (radio_menu.c) in spirit. Currently only
    /// ALEX's/APOLLO's front-end register-enable bits (p1_build_packet/
    /// p2_general_packet) are gated on this; N2ADR is a one-shot OC-mask
    /// preset applied from the UI, not something read per-packet at all
    /// (see main.rs's N2ADR_OC_PRESET).
    pub filter_board: Arc<AtomicU8>,
    /// Charly25's first repurposed +18dB gain stage (LT2208_GAIN_ON) --
    /// see p1_build_packet's own doc comment on its identically-named
    /// param. Only meaningful when filter_board ==
    /// FILTER_BOARD_CHARLY25, and only on P1 (no P2 equivalent exists).
    pub charly25_preamp1: Arc<AtomicBool>,
    /// Charly25's second repurposed +18dB gain stage (repurposes
    /// LT2208_DITHER_ON) -- see p1_build_packet's own doc comment.
    pub charly25_preamp2: Arc<AtomicBool>,
    /// Desired TX output power in watts, converted to each protocol's
    /// actual drive byte via drive_byte_for_watts -- see that
    /// function's doc comment. Confirmed by the user to belong at byte
    /// 345 of the P2 High Priority packet (P1's equivalent is command
    /// address=3); previously never set at all on P2 (left at 0), which
    /// the radio may have refused to transmit at, same as the
    /// previously-unset TX frequency bytes. Starts deliberately low
    /// (see RadioSession::start) rather than defaulting to max power.
    pub tx_power_watts: Arc<AtomicU32>,
    /// Current band's PA gain in dB (f32 bits, via
    /// f32::to_bits/from_bits), fed into drive_byte_for_watts in place
    /// of a flat constant. main.rs owns the actual per-band calibration
    /// table (keyed by band name, alongside its other per-band UI
    /// state) and keeps this updated to whichever band the current
    /// frequency falls in -- radio.rs has no concept of bands, so it
    /// just carries whatever single resolved value main.rs last stored
    /// here. Defaults to DEFAULT_PA_GAIN_DB.
    pub pa_gain_db: Arc<AtomicU32>,
    /// Forward-power ADC reading reported back by the radio itself
    /// while transmitting (P1: confirmed via a working reference --
    /// status address 1, bytes 3-4 of the incoming C&C header. P2:
    /// confirmed via the official protocol spec -- bytes 14-15 of the
    /// incoming High-Priority status packet). NOT converted to watts
    /// here -- that needs board-specific calibration constants,
    /// confirmed by the user and applied in main.rs's
    /// power_watts_and_swr (kept at the UI layer since it's a pure,
    /// board-dependent display-time conversion, not radio state). P2:
    /// IS a 16-sample moving average of the raw per-packet reading
    /// (`p2_receiver_loop`'s own fwd_acc), not the single latest raw
    /// value -- see that averaging's own doc comment for why (matches
    /// piHPSDR's identical `fwd_acc` smoothing, confirmed necessary via
    /// real-hardware diagnostic logging: the true raw single-packet
    /// reading genuinely alternates between near-zero and full-scale).
    pub tx_forward_power: Arc<AtomicU32>,
    /// Same as tx_forward_power but for reverse (reflected) power --
    /// P1 confirmed at status address 2, bytes 1-2; P2 confirmed at
    /// bytes 22-23 of the High-Priority status packet. Needed together
    /// with forward power to compute SWR.
    pub tx_reverse_power: Arc<AtomicU32>,
    /// ADC0/ADC1 front-end overload flags -- set when the radio's own
    /// status packet reports the front end clipping (P1: address 0/4's
    /// C1/C2 bit 0, confirmed against piHPSDR's old_protocol.c; P2:
    /// byte 5 bits 0/1 of the incoming High-Priority status packet,
    /// confirmed against piHPSDR's new_protocol.c -- `adc[0].overload
    /// |= buffer[5] & 0x01;`/`adc[1].overload |= (buffer[5] & 0x02) >>
    /// 1;`). Added specifically because PureSignal RX-feedback shares
    /// ADC0 with the main receiver: real-hardware testing found
    /// piHPSDR showing an explicit "ADC0 Overload" warning below 24dB
    /// of Feedback Attenuation on the same radio/antenna hpsdr-rs was
    /// being tested on, with no equivalent visibility here at all --
    /// clipped/overloaded samples would plausibly explain much of the
    /// marginal PS calibration behavior chased this session, and are
    /// generally useful to surface for ordinary RX too.
    pub adc0_overload: Arc<AtomicBool>,
    pub adc1_overload: Arc<AtomicBool>,
    /// The radio's own real-time "am I actually keyed/transmitting right
    /// now" status, as reported by its internal CW keyer -- P1: C0 byte
    /// bit 0 of the incoming status frame; P2: byte 4 bit 0x01 of the
    /// incoming High-Priority status packet (same byte tx_fifo_overrun/
    /// tx_fifo_underrun already read bits from). Confirmed against
    /// piHPSDR's old_protocol.c/new_protocol.c, both calling this exact
    /// bit `local_ptt`.
    ///
    /// NOT the same thing as raw paddle-CONTACT state (dot/dash bits,
    /// C0 bit 1-2 / byte 4 bits 0x02/0x04) -- this project used to read
    /// those instead, which is wrong for anything but a straight key:
    /// with Iambic sending, the OPERATOR's paddle contact can stay
    /// physically closed (squeezed) continuously across a whole string
    /// of dots and dashes, while the radio's own internal keyer
    /// autonomously inserts the correct on/off timing for each element
    /// -- a real report confirmed exactly this: straight-key sidetone
    /// had audible gaps between elements, Iambic sidetone sounded like
    /// one continuous tone with no gaps at all, because the raw contact
    /// bits genuinely don't toggle during a held squeeze even though
    /// the actual keyed RF/audio does. This bit is the radio's OWN
    /// fully-timed answer to "is RF/sidetone audible right now",
    /// correct for straight key, Iambic A, and Iambic B alike -- and,
    /// per piHPSDR's own new_protocol.c comment, it already reflects
    /// the radio's own Break-in Delay/hang-time decision too, so main.
    /// rs just mirrors it directly into session.mox rather than running
    /// a separate software hang-timer that would only approximate what
    /// the hardware already gets exactly right (see ConnectedState's
    /// own cw_break_in_active doc comment).
    pub cw_ptt_active: Arc<AtomicBool>,
    /// Raw paddle-CONTACT state (bit 0 = dot engaged, bit 1 = dash
    /// engaged) -- deliberately normalized to the SAME bit meaning
    /// regardless of protocol (P1: C0 bit 2 = dot, bit 1 = dash; P2:
    /// byte 4 bit 1 = dot, bit 2 = dash -- confirmed against piHPSDR's
    /// old_protocol.c/new_protocol.c; note P1 and P2 disagree on which
    /// physical bit position means which paddle, swapped explicitly
    /// where each is parsed). This is exactly the signal
    /// cw_ptt_active's own doc comment explains is WRONG for
    /// reconstructing individual Iambic elements (it's raw operator
    /// input, not the radio's own timed output) -- but it's also the
    /// ONLY thing available for that purpose, so audio::CwSidetone uses
    /// it to run its own small iambic state machine (mirroring
    /// deskHPSDR's iambic.c algorithm) purely to approximate per-
    /// element sidetone timing during a held Iambic squeeze. NOT used
    /// for any real keying decision anywhere -- the radio's own
    /// internal keyer alone still owns that, via cw_ptt_active/mox as
    /// before. main.rs's stuck-key protection (CW_STUCK_KEY_TIMEOUT)
    /// also times it: contacts closed for 10 s is a stuck key.
    pub cw_paddle_contacts: Arc<AtomicU8>,
    /// P2 only (byte 4, bits 0x40/0x20 of the incoming High-Priority
    /// status packet, confirmed against piHPSDR's new_protocol.c --
    /// `tx_fifo_overrun |= (buffer[4] & 0x40) >> 6;`/`tx_fifo_underrun
    /// |= (buffer[4] & 0x20) >> 5;`). The radio's own signal that its
    /// TX IQ sample FIFO ran dry (host isn't keeping up) or overflowed
    /// -- a real, hardware-side pacing problem distinct from any
    /// software-side queue (e.g. tci_tx_audio), which can be perfectly
    /// healthy while this still happens downstream. Added while
    /// investigating a real-hardware report of TX power cycling
    /// (35-55W instead of a steady level) with an otherwise-clean
    /// spectrum over TCI-sourced audio -- exactly what a periodically
    /// starved/overrun TX FIFO would plausibly cause, and something
    /// this project had no visibility into at all before this. Left
    /// unset (always false) on P1, which has no general equivalent --
    /// piHPSDR's own P1 handling of this is HermesLite-II-specific,
    /// not applicable to other P1 boards.
    pub tx_fifo_underrun: Arc<AtomicBool>,
    pub tx_fifo_overrun: Arc<AtomicBool>,
    /// Packets from the radio lost on the way, counted from the gaps in
    /// their sequence numbers (P1's EP6 stream; each P2 DDC's own), since
    /// the session started. Stays 0 for USB radios. Shown under the
    /// spectrum when it goes up: lost packets are gaps in the audio and
    /// jumps in the spectrum together.
    pub lost_packets: Arc<AtomicU64>,
    /// IQ packets received from the radio since the session started, to
    /// set lost_packets against (Settings -> About). 0 for USB radios.
    pub received_packets: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    sender_thread: Option<JoinHandle<()>>,
    receiver_thread: Option<JoinHandle<()>>,
    /// Diversity combiner -- see spawn_diversity_combiner's doc comment.
    /// Always None unless diversity_enabled (set right after
    /// start_protocol1/2 returns, see RadioSession::start, or live via
    /// set_diversity_enabled).
    diversity_combiner_thread: Option<JoinHandle<()>>,
    /// Dedicated stop flag for diversity_combiner_thread, separate from
    /// `stop_flag` (which sender_loop/receiver_loop also use, and which
    /// must NOT stop just because diversity got toggled off live) --
    /// see set_diversity_enabled. Fresh Arc each time the combiner is
    /// (re)spawned, so a stale flag from a previous spawn can never
    /// leak into a new one. None whenever the combiner isn't running.
    diversity_combiner_stop: Option<Arc<AtomicBool>>,
    /// P2 only -- p2_tx_iq_loop's handle. Always None on P1, which
    /// streams TX audio through the existing sender_loop instead (its
    /// packet cadence is already fast enough to double as an audio
    /// stream; P2's isn't, hence the separate thread -- see
    /// p2_tx_iq_loop's doc comment).
    tx_iq_thread: Option<JoinHandle<()>>,
    /// P2 only -- p2_rx_audio_loop's handle. Always None on P1, which
    /// streams RX audio through the existing sender_loop instead (same
    /// reasoning as tx_iq_thread being P2-only).
    rx_audio_thread: Option<JoinHandle<()>>,
    protocol: u8,
    radio_ip: std::net::IpAddr,
    /// A clone of the session's own socket, kept ONLY so send_stop_command
    /// can send the Stop packet from the SAME local port the rest of the
    /// session used, instead of a brand new one. BUG FIX: this used to
    /// bind a fresh throwaway socket (`UdpSocket::bind(("0.0.0.0", 0))`)
    /// just for the Stop packet -- confirmed via a real side-by-side
    /// packet capture (fresh connect with diversity enabled: works
    /// indefinitely; in-app reconnect to enable/disable it: reliably
    /// hangs the radio after about a second, every time) that a
    /// reconnect sends from FOUR different source ports within about a
    /// second (the ending session's own data port, its own throwaway
    /// Stop port, the new session's data port, and -- if toggled back --
    /// another throwaway Stop port), while a fresh connect never sends a
    /// Stop at all and only ever uses one port. piHPSDR, by contrast,
    /// keeps one socket for its entire process lifetime and never
    /// recreates it across a diversity/PureSignal-style reconnect. This
    /// board's P1/Metis firmware is a plausible candidate for having a
    /// single-peer assumption that a Stop arriving from an unrelated
    /// port -- right as a brand new session is also mid-handshake from
    /// yet another port -- could genuinely confuse. Doesn't fully match
    /// piHPSDR's approach (this project still opens a new socket, hence
    /// a new port, for each reconnect's actual data session), but at
    /// least makes the Stop packet itself consistent with the session it
    /// belongs to, which is the cheapest testable step toward that.
    stop_socket: UdpSocket,
    /// True only for a classic Ozy/Mercury/Penny session (see
    /// start_protocol1_ozy_usb) -- checked by send_stop_command to skip
    /// the UDP-specific stop packet (there's no radio_ip/stop_socket
    /// peer to send it to; stopping an Ozy session is just `stop_flag`
    /// + thread joins). The actual USB handles are owned by
    /// ozy_sender_loop/ozy_receiver_loop/ozy_i2c_loop themselves (each
    /// holds an exclusive endpoint or the control-transfer Interface --
    /// see ozy.rs's RxEndpoint/TxEndpoint/OzyDevice doc comments), not
    /// stored here.
    is_ozy: bool,
    /// An ANAN G2 through XDMA (see P2Socket): the stop goes to it, and
    /// closes it, rather than to a network address.
    saturn: Option<Arc<crate::saturn::SaturnLink>>,
    /// The main window's Power (and TCI's start/stop, as Thetis's Power):
    /// off, the radio is told to stop sending and nothing more is sent to
    /// it, but this session -- and so the window, the DSP and the
    /// rigctl/TCI/CAT servers -- stays. Read live by the network sender
    /// loops (sender_loop, p2_sender_loop, p2_tx_iq_loop,
    /// p2_rx_audio_loop): on going off they send the stop, on coming back
    /// the start. USB radios are paused and restarted by main.rs
    /// (set_power) through stop_usb_sdr_threads and their restarts.
    /// RadioSettings::powered is the value a session starts with.
    pub powered: Arc<AtomicBool>,
    /// `pub` so main.rs's About tab can show the firmware versions read
    /// at connect time.
    pub ozy_versions: Option<crate::ozy::OzyVersions>,
    /// Ozy only: the Atlas clock sources -- see OzyAtlas. `pub` for
    /// main.rs's Settings -> RX.
    pub ozy_atlas: Option<Arc<OzyAtlas>>,
    /// ozy_i2c_loop's handle -- joined in `stop()` alongside the other
    /// threads. Always None on every other transport.
    ozy_i2c_thread: Option<JoinHandle<()>>,
    /// True only for an RX-888 session -- same "no UDP peer to send a
    /// stop packet to" reasoning as `is_ozy`, see send_stop_command.
    is_rx888: bool,
    /// rx888_control_loop's / rtlsdr_control_loop's handle (attenuator
    /// or tuner polling, on its own thread separate from the
    /// bulk-streaming receiver_thread -- see rx888_control_loop's own
    /// doc comment for why: a real report that issuing the attenuator's
    /// USB control transfer from the SAME thread as the hot bulk-read
    /// loop corrupted the ADC sample stream). Joined in `stop()`
    /// alongside the other threads. Always None on every other
    /// transport.
    usb_control_thread: Option<JoinHandle<()>>,
    /// Some(the dongle's usb_port::port_mac) only for an RTL-SDR session
    /// -- same "no UDP peer" reasoning as `is_rx888`; the MAC is how
    /// restart_dongle_at_rate reopens the same dongle.
    rtlsdr_mac: Option<[u8; 6]>,
    /// RTL-SDR only: direct-sampling / tuner-AGC settings polled by
    /// rtlsdr_control_loop (RF gain itself is `rx_attenuation`, see
    /// rtlsdr::Controls' doc comment). `pub` for main.rs's Settings -> RX.
    pub rtlsdr_controls: Option<Arc<rtlsdr::Controls>>,
    /// Some(the stick's usb_port::port_mac) only for an MSi2500
    /// (MSI.SDR) session -- same reasoning as `rtlsdr_mac`, and shares
    /// its start/restart path (see start_usb_dongle).
    mirisdr_mac: Option<[u8; 6]>,
    /// Some(iiod's address) only for a Pluto session -- shares the
    /// dongles' start/restart path too.
    pluto_addr: Option<std::net::SocketAddr>,
    /// Pluto only: the transponder view (see transponder.rs). `pub` for
    /// the DATV window.
    pub pluto_scan: Option<Arc<transponder::Scan>>,
    /// Pluto only: stops pluto_tx_loop (tx_iq_thread) -- see its spawn
    /// in start_usb_dongle for why not `stop_flag`.
    pluto_tx_stop: Option<Arc<AtomicBool>>,
    /// RTL-SDR / MSi2500 / Pluto only: see DongleRate -- how a sample rate change
    /// reaches the running receiver/control threads without reopening
    /// the dongle.
    dongle_rate: Option<Arc<DongleRate>>,
}

impl RadioSession {
    pub fn start(device: &Device, settings: RadioSettings) -> io::Result<Self> {
        let frequency_hz = Arc::new(AtomicU32::new(settings.frequency_hz));
        // See RadioSession::tx_frequency_hz's doc comment. Starts equal
        // to frequency_hz (no CTUN offset yet at connect time).
        let tx_frequency_hz = Arc::new(AtomicU32::new(settings.frequency_hz));
        // See RadioSession::rx_frequency_hz's doc comment. Same starting
        // value/reasoning as tx_frequency_hz above.
        let rx_frequency_hz = Arc::new(AtomicU64::new(settings.frequency_hz as u64));
        // See RadioSession::requested_frequency_hz's doc comment. Starts
        // equal to frequency_hz so the very first per-frame reconcile
        // sees no pending request.
        let requested_frequency_hz = Arc::new(AtomicU64::new(settings.frequency_hz as u64));
        let sample_rate = Arc::new(AtomicU32::new(settings.sample_rate));
        let adc = Arc::new(AtomicU32::new(0));
        let rx_antenna = Arc::new(AtomicU32::new(0));
        let tx_antenna = Arc::new(AtomicU32::new(0));
        // See RadioSettings::rx_attenuation's doc comment -- main.rs
        // loads this from Config, falling back to RadioSettings::default's
        // own non-zero default rather than the old hardcoded 0dB, which
        // real-hardware testing confirmed causes front-end overload on
        // an ordinary HF antenna.
        let rx_attenuation = Arc::new(AtomicU32::new(settings.rx_attenuation));
        // See RadioSession::ps_tx_attenuation's doc comment.
        let ps_tx_attenuation = Arc::new(AtomicU32::new(settings.ps_tx_attenuation));
        let mox = Arc::new(AtomicBool::new(false));
        // See RadioSession::tx_tail_delay_ms's doc comment.
        let tx_tail_delay_ms = Arc::new(AtomicU32::new(settings.tx_tail_delay_ms));
        let mox_tail_generation = Arc::new(AtomicU32::new(0));
        let tx_iq = Arc::new(Mutex::new(VecDeque::with_capacity(TX_IQ_BUFFER_CAPACITY)));
        let tci_tx_audio = Arc::new(Mutex::new(VecDeque::with_capacity(TCI_TX_AUDIO_CAPACITY)));
        let tci_tx_gain = Arc::new(Mutex::new(1.0f32));
        // Deliberately low rather than defaulting to max power -- easier
        // to notice "too low, turn it up" on a bench test than to start
        // a first-ever TX test at full drive into whatever's connected
        // to the antenna port.
        let tx_power_watts = Arc::new(AtomicU32::new(2));
        let cw_keyer = Arc::new(CwKeyerAtomics::default());
        let cw_mode_active = Arc::new(AtomicBool::new(false));
        let pa_gain_db = Arc::new(AtomicU32::new(DEFAULT_PA_GAIN_DB.to_bits()));
        let tx_forward_power = Arc::new(AtomicU32::new(0));
        let tx_reverse_power = Arc::new(AtomicU32::new(0));
        let ps_rx_feedback_iq = Arc::new(Mutex::new(VecDeque::with_capacity(PS_FEEDBACK_BUFFER_CAPACITY)));
        let ps_tx_feedback_iq = Arc::new(Mutex::new(VecDeque::with_capacity(PS_FEEDBACK_BUFFER_CAPACITY)));
        let rx_audio_to_radio = Arc::new(Mutex::new(VecDeque::with_capacity(RX_AUDIO_TO_RADIO_CAPACITY)));
        let send_rx_audio_to_radio = Arc::new(AtomicBool::new(false));
        // See RadioSession::hl2_ak4951_codec's doc comment.
        let hl2_ak4951_codec = Arc::new(AtomicBool::new(false));
        let new_pa_board = Arc::new(AtomicBool::new(false));
        // See RadioSession::filter_board/charly25_preamp1/2's doc
        // comments -- seeded from Config via RadioSettings, same
        // pattern as rx_attenuation just above this whole block.
        let filter_board = Arc::new(AtomicU8::new(settings.filter_board));
        let charly25_preamp1 = Arc::new(AtomicBool::new(settings.charly25_preamp1));
        let charly25_preamp2 = Arc::new(AtomicBool::new(settings.charly25_preamp2));
        let radio_mic_audio = Arc::new(Mutex::new(VecDeque::with_capacity(RADIO_MIC_AUDIO_CAPACITY)));
        let tx_audio_source = Arc::new(AtomicU8::new(TX_AUDIO_SOURCE_AUTO));
        let tci_wants_mic = Arc::new(AtomicBool::new(false));
        let mic_ptt_enabled = Arc::new(AtomicBool::new(false));
        let mic_bias_enabled = Arc::new(AtomicBool::new(false));
        let mic_ptt_on_tip = Arc::new(AtomicBool::new(false));
        // See RadioSession::diversity_enabled/diversity_gain_db/
        // diversity_phase_deg/diversity_main_raw_iq's doc comments.
        // diversity_enabled is live (P1) -- shared with start_protocol1's
        // sender_loop/receiver_loop so they can react to
        // set_diversity_enabled without a reconnect.
        let diversity_enabled = Arc::new(AtomicBool::new(settings.diversity_enabled));
        let diversity_gain_db = Arc::new(AtomicU32::new(settings.diversity_gain_db.to_bits()));
        let diversity_phase_deg = Arc::new(AtomicU32::new(settings.diversity_phase_deg.to_bits()));
        let diversity_main_raw_iq = Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY)));
        // See RadioSession::puresignal_enabled's doc comment -- live on
        // both protocols, same pattern as diversity_enabled just above.
        let puresignal_enabled = Arc::new(AtomicBool::new(settings.puresignal_enabled));
        let adc0_overload = Arc::new(AtomicBool::new(false));
        let adc1_overload = Arc::new(AtomicBool::new(false));
        let cw_ptt_active = Arc::new(AtomicBool::new(false));
        let cw_paddle_contacts = Arc::new(AtomicU8::new(0));
        let tx_fifo_underrun = Arc::new(AtomicBool::new(false));
        let tx_fifo_overrun = Arc::new(AtomicBool::new(false));
        // Checked ahead of the protocol match below, not instead of it:
        // Ozy still reports protocol 1 (it IS P1 framing, just over USB
        // instead of UDP -- see ozy.rs's module doc comment), so every
        // OTHER P1-vs-P2 branch elsewhere in this codebase that keys off
        // `device.protocol == 1` already does the right thing for it.
        let mut result = if device.board == Boards::Ozy {
            start_protocol1_ozy_usb(
                device, settings, frequency_hz, tx_frequency_hz, rx_frequency_hz, requested_frequency_hz, sample_rate, adc, rx_antenna, tx_antenna, rx_attenuation,
                ps_tx_attenuation, mox, tx_iq, tci_tx_audio, tci_tx_gain, tx_power_watts, cw_keyer, cw_mode_active, pa_gain_db,
                tx_forward_power, tx_reverse_power, adc0_overload, cw_ptt_active, cw_paddle_contacts, adc1_overload,
                tx_fifo_underrun, tx_fifo_overrun, ps_rx_feedback_iq, ps_tx_feedback_iq,
                rx_audio_to_radio, send_rx_audio_to_radio, hl2_ak4951_codec, new_pa_board, filter_board, charly25_preamp1, charly25_preamp2, tx_tail_delay_ms, mox_tail_generation, radio_mic_audio, tx_audio_source,
                tci_wants_mic, mic_ptt_enabled, mic_bias_enabled, mic_ptt_on_tip,
                diversity_enabled, diversity_gain_db, diversity_phase_deg, diversity_main_raw_iq,
                puresignal_enabled,
            )
        } else if device.board == Boards::Rx888 {
            start_rx888_usb(
                device, settings, frequency_hz, tx_frequency_hz, rx_frequency_hz, requested_frequency_hz, sample_rate, adc, rx_antenna, tx_antenna, rx_attenuation,
                ps_tx_attenuation, mox, tx_iq, tci_tx_audio, tci_tx_gain, tx_power_watts, cw_keyer, cw_mode_active, pa_gain_db,
                tx_forward_power, tx_reverse_power, adc0_overload, cw_ptt_active, cw_paddle_contacts, adc1_overload,
                tx_fifo_underrun, tx_fifo_overrun, ps_rx_feedback_iq, ps_tx_feedback_iq,
                rx_audio_to_radio, send_rx_audio_to_radio, hl2_ak4951_codec, new_pa_board, filter_board, charly25_preamp1, charly25_preamp2, tx_tail_delay_ms, mox_tail_generation, radio_mic_audio, tx_audio_source,
                tci_wants_mic, mic_ptt_enabled, mic_bias_enabled, mic_ptt_on_tip,
                diversity_enabled, diversity_gain_db, diversity_phase_deg, diversity_main_raw_iq,
                puresignal_enabled,
            )
        } else if matches!(device.board, Boards::RtlSdr | Boards::MsiSdr | Boards::Pluto) {
            start_usb_dongle(
                device, settings, frequency_hz, tx_frequency_hz, rx_frequency_hz, requested_frequency_hz, sample_rate, adc, rx_antenna, tx_antenna, rx_attenuation,
                ps_tx_attenuation, mox, tx_iq, tci_tx_audio, tci_tx_gain, tx_power_watts, cw_keyer, cw_mode_active, pa_gain_db,
                tx_forward_power, tx_reverse_power, adc0_overload, cw_ptt_active, cw_paddle_contacts, adc1_overload,
                tx_fifo_underrun, tx_fifo_overrun, ps_rx_feedback_iq, ps_tx_feedback_iq,
                rx_audio_to_radio, send_rx_audio_to_radio, hl2_ak4951_codec, new_pa_board, filter_board, charly25_preamp1, charly25_preamp2, tx_tail_delay_ms, mox_tail_generation, radio_mic_audio, tx_audio_source,
                tci_wants_mic, mic_ptt_enabled, mic_bias_enabled, mic_ptt_on_tip,
                diversity_enabled, diversity_gain_db, diversity_phase_deg, diversity_main_raw_iq,
                puresignal_enabled,
            )
        } else {
            match device.protocol {
            1 => start_protocol1(
                device, settings, frequency_hz, tx_frequency_hz, rx_frequency_hz, requested_frequency_hz, sample_rate, adc, rx_antenna, tx_antenna, rx_attenuation,
                ps_tx_attenuation, mox, tx_iq, tci_tx_audio, tci_tx_gain, tx_power_watts, cw_keyer, cw_mode_active, pa_gain_db,
                tx_forward_power, tx_reverse_power, adc0_overload, cw_ptt_active, cw_paddle_contacts, adc1_overload,
                tx_fifo_underrun, tx_fifo_overrun, ps_rx_feedback_iq, ps_tx_feedback_iq,
                rx_audio_to_radio, send_rx_audio_to_radio, hl2_ak4951_codec, new_pa_board, filter_board, charly25_preamp1, charly25_preamp2, tx_tail_delay_ms, mox_tail_generation, radio_mic_audio, tx_audio_source,
                tci_wants_mic, mic_ptt_enabled, mic_bias_enabled, mic_ptt_on_tip,
                diversity_enabled, diversity_gain_db, diversity_phase_deg, diversity_main_raw_iq,
                puresignal_enabled,
            ),
            2 => start_protocol2(
                device, settings, frequency_hz, tx_frequency_hz, rx_frequency_hz, requested_frequency_hz, sample_rate, adc, rx_antenna, tx_antenna, rx_attenuation,
                ps_tx_attenuation, mox, tx_iq, tci_tx_audio, tci_tx_gain, tx_power_watts, cw_keyer, cw_mode_active, pa_gain_db,
                tx_forward_power, tx_reverse_power, adc0_overload, cw_ptt_active, cw_paddle_contacts, adc1_overload,
                tx_fifo_underrun, tx_fifo_overrun, ps_rx_feedback_iq, ps_tx_feedback_iq,
                rx_audio_to_radio, send_rx_audio_to_radio, hl2_ak4951_codec, new_pa_board, filter_board, charly25_preamp1, charly25_preamp2, tx_tail_delay_ms, mox_tail_generation, radio_mic_audio, tx_audio_source,
                tci_wants_mic, mic_ptt_enabled, mic_bias_enabled, mic_ptt_on_tip,
                diversity_enabled, diversity_gain_db, diversity_phase_deg, diversity_main_raw_iq,
                puresignal_enabled,
            ),
            p => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown protocol {p}"),
            )),
            }
        };
        // Diversity combiner -- spawned here (not inside start_protocol1/2)
        // since it's protocol-agnostic: it only touches queues, never the
        // wire format. See RadioSession::diversity_main_raw_iq's doc
        // comment for what it does. Needs `session.iq_buffers[1]` to
        // exist, which real_receivers' `.max(2)` (inside start_protocol1/
        // 2, see their own diversity_enabled handling) guarantees whenever
        // diversity_enabled is true.
        if let Ok(session) = &mut result {
            if session.diversity_enabled.load(Ordering::Relaxed) {
                session.spawn_diversity_combiner_now();
            }
        }
        result
    }

    /// Keys or unkeys the transmitter. See RadioSession::mox's doc
    /// comment for who reads this.
    ///
    /// SAFETY: this is the one call in this whole project that can
    /// cause actual RF to leave the radio. Callers (UI PTT control,
    /// rigctl/TCI PTT commands) are responsible for only calling this
    /// with `true` when the operator actually intends to transmit --
    /// this method itself does no license/band/power-limit checking
    /// whatsoever.
    ///
    /// See `tx_tail_delay_ms`'s own doc comment for why key-up isn't
    /// always immediate. Key-down (`on == true`) always is -- a tail
    /// delay only ever makes sense on release, holding the transmitter
    /// open a little LONGER than requested, never shorter/later to
    /// actually key.
    ///
    /// Mechanism: `mox_tail_generation` is bumped on every call
    /// (key-down or key-up). A key-up with a non-zero delay spawns a
    /// short-lived thread that sleeps for the delay, then only writes
    /// `mox = false` if the generation it captured is STILL the latest
    /// one -- i.e. nothing else (a fresh key-down resuming
    /// transmission, or another release) happened in the meantime. A
    /// generation bump on every call, not just key-down, means a
    /// rapid double-release (e.g. two quick Tune taps) can't leave two
    /// stale timers both thinking they're still current -- each
    /// release invalidates whatever delayed-drop the previous one
    /// scheduled, so only the LAST key-up's timer ever actually fires.
    pub fn set_mox(&self, on: bool) {
        // Powered off (see RadioSession::powered): never keyed. CAT, MIDI
        // and the remote servers write `mox` themselves; main.rs drops
        // those each frame, and nothing reaches the radio meanwhile.
        if on && !self.powered.load(Ordering::Relaxed) {
            return;
        }
        let generation = self.mox_tail_generation.fetch_add(1, Ordering::Relaxed) + 1;
        if on {
            self.mox.store(true, Ordering::Relaxed);
            return;
        }
        let delay_ms = self.tx_tail_delay_ms.load(Ordering::Relaxed);
        if delay_ms == 0 {
            self.mox.store(false, Ordering::Relaxed);
            return;
        }
        let mox = Arc::clone(&self.mox);
        let mox_tail_generation = Arc::clone(&self.mox_tail_generation);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(delay_ms as u64));
            if mox_tail_generation.load(Ordering::Relaxed) == generation {
                mox.store(false, Ordering::Relaxed);
            }
        });
    }

    pub fn mox_active(&self) -> bool {
        self.mox.load(Ordering::Relaxed)
    }

    /// Bumped by every set_mox and force_mox_off: unchanged since a
    /// set_mox(false) means its tail delay is still the latest word on
    /// MOX (main.rs's VOX uses it to take back its own tail).
    pub fn mox_generation(&self) -> u32 {
        self.mox_tail_generation.load(Ordering::Relaxed)
    }

    /// Network radios' Power -- see RadioSession::powered. Unkeys first,
    /// as `stop` does. USB radios are paused/restarted by the caller.
    pub fn set_powered(&self, on: bool) {
        if !on {
            self.force_mox_off();
        }
        self.powered.store(on, Ordering::SeqCst);
    }

    pub fn is_powered(&self) -> bool {
        self.powered.load(Ordering::Relaxed)
    }

    /// Immediately drops MOX, bypassing `tx_tail_delay_ms` entirely
    /// (and invalidating/cancelling any already-pending delayed drop a
    /// previous `set_mox(false)` call may have scheduled, via the same
    /// generation bump). For unkey paths where ANY extra delay would be
    /// wrong, not just unnecessary:
    /// - Session teardown (`stop`, just below) -- "must never leave the
    ///   transmitter keyed" can't wait on a timer.
    /// - The TX-disarm safety path (main.rs's "Enable Transmit" off) --
    ///   same reasoning, already documented there as "disarming must be
    ///   at least as safe as never having armed at all."
    /// - CW keying (break-in's own per-element hang time, and CW text
    ///   send's own timing) -- both are already correctly tuned
    ///   elsewhere for CW's own timing needs; a generic PTT tail delay
    ///   layered on top wouldn't just be redundant, it would actively
    ///   break CW at any real WPM (holding MOX through the start of the
    ///   next element instead of dropping between them).
    ///
    /// Nothing still queued is sent either (see TxEnd::unkey_now).
    pub fn force_mox_off(&self) {
        self.mox_tail_generation.fetch_add(1, Ordering::Relaxed);
        self.tx_end.unkey_now.store(true, Ordering::Relaxed);
        self.mox.store(false, Ordering::Relaxed);
    }

    /// Retunes the running receiver. Takes effect on the next packet the
    /// sender thread sends (up to one pacing interval away -- effectively
    /// immediate for P1, up to 250ms for P2's keep-alive cadence).
    pub fn set_frequency(&self, hz: u32) {
        self.frequency_hz.store(hz, Ordering::Relaxed);
    }

    /// Changes the live radio-side sample rate (P1: shared across all
    /// receivers; P2: this receiver's DDC only). Same timing as
    /// set_frequency. NOTE: this alone does not update WDSP's demod
    /// chain, which has its input rate fixed at channel-creation time --
    /// callers must recreate SpectrumHandle/AudioOutput after calling
    /// this for the whole pipeline to stay consistent.
    pub fn set_sample_rate(&self, hz: u32) {
        self.sample_rate.store(hz, Ordering::Relaxed);
    }

    /// Activates the next configured-but-inactive receiver (P2 only --
    /// for P1 this always returns None, since extra_frequencies_hz is
    /// always empty there). Returns the new receiver's overall index
    /// (1-based, since 0 is the original receiver) if one was available.
    pub fn add_receiver(&self) -> Option<usize> {
        let current = self.active_receiver_count.load(Ordering::Relaxed) as usize;
        if current >= self.iq_buffers.len() {
            return None; // no more configured slots
        }
        self.active_receiver_count.store((current + 1) as u32, Ordering::Relaxed);
        Some(current)
    }

    /// Spawns the diversity combiner now, creating a fresh dedicated stop
    /// flag for it -- see spawn_diversity_combiner's and
    /// diversity_combiner_stop's doc comments.
    fn spawn_diversity_combiner_now(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn_diversity_combiner(self, Arc::clone(&stop));
        self.diversity_combiner_thread = Some(handle);
        self.diversity_combiner_stop = Some(stop);
    }

    /// Stops and joins the diversity combiner if one is running -- no-op
    /// otherwise. See diversity_combiner_stop's doc comment for why this
    /// is a SEPARATE flag from the whole session's stop_flag.
    fn stop_diversity_combiner_now(&mut self) {
        if let Some(stop) = self.diversity_combiner_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(t) = self.diversity_combiner_thread.take() {
            let _ = t.join();
        }
    }

    /// Live toggle for Diversity -- both protocols, see
    /// RadioSession::diversity_enabled's doc comment for how P1 and P2
    /// each pick this up. Updates the live flag sender_loop/receiver_loop
    /// (or p2_sender_loop/p2_receiver_loop) watch, reserves/releases wire
    /// 1 via active_receiver_count, and spawns/stops the combiner thread
    /// to match -- does NOT touch the socket/wire protocol directly,
    /// that's each protocol's own sender loop's job (P1's replays the
    /// preconfig+Start burst on noticing the change; P2's needs nothing
    /// beyond its own already-live per-cycle read).
    pub fn set_diversity_enabled(&mut self, enabled: bool) {
        self.diversity_enabled.store(enabled, Ordering::SeqCst);
        if enabled {
            // Reserve wire 1 immediately (don't wait for the next UI
            // frame's own floor logic, see main.rs's diversity_floor) so
            // sender_loop's very next packet already reflects it.
            if self.active_receiver_count.load(Ordering::Relaxed) < 2 {
                self.active_receiver_count.store(2, Ordering::Relaxed);
            }
            if self.diversity_combiner_thread.is_none() {
                self.spawn_diversity_combiner_now();
            }
        } else {
            self.stop_diversity_combiner_now();
            // active_receiver_count's floor back down to 1 (when no
            // extra receivers are active) is handled every frame by
            // main.rs's own existing diversity_floor logic -- not
            // duplicated here.
        }
    }

    /// Live toggle for PureSignal -- both protocols, see
    /// RadioSession::puresignal_enabled's doc comment. Simpler than
    /// set_diversity_enabled: PureSignal's wire capacity is reserved
    /// unconditionally at connect time now (see ps_feedback_config's doc
    /// comment), so this never needs to touch active_receiver_count --
    /// it's a pure flag flip that sender_loop/receiver_loop (P1) or
    /// p2_sender_loop/p2_receiver_loop (P2) pick up on their own, exactly
    /// like set_diversity_enabled's flag flip does.
    pub fn set_puresignal_enabled(&mut self, enabled: bool) {
        self.puresignal_enabled.store(enabled, Ordering::SeqCst);
    }

    /// RX-888 / RTL-SDR only: stops this session's receiver +
    /// control-transfer threads (and clears any samples they already
    /// queued at the OLD rate) WITHOUT touching anything else the
    /// session owns -- pairs with `restart_rx888_at_rate` /
    /// `restart_rtlsdr_at_rate` below. Split into two calls, not
    /// one, because main.rs's change_sample_rate needs to stop the old
    /// producer BEFORE rebuilding the WDSP channel at the new rate (so
    /// nothing races it), then start the new producer AFTER (so it
    /// pushes into an already-correctly-sized channel) -- see
    /// change_sample_rate's own call sites for the exact ordering.
    ///
    /// Only ever called for `is_rx888`/`is_rtlsdr` sessions; harmless
    /// no-op otherwise (both threads are always `None` for every other
    /// board).
    ///
    /// RTL-SDR / MSi2500: only pauses the receiver -- the dongle stays
    /// open and streaming, see DongleRate.
    /// RTL-SDR / MSi2500: the rate the dongle itself streams at.
    pub fn dongle_input_rate_hz(&self) -> Option<u32> {
        self.dongle_rate.as_ref().map(|r| r.input_rate_hz)
    }

    /// RTL-SDR / MSi2500: the dongle's undecimated stream (see
    /// WidebandTap).
    pub fn wideband_tap(&self) -> Option<Arc<WidebandTap>> {
        self.dongle_rate.as_ref().map(|r| Arc::clone(&r.tap))
    }

    pub fn stop_usb_sdr_threads(&mut self) {
        if let Some(rate) = &self.dongle_rate {
            rate.paused.store(true, Ordering::Release);
            self.iq_buffers[0].lock().unwrap().clear();
            return;
        }
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(t) = self.receiver_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.usb_control_thread.take() {
            let _ = t.join();
        }
        self.iq_buffers[0].lock().unwrap().clear();
    }

    /// RX-888 only: (re)opens the USB device at `output_rate_hz` (one of
    /// rx888::ddc_params_for_output_rate's supported presets, else this
    /// module's own default) and spawns fresh receiver/control threads
    /// -- always called AFTER `stop_usb_sdr_threads` above, both at
    /// initial connect (see start_rx888_usb) and on a live rate change
    /// (see main.rs's change_sample_rate).
    ///
    /// Deliberately does a full close/reopen round-trip through
    /// `rx888::initialise` rather than trying to poke the ADC rate
    /// in-place on the already-open device: this project's own
    /// discipline is to only ever reuse an already-proven real-hardware
    /// bring-up sequence for anything touching this USB protocol
    /// directly, not invent a new one specifically for a live-rate-
    /// change code path that's had no hardware iteration of its own yet.
    /// A brief interruption is expected (same as every other board's own
    /// sample-rate change), not a bug.
    ///
    /// Returns the ACTUALLY resolved output rate (may differ from
    /// `output_rate_hz` if it wasn't one of the supported presets, in
    /// which case this silently falls back to the default rather than
    /// erroring -- the UI only ever offers supported presets as buttons,
    /// so this fallback is a defensive backstop, not an expected path).
    pub fn restart_rx888_at_rate(&mut self, firmware_path: &std::path::Path, output_rate_hz: u32) -> io::Result<u32> {
        let (adc_rate_hz, decimation) = rx888::ddc_params_for_output_rate(output_rate_hz)
            .unwrap_or((rx888::DEFAULT_SAMPLE_RATE_HZ, rx888::CIC_DECIMATION));
        let (rx888_device, rx_endpoint) =
            rx888::initialise(firmware_path, self.rx_attenuation.load(Ordering::Relaxed), adc_rate_hz)?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        self.stop_flag = Arc::clone(&stop_flag);

        let receiver_stop = Arc::clone(&stop_flag);
        let receiver_buffers = self.iq_buffers.clone();
        let receiver_frequency_hz = Arc::clone(&self.frequency_hz);
        let receiver_extra_frequencies_hz = self.extra_frequencies_hz.clone();
        let receiver_active_receiver_count = Arc::clone(&self.active_receiver_count);
        self.receiver_thread = Some(thread::spawn(move || {
            rx888_receiver_loop(
                rx_endpoint,
                receiver_buffers,
                receiver_frequency_hz,
                receiver_extra_frequencies_hz,
                receiver_active_receiver_count,
                receiver_stop,
                adc_rate_hz,
                decimation,
            );
        }));

        let control_stop = Arc::clone(&stop_flag);
        let control_rx_attenuation = Arc::clone(&self.rx_attenuation);
        self.usb_control_thread = Some(thread::spawn(move || {
            rx888_control_loop(rx888_device, control_rx_attenuation, control_stop);
        }));

        Ok(adc_rate_hz / decimation)
    }

    /// RTL-SDR / MSi2500 counterpart of `restart_rx888_at_rate`, same
    /// ordering contract with stop_usb_sdr_threads (see its doc
    /// comment). The dongle itself keeps streaming at its fixed input
    /// rate and stays open: this just switches the running threads' decimation
    /// and resumes the receiver (see DongleRate). Only if the receiver
    /// has already died (a stream error) is the dongle reopened. Returns
    /// the rate actually in use.
    pub fn restart_dongle_at_rate(&mut self, output_rate_hz: u32) -> io::Result<u32> {
        let rate = self.dongle_rate.clone().ok_or_else(|| io::Error::other("not an RTL-SDR/MSI.SDR session"))?;
        let decimation = rtlsdr::decimation_for_output_rate(rate.input_rate_hz, output_rate_hz);
        let (output_rate_hz, decimation) = match decimation {
            Some(d) => (output_rate_hz, d),
            None => (rtlsdr::DEFAULT_OUTPUT_RATE_HZ, rate.input_rate_hz / rtlsdr::DEFAULT_OUTPUT_RATE_HZ),
        };
        rate.decimation.store(decimation, Ordering::Relaxed);
        // Again: a read that was mid-block when stop_usb_sdr_threads
        // paused may have pushed old-rate samples after its clear.
        self.iq_buffers[0].lock().unwrap().clear();
        rate.paused.store(false, Ordering::Release);
        if self.receiver_thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return Ok(output_rate_hz);
        }

        // Receiver gone -- shut down what's left and reopen.
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(t) = self.receiver_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.usb_control_thread.take() {
            let _ = t.join();
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        self.stop_flag = Arc::clone(&stop_flag);
        let (receiver_thread, control_thread) = if let Some(mac) = self.mirisdr_mac {
            spawn_mirisdr_threads(mac, &self.iq_buffers[0], &self.frequency_hz, &self.rx_attenuation, &stop_flag, &rate)?
        } else if let (Some(addr), Some(scan)) = (self.pluto_addr, self.pluto_scan.as_ref()) {
            spawn_pluto_threads(addr, &self.iq_buffers[0], &self.frequency_hz, &self.rx_attenuation, &stop_flag, &rate, scan)?
        } else {
            let controls = self
                .rtlsdr_controls
                .clone()
                .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "not an RTL-SDR session"))?;
            let mac = self.rtlsdr_mac.ok_or_else(|| io::Error::other("not an RTL-SDR session"))?;
            spawn_rtlsdr_threads(
                mac,
                &self.iq_buffers[0],
                &self.frequency_hz,
                &self.rx_attenuation,
                &controls,
                &stop_flag,
                &rate,
            )?
        };
        self.receiver_thread = Some(receiver_thread);
        self.usb_control_thread = Some(control_thread);
        Ok(output_rate_hz)
    }

    pub fn stop(&mut self) {
        // Unkey first, before anything else -- a session ending (app
        // closing, "Stop" clicked, sample rate change tearing this
        // down for a rebuild) must never leave the transmitter keyed.
        // force_mox_off, not set_mox(false) -- see that method's own
        // doc comment for why this path can't wait on tx_tail_delay_ms.
        self.force_mox_off();
        self.stop_flag.store(true, Ordering::SeqCst);
        // Join the sender first so it's no longer sending "keep running"
        // traffic, then tell the radio to actually stop. P1 has no
        // watchdog at all -- without an explicit stop it can stay wedged
        // in a running state until power-cycled. P2 does have a watchdog
        // but it can take up to ~1s; better to stop it immediately.
        if let Some(t) = self.sender_thread.take() {
            let _ = t.join();
        }
        if let Some(stop) = &self.pluto_tx_stop {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(t) = self.tx_iq_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.rx_audio_thread.take() {
            let _ = t.join();
        }
        self.send_stop_command();
        if let Some(t) = self.receiver_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.ozy_i2c_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.usb_control_thread.take() {
            let _ = t.join();
        }
        self.stop_diversity_combiner_now();
    }

    fn send_stop_command(&self) {
        // Ozy/RX-888 (USB): no UDP peer to send a stop packet to at all
        // -- stopping is just stop_flag + thread joins (already done by
        // the time this is called) + dropping the USB device handle.
        // Matches piHPSDR's own old_protocol.c, which short-circuits
        // equivalent stop-packet logic for DEVICE_OZY the same way.
        if self.is_ozy || self.is_rx888 || self.rtlsdr_mac.is_some() || self.mirisdr_mac.is_some() {
            return;
        }
        // See stop_socket's own doc comment -- sent from the SAME local
        // port the rest of this session used, not a fresh throwaway one.
        match self.protocol {
            1 => {
                // Same Start packet shape, Command 0x00 = stop.
                // Size confirmed against the reference (metis_stop) --
                // corrects an earlier 63-byte guess to the actual 64.
                let mut pkt = [0u8; 64];
                pkt[0] = 0xEF;
                pkt[1] = 0xFE;
                pkt[2] = 0x04;
                pkt[3] = 0x00;
                let _ = self.stop_socket.send_to(&pkt, (self.radio_ip, DATA_PORT));
            }
            2 => {
                // High Priority packet with the run bit cleared.
                let pkt = [0u8; P2_PACKET_SIZE]; // seq=0, byte4=0 (run=0) is fine for a one-shot goodbye
                if let Some(link) = &self.saturn {
                    link.send(P2_HIGH_PRIORITY_PORT, &pkt);
                    link.close();
                } else {
                    let _ = self.stop_socket.send_to(&pkt, (self.radio_ip, P2_HIGH_PRIORITY_PORT));
                }
            }
            _ => {}
        }
    }
}

impl Drop for RadioSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_protocol1(
    device: &Device,
    settings: RadioSettings,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    rx_frequency_hz: Arc<AtomicU64>,
    requested_frequency_hz: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    // See RadioSession::hl2_ak4951_codec's doc comment.
    hl2_ak4951_codec: Arc<AtomicBool>,
    // See RadioSession::new_pa_board's doc comment.
    new_pa_board: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named params' doc comments --
    // only meaningful on P1 (start_protocol1), stored/threaded through
    // unused elsewhere so RadioSession's own field is always populated
    // regardless of board/protocol.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See RadioSession::tx_tail_delay_ms/mox_tail_generation's doc
    // comments -- consumed entirely by RadioSession::set_mox, nothing
    // here needs to read them, just store them into the session.
    tx_tail_delay_ms: Arc<AtomicU32>,
    mox_tail_generation: Arc<AtomicU32>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    tci_wants_mic: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    diversity_enabled: Arc<AtomicBool>,
    diversity_gain_db: Arc<AtomicU32>,
    diversity_phase_deg: Arc<AtomicU32>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    puresignal_enabled: Arc<AtomicBool>,
) -> io::Result<RadioSession> {
    let socket = UdpSocket::bind(("0.0.0.0", 0))?;
    enlarge_receive_buffer(&socket);
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    // device.address is the radio's IP, captured from its discovery reply;
    // confirmed streaming traffic stays on the same port 1024.
    let target = std::net::SocketAddr::new(device.address.ip(), DATA_PORT);
    socket.connect(target)?;
    // See RadioSession::stop_socket's doc comment -- cloned now, before
    // `socket` itself gets consumed by the sender/receiver threads below,
    // so send_stop_command can later send from this SAME local port.
    let stop_socket = socket.try_clone()?;
    // See RadioSession::disable_pa's doc comment.
    let disable_pa = Arc::new(AtomicBool::new(false));
    let tune_active = Arc::new(AtomicBool::new(false));
    // See RadioSession::oc_rx/oc_tx's doc comments.
    let oc_rx = Arc::new(AtomicU8::new(0));
    let oc_tx = Arc::new(AtomicU8::new(0));
    // See RadioSession::rit_enabled/xit_enabled's doc comments -- seeded
    // from `settings` (see RadioSettings::rit_enabled's doc comment for
    // why) rather than left at false/0.
    let rit_enabled = Arc::new(AtomicBool::new(settings.rit_enabled));
    let rit_offset_hz = Arc::new(AtomicI32::new(settings.rit_offset_hz));
    let xit_enabled = Arc::new(AtomicBool::new(settings.xit_enabled));
    let xit_offset_hz = Arc::new(AtomicI32::new(settings.xit_offset_hz));

    // PureSignal (P1): see ps_feedback_config's doc comment. `ps_config`
    // is None only when this board has no known PS support -- everything
    // below falls back to today's exact behavior in that case.
    // `ps_wire_total` is the FIXED total receiver count the radio must be
    // told about for the feedback indices to line up (independent of
    // active_receiver_count/Add Receiver, which only tracks how many of
    // the REAL slots the UI has turned on); `real_receivers` is the cap
    // on those real slots.
    //
    // BUG FIX: this used to be gated on `settings.puresignal_enabled`,
    // reserving PS's wire capacity only for sessions that started with PS
    // already on -- which is exactly what made turning PS off live
    // impossible (there was nowhere to put its feedback samples if the
    // real-receiver slots had already grown into that space) and forced
    // a full reconnect to change either direction. Now unconditional
    // (board-gated only) so the reservation is stable for the session's
    // whole lifetime and `puresignal_enabled`'s LIVE value (read fresh by
    // sender_loop/receiver_loop below) is free to flip either way with no
    // reconnect -- see RadioSession::puresignal_enabled's doc comment for
    // the "Add Receiver" capacity cost this trades for that.
    //
    // Every board with a reservation keeps at least one real receiver
    // (max_real >= 2 below); Metis/HermesLite, where it would have been
    // zero, have no PureSignal at all -- see ps_feedback_config.
    //
    // `settings.puresignal_reserve` off skips the reservation entirely,
    // exactly as on a board without PureSignal, so every receiver the
    // board has is available to "Add Receiver".
    // Not at a sample rate the reserved receivers can't fit on the wire
    // (see puresignal_reservable).
    let ps_config = if settings.puresignal_reserve
        && puresignal_reservable(1, device.board, device.supported_receivers, settings.sample_rate)
    {
        ps_feedback_config(1, device.board, device.supported_receivers)
    } else {
        None
    };
    let mut real_receivers = match ps_config {
        Some((_, _, Some(max_real))) => settings.receivers.max(1).min(max_real),
        Some((_, _, None)) | None => settings.receivers.max(1),
    };
    // Diversity: forces at least 2 wire slots (wire 0 = ADC0/main, wire 1
    // = the reserved ADC1 aux feed) -- see RadioSession::diversity_enabled's
    // doc comment. PS and diversity are mutually exclusive (enforced in
    // main.rs's Settings UI), so no interaction with the ps_config branch
    // above to worry about here.
    if settings.diversity_enabled {
        real_receivers = real_receivers.max(2);
    }
    let ps_wire_total: Option<u8> = ps_config.map(|(_, tx_idx, _)| tx_idx + 1);
    let ps_feedback_indices: Option<(u8, u8)> = ps_config.map(|(rx_idx, tx_idx, _)| (rx_idx, tx_idx));
    // Initial value active_receiver_count starts at (see its own
    // creation just below) -- the count actually being streamed from
    // the very first packet, as opposed to `real_receivers` (this
    // board's full reported capacity, used only for buffer sizing).
    let initial_active_receivers: u32 = if settings.diversity_enabled { 2 } else { 1 };

    // Confirmed against a working reference (rustyHPSDR): before
    // sending the actual start command, the client sends TWO COMPLETE
    // rotations of all 11 C&C registers (RX/TX frequency, receiver
    // count/antenna, drive, attenuation, the fixed-value registers,
    // etc.), THEN the Start command. See p1_send_preconfig_and_start's
    // doc comment -- this is also what's replayed on a detected frame
    // desync (receiver_loop's sync check), not just here at initial
    // connect.
    //
    // BUG FIX (diversity): this used to pass `real_receivers` (this
    // board's full reported capacity -- 7 on the user's Orion2, even
    // though only 2 are ever actually streamed for diversity), NOT the
    // count the ongoing stream actually uses. Confirmed via a real
    // packet capture: preconfig's C4 byte declared "7 receivers, RX
    // sync bit set" while the ongoing stream immediately afterward
    // declared "2 receivers, RX sync bit set" -- baseline (non-
    // diversity) has an analogous 7-vs-1 mismatch that's harmless, but
    // COMBINED with the sync bit (which asks the radio to pair up its
    // DDCs), a declared-7-then-actually-2 transition very plausibly
    // leaves the FPGA's internal dual-DDC pairing setup inconsistent --
    // a real candidate for the radio going silent about a second into
    // 2-receiver diversity streaming regardless of sample rate. Now
    // matches `active_receiver_count`'s own initial value, so preconfig
    // and the ongoing stream agree on the receiver count from the very
    // first packet, not just the sync bit.
    //
    // Powered off (Discover's "Start powered off"): not started at all;
    // sender_loop sends this burst when Power comes on.
    let powered = Arc::new(AtomicBool::new(settings.powered));
    if settings.powered {
        p1_send_preconfig_and_start(
            &socket,
            ps_wire_total,
            initial_active_receivers as u8,
            settings.frequency_hz,
            settings.sample_rate,
            matches!(device.board, Boards::HermesLite | Boards::HermesLite2),
            rx_attenuation.load(Ordering::Relaxed) as u8,
            ps_tx_attenuation.load(Ordering::Relaxed) as u8,
            device.adcs,
            settings.diversity_enabled,
            puresignal_enabled.load(Ordering::Relaxed),
            &tx_iq,
            mic_ptt_enabled.load(Ordering::Relaxed),
            mic_bias_enabled.load(Ordering::Relaxed),
            mic_ptt_on_tip.load(Ordering::Relaxed),
        )?;
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>> = (0..real_receivers)
        .map(|_| Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY))))
        .collect();

    // Extra receivers beyond the first, pre-sized to whatever was
    // requested (settings.receivers, from the board's reported
    // capability -- e.g. a HermesLite2 reporting 4 via its discovery
    // reply's buf19 byte) -- capped to `real_receivers` when PureSignal
    // reserves some of that capability for feedback instead (see
    // ps_feedback_config). None are active until add_receiver() is
    // called -- active_receiver_count starts at 1. Same pattern as
    // start_protocol2's own init just below in this file. Sample rate
    // is still tracked per-extra-receiver for struct-shape parity with
    // P2, but P1 has only one real shared clock (see sample_rate_code
    // in the general-control frame, no per-receiver override slot) --
    // main.rs keeps every extra receiver's rate in sync with the
    // primary's rather than exposing it as independently adjustable.
    let extra_count = real_receivers.saturating_sub(1) as usize;
    let extra_frequencies_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.frequency_hz))).collect();
    let extra_sample_rates_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.sample_rate))).collect();
    let extra_adcs: Vec<Arc<AtomicU32>> = (0..extra_count).map(|_| Arc::new(AtomicU32::new(0))).collect();
    // Diversity reserves wire 1 out of "Add Receiver"'s reach the same
    // way receiver 0 itself is pre-consumed -- see RadioSession::
    // diversity_enabled's doc comment. Same value preconfig just used
    // (initial_active_receivers), so both phases agree.
    let active_receiver_count = Arc::new(AtomicU32::new(initial_active_receivers));

    let sender_socket = socket.try_clone()?;
    let sender_stop = Arc::clone(&stop_flag);
    let sender_frequency = Arc::clone(&frequency_hz);
    let sender_tx_frequency = Arc::clone(&tx_frequency_hz);
    let sender_sample_rate = Arc::clone(&sample_rate);
    // See TxEnd -- shared by sender_loop and the session.
    let tx_end = TxEnd::default();
    let sender_tx_end = tx_end.clone();
    let sender_mox = Arc::clone(&mox);
    let sender_tx_iq = Arc::clone(&tx_iq);
    let sender_rx_antenna = Arc::clone(&rx_antenna);
    let sender_tx_antenna = Arc::clone(&tx_antenna);
    let sender_new_pa_board = Arc::clone(&new_pa_board);
    let sender_is_orion2 = device.board == Boards::Orion2;
    let sender_active_receiver_count = Arc::clone(&active_receiver_count);
    let sender_extra_frequencies_hz = extra_frequencies_hz.clone();
    let sender_tx_power_watts = Arc::clone(&tx_power_watts);
    let sender_cw_keyer = Arc::clone(&cw_keyer);
    let sender_cw_mode_active = Arc::clone(&cw_mode_active);
    let sender_pa_gain_db = Arc::clone(&pa_gain_db);
    let sender_rx_attenuation = Arc::clone(&rx_attenuation);
    let sender_ps_tx_attenuation = Arc::clone(&ps_tx_attenuation);
    let sender_is_hermes_lite = matches!(device.board, Boards::HermesLite | Boards::HermesLite2);
    let sender_disable_pa = Arc::clone(&disable_pa);
    let sender_tune_active = Arc::clone(&tune_active);
    let sender_oc_rx = Arc::clone(&oc_rx);
    let sender_oc_tx = Arc::clone(&oc_tx);
    let sender_num_adcs = device.adcs;
    let sender_rx_audio_to_radio = Arc::clone(&rx_audio_to_radio);
    let sender_send_rx_audio_to_radio = Arc::clone(&send_rx_audio_to_radio);
    let sender_hl2_ak4951_codec = Arc::clone(&hl2_ak4951_codec);
    let sender_mic_ptt_enabled = Arc::clone(&mic_ptt_enabled);
    let sender_mic_bias_enabled = Arc::clone(&mic_bias_enabled);
    let sender_mic_ptt_on_tip = Arc::clone(&mic_ptt_on_tip);
    let sender_filter_board = Arc::clone(&filter_board);
    let sender_charly25_preamp1 = Arc::clone(&charly25_preamp1);
    let sender_charly25_preamp2 = Arc::clone(&charly25_preamp2);
    let sender_adc = Arc::clone(&adc);
    let sender_extra_adcs = extra_adcs.clone();
    // Live -- see RadioSession::diversity_enabled's doc comment.
    // sender_loop watches this itself for changes.
    let sender_diversity_enabled = Arc::clone(&diversity_enabled);
    // Live -- see RadioSession::puresignal_enabled's doc comment.
    // sender_loop watches this itself for changes, same as diversity.
    let sender_puresignal_enabled = Arc::clone(&puresignal_enabled);
    let hl2_io_board = Arc::new(Hl2IoBoardShared::default());
    let sender_hl2_io_board = Arc::clone(&hl2_io_board);
    let sender_rx_frequency = Arc::clone(&rx_frequency_hz);
    let sender_powered = Arc::clone(&powered);
    // Counted by receiver_loop; sender_loop watches it to start the radio
    // again when data stops (see StallWatch).
    let received_packets = Arc::new(AtomicU64::new(0));
    let sender_received_packets = Arc::clone(&received_packets);
    let sender_thread = thread::spawn(move || {
        sender_loop(
            sender_socket,
            sender_frequency,
            sender_tx_frequency,
            sender_sample_rate,
            sender_mox,
            sender_tx_iq,
            sender_tx_end,
            sender_active_receiver_count,
            sender_extra_frequencies_hz,
            sender_rx_antenna,
            sender_tx_antenna,
            sender_new_pa_board,
            sender_is_orion2,
            sender_tx_power_watts,
            sender_cw_keyer,
            sender_cw_mode_active,
            sender_pa_gain_db,
            sender_rx_attenuation,
            sender_ps_tx_attenuation,
            sender_is_hermes_lite,
            sender_disable_pa,
            sender_tune_active,
            sender_oc_rx,
            sender_oc_tx,
            sender_num_adcs,
            sender_adc,
            sender_extra_adcs,
            sender_diversity_enabled,
            ps_wire_total,
            sender_puresignal_enabled,
            sender_rx_audio_to_radio,
            sender_send_rx_audio_to_radio,
            sender_hl2_ak4951_codec,
            sender_mic_ptt_enabled,
            sender_mic_bias_enabled,
            sender_mic_ptt_on_tip,
            sender_filter_board,
            sender_charly25_preamp1,
            sender_charly25_preamp2,
            sender_hl2_io_board,
            sender_rx_frequency,
            sender_received_packets,
            sender_powered,
            sender_stop,
        );
    });

    let receiver_socket = socket.try_clone()?;
    let receiver_stop = Arc::clone(&stop_flag);
    let receiver_buffers = iq_buffers.clone();
    let receiver_sample_rate = Arc::clone(&sample_rate);
    let receiver_active_receiver_count = Arc::clone(&active_receiver_count);
    let receiver_tx_forward_power = Arc::clone(&tx_forward_power);
    let receiver_tx_reverse_power = Arc::clone(&tx_reverse_power);
    let receiver_adc0_overload = Arc::clone(&adc0_overload);
    let receiver_adc1_overload = Arc::clone(&adc1_overload);
    let receiver_cw_ptt_active = Arc::clone(&cw_ptt_active);
    let receiver_cw_paddle_contacts = Arc::clone(&cw_paddle_contacts);
    let receiver_ps_rx_feedback_iq = Arc::clone(&ps_rx_feedback_iq);
    let receiver_ps_tx_feedback_iq = Arc::clone(&ps_tx_feedback_iq);
    let receiver_radio_mic_audio = Arc::clone(&radio_mic_audio);
    // Live -- see RadioSession::diversity_enabled's doc comment.
    let receiver_diversity_enabled = Arc::clone(&diversity_enabled);
    let receiver_diversity_main_raw_iq = Arc::clone(&diversity_main_raw_iq);
    let receiver_hl2_io_board = Arc::clone(&hl2_io_board);
    let lost_packets = Arc::new(AtomicU64::new(0));
    let receiver_lost_packets = Arc::clone(&lost_packets);
    let receiver_received_packets = Arc::clone(&received_packets);
    let receiver_thread = thread::spawn(move || {
        receiver_loop(
            receiver_socket,
            receiver_buffers,
            receiver_active_receiver_count,
            receiver_sample_rate,
            receiver_tx_forward_power,
            receiver_tx_reverse_power,
            receiver_adc0_overload,
            receiver_cw_ptt_active,
            receiver_cw_paddle_contacts,
            receiver_adc1_overload,
            ps_wire_total,
            ps_feedback_indices,
            receiver_ps_rx_feedback_iq,
            receiver_ps_tx_feedback_iq,
            receiver_radio_mic_audio,
            receiver_diversity_enabled,
            receiver_diversity_main_raw_iq,
            receiver_hl2_io_board,
            receiver_lost_packets,
            receiver_received_packets,
            receiver_stop,
        );
    });

    // See RadioSession::mute_local_audio_for_tci's doc comment -- only
    // ever read/written from main.rs's UI thread and spectrum.rs's
    // background loop, no sender/receiver thread here needs it.
    let mute_local_audio_for_tci = Arc::new(AtomicBool::new(false));

    Ok(RadioSession {
        iq_buffers,
        frequency_hz,
        tx_frequency_hz,
        rx_frequency_hz,
        rx_rf_offset_hz: Arc::default(),
        vfo_b: Arc::default(),
        hl2_io_board,
        requested_frequency_hz,
        sample_rate,
        adc,
        rx_antenna,
        tx_antenna,
        disable_pa,
        tune_active,
        oc_rx,
        oc_tx,
        rx_attenuation,
        ps_tx_attenuation,
        extra_frequencies_hz,
        extra_sample_rates_hz,
        extra_adcs,
        active_receiver_count,
        ps_rx_feedback_iq,
        ps_tx_feedback_iq,
        mox,
        tx_end,
        tx_tail_delay_ms,
        mox_tail_generation,
        mute_local_audio_for_tci,
        rit_enabled,
        rit_offset_hz,
        xit_enabled,
        xit_offset_hz,
        tx_iq,
        tci_tx_audio,
        tci_tx_gain,
        rx_audio_to_radio,
        send_rx_audio_to_radio,
        radio_audio_mix: Arc::default(),
        hl2_ak4951_codec,
        new_pa_board,
        filter_board,
        charly25_preamp1,
        charly25_preamp2,
        radio_mic_audio,
        tx_audio_source,
        tci_wants_mic,
        mic_ptt_enabled,
        mic_bias_enabled,
        mic_ptt_on_tip,
        diversity_enabled,
        diversity_gain_db,
        diversity_phase_deg,
        diversity_main_raw_iq,
        puresignal_enabled,
        tx_power_watts,
        cw_keyer,
        cw_mode_active,
        pa_gain_db,
        tx_forward_power,
        tx_reverse_power,
        adc0_overload,
        adc1_overload,
        cw_ptt_active,
        cw_paddle_contacts,
        tx_fifo_underrun,
        tx_fifo_overrun,
        lost_packets,
        received_packets,
        stop_flag,
        sender_thread: Some(sender_thread),
        receiver_thread: Some(receiver_thread),
        tx_iq_thread: None, // P1 streams TX audio through sender_thread itself
        rx_audio_thread: None, // P1 streams RX audio through sender_thread itself
        diversity_combiner_thread: None, // set by RadioSession::start right after this returns, if diversity_enabled
        diversity_combiner_stop: None,
        protocol: 1,
        radio_ip: device.address.ip(),
        stop_socket,
        is_ozy: false,
        saturn: None,
        powered,
        ozy_versions: None,
        ozy_atlas: None,
        ozy_i2c_thread: None,
        is_rx888: false,
        usb_control_thread: None,
        rtlsdr_mac: None,
        rtlsdr_controls: None,
        mirisdr_mac: None,
        pluto_addr: None,
        pluto_scan: None,
        pluto_tx_stop: None,
        dongle_rate: None,
    })
}

/// Ozy/Mercury/Penny over USB -- Protocol 1 framing (see ozy.rs's
/// module doc comment), but over raw USB bulk transfers instead of
/// UDP. Mirrors start_protocol1's overall shape (same RadioSession
/// field construction, same thread-spawn pattern) but is deliberately
/// SMALLER in scope: classic Ozy hardware has no PureSignal feedback
/// ADC wiring (already reflected in ps_feedback_config returning None
/// for Boards::Ozy) and, in the common single/dual-Mercury
/// configurations this was built against, no independent second ADC
/// for Diversity either -- so ozy_sender_loop/ozy_receiver_loop always
/// pass `false`/`None` for diversity/PureSignal to p1_build_packet/
/// parse_iq_stream, regardless of what `diversity_enabled`/
/// `puresignal_enabled` are live-set to. Those Arcs are still stored on
/// the returned RadioSession (every other part of the app reads them
/// unconditionally) so nothing crashes if a user flips one of those
/// toggles during an Ozy session -- it just has no effect, same as
/// this board reporting no PureSignal support already does today.
///
/// UNTESTED end-to-end: this development environment has no USB access
/// at all. Every constant/sequence in ozy.rs is ported from piHPSDR's
/// working ozyio.c, and the packet CONTENT construction below reuses
/// p1_build_packet/parse_iq_stream completely unchanged from the
/// proven UDP path -- but the USB transport plumbing itself (this
/// function and the three loops below) has only ever been
/// `cargo build`'d, never run against a real Ozy. See README's Ozy USB
/// section for the suggested first-bringup checklist.
#[allow(clippy::too_many_arguments)]
fn start_protocol1_ozy_usb(
    device: &Device,
    settings: RadioSettings,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    rx_frequency_hz: Arc<AtomicU64>,
    requested_frequency_hz: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    // See RadioSession::hl2_ak4951_codec's doc comment.
    hl2_ak4951_codec: Arc<AtomicBool>,
    // See RadioSession::new_pa_board's doc comment.
    new_pa_board: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named params' doc comments --
    // only meaningful on P1 (start_protocol1), stored/threaded through
    // unused elsewhere so RadioSession's own field is always populated
    // regardless of board/protocol.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See RadioSession::tx_tail_delay_ms/mox_tail_generation's doc
    // comments -- consumed entirely by RadioSession::set_mox, nothing
    // here needs to read them, just store them into the session.
    tx_tail_delay_ms: Arc<AtomicU32>,
    mox_tail_generation: Arc<AtomicU32>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    tci_wants_mic: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    diversity_enabled: Arc<AtomicBool>,
    diversity_gain_db: Arc<AtomicU32>,
    diversity_phase_deg: Arc<AtomicU32>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    puresignal_enabled: Arc<AtomicBool>,
) -> io::Result<RadioSession> {
    // An explicit choice (Discover window's "Ozy USB setup" section)
    // always wins; otherwise fall back to hpsdr-rs's own bundled copies
    // (see ozy::bundled_path's doc comment -- sourced from the user's
    // own piHPSDR repo, same GPL license, not a third-party blob). Only
    // errors if NEITHER is available, which on a `.deb` install (or a
    // `cargo run` from a source checkout) shouldn't normally happen. If
    // this error is showing, go back to Discover and expand "Ozy USB
    // setup" to point at a firmware/FPGA file manually.
    let hex_path = settings
        .ozy_firmware_path
        .map(std::path::PathBuf::from)
        .or_else(crate::ozy::default_firmware_path)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Ozy firmware (.hex) not found -- go back to the Discover window's \"Ozy USB setup\" section",
            )
        })?;
    let rbf_path = settings
        .ozy_fpga_path
        .map(std::path::PathBuf::from)
        .or_else(crate::ozy::default_fpga_path)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Ozy FPGA (.rbf) not found -- go back to the Discover window's \"Ozy USB setup\" section",
            )
        })?;
    let (ozy_device, rx_endpoint, tx_endpoint, ozy_versions) = crate::ozy::initialise(&hex_path, &rbf_path)?;
    let has_penny = ozy_versions.penny.is_some();
    let ozy_atlas = Arc::new(OzyAtlas {
        // Automatic: Penny if there is one, otherwise nothing would clock
        // the bus unless Mercury does.
        clock_122_88: AtomicU8::new(settings.ozy_clock_122_88.unwrap_or(if has_penny {
            OZY_122_88_PENELOPE
        } else {
            OZY_122_88_MERCURY
        })),
        clock_10mhz: AtomicU8::new(settings.ozy_clock_10mhz),
        has_penny,
    });

    let stop_flag = Arc::new(AtomicBool::new(false));
    // Ozy's historical 2-receiver cap (see discover_ozy_usb's own doc
    // comment in discovery.rs) -- ignores real_receivers/PureSignal's
    // board-table cap entirely, unlike start_protocol1.
    let real_receivers: u32 = (settings.receivers as u32).max(1).min(2);
    let iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>> =
        (0..real_receivers).map(|_| Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY)))).collect();
    let extra_count = real_receivers.saturating_sub(1) as usize;
    let extra_frequencies_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.frequency_hz))).collect();
    let extra_sample_rates_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.sample_rate))).collect();
    let extra_adcs: Vec<Arc<AtomicU32>> = (0..extra_count).map(|_| Arc::new(AtomicU32::new(0))).collect();
    let active_receiver_count = Arc::new(AtomicU32::new(1));
    // See RadioSession::disable_pa/oc_rx/oc_tx's doc comments -- same
    // inert-until-set-by-main.rs defaults start_protocol1 uses.
    let disable_pa = Arc::new(AtomicBool::new(false));
    let tune_active = Arc::new(AtomicBool::new(false));
    let oc_rx = Arc::new(AtomicU8::new(0));
    let oc_tx = Arc::new(AtomicU8::new(0));
    let rit_enabled = Arc::new(AtomicBool::new(settings.rit_enabled));
    let rit_offset_hz = Arc::new(AtomicI32::new(settings.rit_offset_hz));
    let xit_enabled = Arc::new(AtomicBool::new(settings.xit_enabled));
    let xit_offset_hz = Arc::new(AtomicI32::new(settings.xit_offset_hz));

    let sender_stop = Arc::clone(&stop_flag);
    let sender_frequency = Arc::clone(&frequency_hz);
    let sender_tx_frequency = Arc::clone(&tx_frequency_hz);
    let sender_sample_rate = Arc::clone(&sample_rate);
    let sender_mox = Arc::clone(&mox);
    let sender_tx_iq = Arc::clone(&tx_iq);
    let sender_rx_antenna = Arc::clone(&rx_antenna);
    let sender_tx_antenna = Arc::clone(&tx_antenna);
    let sender_active_receiver_count = Arc::clone(&active_receiver_count);
    let sender_extra_frequencies_hz = extra_frequencies_hz.clone();
    let sender_tx_power_watts = Arc::clone(&tx_power_watts);
    let sender_cw_keyer = Arc::clone(&cw_keyer);
    let sender_cw_mode_active = Arc::clone(&cw_mode_active);
    let sender_pa_gain_db = Arc::clone(&pa_gain_db);
    let sender_rx_attenuation = Arc::clone(&rx_attenuation);
    let sender_ps_tx_attenuation = Arc::clone(&ps_tx_attenuation);
    let sender_disable_pa = Arc::clone(&disable_pa);
    let sender_oc_rx = Arc::clone(&oc_rx);
    let sender_oc_tx = Arc::clone(&oc_tx);
    let sender_num_adcs = device.adcs;
    let sender_rx_audio_to_radio = Arc::clone(&rx_audio_to_radio);
    let sender_send_rx_audio_to_radio = Arc::clone(&send_rx_audio_to_radio);
    let sender_mic_ptt_enabled = Arc::clone(&mic_ptt_enabled);
    let sender_mic_bias_enabled = Arc::clone(&mic_bias_enabled);
    let sender_mic_ptt_on_tip = Arc::clone(&mic_ptt_on_tip);
    let sender_adc = Arc::clone(&adc);
    let sender_extra_adcs = extra_adcs.clone();
    let sender_ozy_atlas = Arc::clone(&ozy_atlas);
    let sender_thread = thread::spawn(move || {
        ozy_sender_loop(
            tx_endpoint,
            sender_frequency,
            sender_tx_frequency,
            sender_sample_rate,
            sender_mox,
            sender_tx_iq,
            sender_active_receiver_count,
            sender_extra_frequencies_hz,
            sender_rx_antenna,
            sender_tx_antenna,
            sender_tx_power_watts,
            sender_cw_keyer,
            sender_cw_mode_active,
            sender_pa_gain_db,
            sender_rx_attenuation,
            sender_ps_tx_attenuation,
            sender_disable_pa,
            sender_oc_rx,
            sender_oc_tx,
            sender_num_adcs,
            sender_adc,
            sender_extra_adcs,
            sender_rx_audio_to_radio,
            sender_send_rx_audio_to_radio,
            sender_mic_ptt_enabled,
            sender_mic_bias_enabled,
            sender_mic_ptt_on_tip,
            sender_ozy_atlas,
            sender_stop,
        );
    });

    let receiver_stop = Arc::clone(&stop_flag);
    let receiver_buffers = iq_buffers.clone();
    let receiver_sample_rate = Arc::clone(&sample_rate);
    let receiver_active_receiver_count = Arc::clone(&active_receiver_count);
    let receiver_tx_forward_power = Arc::clone(&tx_forward_power);
    let receiver_tx_reverse_power = Arc::clone(&tx_reverse_power);
    let receiver_adc0_overload = Arc::clone(&adc0_overload);
    let receiver_adc1_overload = Arc::clone(&adc1_overload);
    let receiver_cw_ptt_active = Arc::clone(&cw_ptt_active);
    let receiver_cw_paddle_contacts = Arc::clone(&cw_paddle_contacts);
    let receiver_radio_mic_audio = Arc::clone(&radio_mic_audio);
    let receiver_thread = thread::spawn(move || {
        ozy_receiver_loop(
            rx_endpoint,
            receiver_buffers,
            receiver_active_receiver_count,
            receiver_sample_rate,
            receiver_tx_forward_power,
            receiver_tx_reverse_power,
            receiver_adc0_overload,
            receiver_cw_ptt_active,
            receiver_cw_paddle_contacts,
            receiver_adc1_overload,
            receiver_radio_mic_audio,
            receiver_stop,
        );
    });

    let i2c_stop = Arc::clone(&stop_flag);
    let i2c_tx_forward_power = Arc::clone(&tx_forward_power);
    let i2c_tx_reverse_power = Arc::clone(&tx_reverse_power);
    let i2c_adc1_overload = Arc::clone(&adc1_overload);
    let i2c_has_penny = ozy_versions.penny.is_some();
    let i2c_has_mercury2 = ozy_versions.mercury[1].is_some();
    let i2c_thread = thread::spawn(move || {
        ozy_i2c_loop(
            ozy_device,
            i2c_has_penny,
            i2c_has_mercury2,
            i2c_tx_forward_power,
            i2c_tx_reverse_power,
            i2c_adc1_overload,
            i2c_stop,
        );
    });

    // See RadioSession::mute_local_audio_for_tci's doc comment -- only
    // ever read/written from main.rs's UI thread and spectrum.rs's
    // background loop, no sender/receiver thread here needs it.
    let mute_local_audio_for_tci = Arc::new(AtomicBool::new(false));

    // See RadioSession::lost_packets: nothing counts them over USB.
    let lost_packets = Arc::new(AtomicU64::new(0));
    let received_packets = Arc::new(AtomicU64::new(0));
    Ok(RadioSession {
        iq_buffers,
        frequency_hz,
        tx_frequency_hz,
        rx_frequency_hz,
        rx_rf_offset_hz: Arc::default(),
        vfo_b: Arc::default(),
        hl2_io_board: Arc::default(),
        requested_frequency_hz,
        sample_rate,
        adc,
        rx_antenna,
        tx_antenna,
        disable_pa,
        tune_active,
        oc_rx,
        oc_tx,
        rx_attenuation,
        ps_tx_attenuation,
        extra_frequencies_hz,
        extra_sample_rates_hz,
        extra_adcs,
        active_receiver_count,
        ps_rx_feedback_iq,
        ps_tx_feedback_iq,
        mox,
        tx_end: TxEnd::default(),
        tx_tail_delay_ms,
        mox_tail_generation,
        mute_local_audio_for_tci,
        rit_enabled,
        rit_offset_hz,
        xit_enabled,
        xit_offset_hz,
        tx_iq,
        tci_tx_audio,
        tci_tx_gain,
        rx_audio_to_radio,
        send_rx_audio_to_radio,
        radio_audio_mix: Arc::default(),
        hl2_ak4951_codec,
        new_pa_board,
        filter_board,
        charly25_preamp1,
        charly25_preamp2,
        radio_mic_audio,
        tx_audio_source,
        tci_wants_mic,
        mic_ptt_enabled,
        mic_bias_enabled,
        mic_ptt_on_tip,
        diversity_enabled,
        diversity_gain_db,
        diversity_phase_deg,
        diversity_main_raw_iq,
        puresignal_enabled,
        tx_power_watts,
        cw_keyer,
        cw_mode_active,
        pa_gain_db,
        tx_forward_power,
        tx_reverse_power,
        adc0_overload,
        adc1_overload,
        cw_ptt_active,
        cw_paddle_contacts,
        tx_fifo_underrun,
        tx_fifo_overrun,
        lost_packets,
        received_packets,
        stop_flag,
        sender_thread: Some(sender_thread),
        receiver_thread: Some(receiver_thread),
        tx_iq_thread: None,
        rx_audio_thread: None,
        diversity_combiner_thread: None,
        diversity_combiner_stop: None,
        protocol: 1,
        radio_ip: device.address.ip(),
        stop_socket: UdpSocket::bind(("0.0.0.0", 0))?,
        is_ozy: true,
        saturn: None,
        powered: Arc::new(AtomicBool::new(true)),
        ozy_versions: Some(ozy_versions),
        ozy_atlas: Some(ozy_atlas),
        ozy_i2c_thread: Some(i2c_thread),
        is_rx888: false,
        usb_control_thread: None,
        rtlsdr_mac: None,
        rtlsdr_controls: None,
        mirisdr_mac: None,
        pluto_addr: None,
        pluto_scan: None,
        pluto_tx_stop: None,
        dongle_rate: None,
    })
}

/// RX-888 Mk2 over USB -- see rx888.rs's module doc comment for the
/// hardware/protocol grounding. Structurally mirrors
/// start_protocol1_ozy_usb's shape (same giant RadioSession field
/// construction, same "store every Arc on the returned session even
/// when this board's own loops never touch it" pattern -- diversity/
/// PureSignal/TX/CW/antenna/etc. all land in that "stored but inert"
/// bucket here, since this is receive-only, single-receiver, direct-
/// sampling-only hardware with no wire protocol of its own to carry any
/// of it), but is MUCH smaller: there is no sender thread at all (no
/// TX, no C&C packets -- `mox` being set true simply has no effect,
/// same as flipping a toggle Ozy doesn't wire up already does nothing
/// today), and the receiver side is this project's own from-scratch
/// NCO+CIC DDC (rx888::Ddc) rather than a P1/P2 frame parser.
///
/// `settings.sample_rate` is expected to already be
/// rx888::OUTPUT_SAMPLE_RATE_HZ by the time this is called (see
/// connect_to_device's own override in main.rs) -- this function
/// doesn't re-derive it, just stores whatever was passed through, same
/// as every other start_protocol*/start_*_usb function does.
///
/// UNTESTED end-to-end -- see rx888.rs's own doc comment.
#[allow(clippy::too_many_arguments)]
fn start_rx888_usb(
    device: &Device,
    settings: RadioSettings,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    rx_frequency_hz: Arc<AtomicU64>,
    requested_frequency_hz: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    hl2_ak4951_codec: Arc<AtomicBool>,
    new_pa_board: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named params' doc comments --
    // only meaningful on P1 (start_protocol1), stored/threaded through
    // unused elsewhere so RadioSession's own field is always populated
    // regardless of board/protocol.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See RadioSession::tx_tail_delay_ms/mox_tail_generation's doc
    // comments -- consumed entirely by RadioSession::set_mox, nothing
    // here needs to read them, just store them into the session.
    tx_tail_delay_ms: Arc<AtomicU32>,
    mox_tail_generation: Arc<AtomicU32>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    tci_wants_mic: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    diversity_enabled: Arc<AtomicBool>,
    diversity_gain_db: Arc<AtomicU32>,
    diversity_phase_deg: Arc<AtomicU32>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    puresignal_enabled: Arc<AtomicBool>,
) -> io::Result<RadioSession> {
    let firmware_path = settings
        .rx888_firmware_path
        .map(std::path::PathBuf::from)
        .or_else(rx888::default_firmware_path)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "RX-888 firmware (.img) not set -- go back to the Discover window's \"RX-888 USB setup\" section",
            )
        })?;
    // Honors a saved/requested output rate if it's one of
    // ddc_params_for_output_rate's supported presets, else falls back
    // to this module's original, most-tested default (96000) -- e.g. a
    // fresh connect with no prior RX-888 session, or a stale rate
    // carried over from some other board's config. `sample_rate` is
    // corrected to whatever was actually resolved below so the UI's own
    // Sample Rate buttons (main.rs) show the real, achieved rate from
    // the very first frame rather than momentarily showing a stale
    // request.
    let (adc_rate_hz, decimation) = rx888::ddc_params_for_output_rate(sample_rate.load(Ordering::Relaxed))
        .unwrap_or((rx888::DEFAULT_SAMPLE_RATE_HZ, rx888::CIC_DECIMATION));
    sample_rate.store(adc_rate_hz / decimation, Ordering::Relaxed);
    let (rx888_device, rx_endpoint) =
        rx888::initialise(&firmware_path, rx_attenuation.load(Ordering::Relaxed), adc_rate_hz)?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    // ADDED (2026-09-20, real request: "can we have more than 1 DDC for
    // the RX888") -- up to `device.supported_receivers` (discover_rx888_usb's
    // own synthetic Device reports 8, raised from an initial cap of 3 --
    // see that field's own doc comment) independent NCO+CIC DDCs over
    // the SAME raw ADC stream, exactly mirroring start_protocol1's own
    // real_receivers/iq_buffers/extra_frequencies_hz sizing pattern
    // (see that function's own comments for the general shape -- PS/
    // diversity reservations don't apply here, this board has neither).
    // Unlike a real P1/P2 radio, there's no hardware wire-capacity
    // negotiation needed at all for this -- the RX-888 already delivers
    // the entire wideband capture regardless of how many receivers are
    // active; each additional one is purely a software cost (another
    // NCO+CIC pipeline run over the same samples, on its own worker
    // thread -- see rx888_receiver_loop's own doc comment for why this
    // runs each DDC in parallel rather than sequentially on one thread,
    // which is what makes a cap this high practical at all on a
    // real-hardware report of ample per-core headroom with 3 active),
    // not a new USB/protocol concern.
    let real_receivers = settings.receivers.max(1);
    let iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>> =
        (0..real_receivers).map(|_| Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY)))).collect();
    let extra_count = real_receivers.saturating_sub(1) as usize;
    // Sample rate is tracked per-extra-receiver for struct-shape parity
    // with P2/start_protocol1, but every RX-888 DDC (main and extra)
    // always shares the SAME ADC clock/decimation -- main.rs's
    // change_sample_rate keeps every extra receiver's own WDSP channel
    // in sync with the primary's rate via the exact same P1-shared-clock
    // code path start_protocol1 already relies on (this board's
    // `protocol` field is the same dummy value 1 -- see Boards::Rx888's
    // doc comment), which is exactly correct here too: restart_rx888_at_rate
    // rebuilds every active Ddc at the new decimation together, so there
    // never IS an independent per-extra-receiver rate to expose.
    let extra_frequencies_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.frequency_hz))).collect();
    let extra_sample_rates_hz: Vec<Arc<AtomicU32>> =
        (0..extra_count).map(|_| Arc::new(AtomicU32::new(settings.sample_rate))).collect();
    let extra_adcs: Vec<Arc<AtomicU32>> = (0..extra_count).map(|_| Arc::new(AtomicU32::new(0))).collect();
    let active_receiver_count = Arc::new(AtomicU32::new(1));
    let disable_pa = Arc::new(AtomicBool::new(false));
    let tune_active = Arc::new(AtomicBool::new(false));
    let oc_rx = Arc::new(AtomicU8::new(0));
    let oc_tx = Arc::new(AtomicU8::new(0));
    let rit_enabled = Arc::new(AtomicBool::new(settings.rit_enabled));
    let rit_offset_hz = Arc::new(AtomicI32::new(settings.rit_offset_hz));
    let xit_enabled = Arc::new(AtomicBool::new(settings.xit_enabled));
    let xit_offset_hz = Arc::new(AtomicI32::new(settings.xit_offset_hz));

    let receiver_stop = Arc::clone(&stop_flag);
    let receiver_buffers = iq_buffers.clone();
    let receiver_frequency_hz = Arc::clone(&frequency_hz);
    let receiver_extra_frequencies_hz = extra_frequencies_hz.clone();
    let receiver_active_receiver_count = Arc::clone(&active_receiver_count);
    let receiver_thread = thread::spawn(move || {
        rx888_receiver_loop(
            rx_endpoint,
            receiver_buffers,
            receiver_frequency_hz,
            receiver_extra_frequencies_hz,
            receiver_active_receiver_count,
            receiver_stop,
            adc_rate_hz,
            decimation,
        );
    });

    let control_stop = Arc::clone(&stop_flag);
    let control_rx_attenuation = Arc::clone(&rx_attenuation);
    let control_thread = thread::spawn(move || {
        rx888_control_loop(rx888_device, control_rx_attenuation, control_stop);
    });

    let mute_local_audio_for_tci = Arc::new(AtomicBool::new(false));

    // See RadioSession::lost_packets: nothing counts them over USB.
    let lost_packets = Arc::new(AtomicU64::new(0));
    let received_packets = Arc::new(AtomicU64::new(0));
    Ok(RadioSession {
        iq_buffers,
        frequency_hz,
        tx_frequency_hz,
        rx_frequency_hz,
        rx_rf_offset_hz: Arc::default(),
        vfo_b: Arc::default(),
        hl2_io_board: Arc::default(),
        requested_frequency_hz,
        sample_rate,
        adc,
        rx_antenna,
        tx_antenna,
        disable_pa,
        tune_active,
        oc_rx,
        oc_tx,
        rx_attenuation,
        ps_tx_attenuation,
        extra_frequencies_hz,
        extra_sample_rates_hz,
        extra_adcs,
        active_receiver_count,
        ps_rx_feedback_iq,
        ps_tx_feedback_iq,
        mox,
        tx_end: TxEnd::default(),
        tx_tail_delay_ms,
        mox_tail_generation,
        mute_local_audio_for_tci,
        rit_enabled,
        rit_offset_hz,
        xit_enabled,
        xit_offset_hz,
        tx_iq,
        tci_tx_audio,
        tci_tx_gain,
        rx_audio_to_radio,
        send_rx_audio_to_radio,
        radio_audio_mix: Arc::default(),
        hl2_ak4951_codec,
        new_pa_board,
        filter_board,
        charly25_preamp1,
        charly25_preamp2,
        radio_mic_audio,
        tx_audio_source,
        tci_wants_mic,
        mic_ptt_enabled,
        mic_bias_enabled,
        mic_ptt_on_tip,
        diversity_enabled,
        diversity_gain_db,
        diversity_phase_deg,
        diversity_main_raw_iq,
        puresignal_enabled,
        tx_power_watts,
        cw_keyer,
        cw_mode_active,
        pa_gain_db,
        tx_forward_power,
        tx_reverse_power,
        adc0_overload,
        adc1_overload,
        cw_ptt_active,
        cw_paddle_contacts,
        tx_fifo_underrun,
        tx_fifo_overrun,
        lost_packets,
        received_packets,
        stop_flag,
        sender_thread: None,
        receiver_thread: Some(receiver_thread),
        tx_iq_thread: None,
        rx_audio_thread: None,
        diversity_combiner_thread: None,
        diversity_combiner_stop: None,
        protocol: 1,
        radio_ip: device.address.ip(),
        stop_socket: UdpSocket::bind(("0.0.0.0", 0))?,
        is_ozy: false,
        saturn: None,
        powered: Arc::new(AtomicBool::new(true)),
        ozy_versions: None,
        ozy_atlas: None,
        ozy_i2c_thread: None,
        is_rx888: true,
        usb_control_thread: Some(control_thread),
        rtlsdr_mac: None,
        rtlsdr_controls: None,
        mirisdr_mac: None,
        pluto_addr: None,
        pluto_scan: None,
        pluto_tx_stop: None,
        dongle_rate: None,
    })
}

/// RTL-SDR / MSi2500 counterpart of start_rx888_usb -- same
/// receive-only, no-sender-thread shape. See rtlsdr.rs's and
/// mirisdr.rs's module doc comments. The two dongles differ only in
/// which driver's threads get spawned (and the RTL-SDR's extra
/// Controls); everything else about the session is identical.
#[allow(clippy::too_many_arguments)]
fn start_usb_dongle(
    device: &Device,
    settings: RadioSettings,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    rx_frequency_hz: Arc<AtomicU64>,
    requested_frequency_hz: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    hl2_ak4951_codec: Arc<AtomicBool>,
    new_pa_board: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named params' doc comments --
    // only meaningful on P1 (start_protocol1), stored/threaded through
    // unused elsewhere so RadioSession's own field is always populated
    // regardless of board/protocol.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See RadioSession::tx_tail_delay_ms/mox_tail_generation's doc
    // comments -- consumed entirely by RadioSession::set_mox, nothing
    // here needs to read them, just store them into the session.
    tx_tail_delay_ms: Arc<AtomicU32>,
    mox_tail_generation: Arc<AtomicU32>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    tci_wants_mic: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    diversity_enabled: Arc<AtomicBool>,
    diversity_gain_db: Arc<AtomicU32>,
    diversity_phase_deg: Arc<AtomicU32>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    puresignal_enabled: Arc<AtomicBool>,
) -> io::Result<RadioSession> {
    // A saved rate only sticks if it's one rtlsdr.rs can decimate to
    // exactly (see rtlsdr::decimation_for_output_rate); main.rs's
    // connect_to_device already does the same check, this is the backstop.
    let is_mirisdr = device.board == Boards::MsiSdr;
    let is_pluto = device.board == Boards::Pluto;
    let input_rate = if is_mirisdr {
        mirisdr::sample_rate_hz(settings.mirisdr_wide)
    } else if is_pluto {
        pluto::sample_rate_hz(settings.mirisdr_wide, settings.pluto_direct)
    } else {
        rtlsdr::DONGLE_RATE_HZ
    };
    let output_rate = sample_rate.load(Ordering::Relaxed);
    let output_rate =
        if rtlsdr::decimation_for_output_rate(input_rate, output_rate).is_some() { output_rate } else { rtlsdr::DEFAULT_OUTPUT_RATE_HZ };
    sample_rate.store(output_rate, Ordering::Relaxed);

    let controls = (!is_mirisdr && !is_pluto).then(|| {
        Arc::new(rtlsdr::Controls {
            direct_sampling: AtomicU8::new(settings.rtlsdr_direct_sampling),
            blog_v4: AtomicBool::new(false),
            tuner_agc: AtomicBool::new(settings.rtlsdr_tuner_agc),
        })
    });

    // Receive-only, single receiver -- see discover_rtlsdr_usb's
    // supported_receivers. The extra_* vectors stay empty; they exist
    // only for RadioSession's struct shape.
    let iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>> =
        vec![Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY)))];
    let extra_frequencies_hz: Vec<Arc<AtomicU32>> = Vec::new();
    let extra_sample_rates_hz: Vec<Arc<AtomicU32>> = Vec::new();
    let extra_adcs: Vec<Arc<AtomicU32>> = Vec::new();
    let active_receiver_count = Arc::new(AtomicU32::new(1));
    let disable_pa = Arc::new(AtomicBool::new(false));
    let tune_active = Arc::new(AtomicBool::new(false));
    let oc_rx = Arc::new(AtomicU8::new(0));
    let oc_tx = Arc::new(AtomicU8::new(0));
    let rit_enabled = Arc::new(AtomicBool::new(settings.rit_enabled));
    let rit_offset_hz = Arc::new(AtomicI32::new(settings.rit_offset_hz));
    let xit_enabled = Arc::new(AtomicBool::new(settings.xit_enabled));
    let xit_offset_hz = Arc::new(AtomicI32::new(settings.xit_offset_hz));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let dongle_rate = DongleRate::new(input_rate, input_rate / output_rate);
    let pluto_scan = is_pluto.then(|| Arc::new(transponder::Scan::default()));
    let (receiver_thread, control_thread) = match &controls {
        Some(controls) => {
            spawn_rtlsdr_threads(device.mac, &iq_buffers[0], &frequency_hz, &rx_attenuation, controls, &stop_flag, &dongle_rate)?
        }
        None if is_pluto => spawn_pluto_threads(
            device.address,
            &iq_buffers[0],
            &frequency_hz,
            &rx_attenuation,
            &stop_flag,
            &dongle_rate,
            pluto_scan.as_ref().unwrap(),
        )?,
        None => spawn_mirisdr_threads(device.mac, &iq_buffers[0], &frequency_hz, &rx_attenuation, &stop_flag, &dongle_rate)?,
    };

    // Pluto: the transmit thread (see pluto_tx_loop), idle until MOX. Its
    // own stop flag, as `stop_flag` is replaced if the receiver is ever
    // reopened (see restart_dongle_at_rate).
    let pluto_tx_stop = is_pluto.then(|| Arc::new(AtomicBool::new(false)));
    let pluto_tx = pluto_tx_stop.as_ref().map(|stop| {
        let (addr, mox, tx_iq, freq, power, rate, scan, stop) = (
            device.address,
            Arc::clone(&mox),
            Arc::clone(&tx_iq),
            Arc::clone(&tx_frequency_hz),
            Arc::clone(&tx_power_watts),
            Arc::clone(&dongle_rate),
            Arc::clone(pluto_scan.as_ref().unwrap()),
            Arc::clone(stop),
        );
        thread::spawn(move || pluto_tx_loop(addr, mox, tx_iq, freq, power, rate, scan, stop))
    });

    let mute_local_audio_for_tci = Arc::new(AtomicBool::new(false));

    // See RadioSession::lost_packets: nothing counts them over USB.
    let lost_packets = Arc::new(AtomicU64::new(0));
    let received_packets = Arc::new(AtomicU64::new(0));
    Ok(RadioSession {
        iq_buffers,
        frequency_hz,
        tx_frequency_hz,
        rx_frequency_hz,
        rx_rf_offset_hz: Arc::default(),
        vfo_b: Arc::default(),
        hl2_io_board: Arc::default(),
        requested_frequency_hz,
        sample_rate,
        adc,
        rx_antenna,
        tx_antenna,
        disable_pa,
        tune_active,
        oc_rx,
        oc_tx,
        rx_attenuation,
        ps_tx_attenuation,
        extra_frequencies_hz,
        extra_sample_rates_hz,
        extra_adcs,
        active_receiver_count,
        ps_rx_feedback_iq,
        ps_tx_feedback_iq,
        mox,
        tx_end: TxEnd::default(),
        tx_tail_delay_ms,
        mox_tail_generation,
        mute_local_audio_for_tci,
        rit_enabled,
        rit_offset_hz,
        xit_enabled,
        xit_offset_hz,
        tx_iq,
        tci_tx_audio,
        tci_tx_gain,
        rx_audio_to_radio,
        send_rx_audio_to_radio,
        radio_audio_mix: Arc::default(),
        hl2_ak4951_codec,
        new_pa_board,
        filter_board,
        charly25_preamp1,
        charly25_preamp2,
        radio_mic_audio,
        tx_audio_source,
        tci_wants_mic,
        mic_ptt_enabled,
        mic_bias_enabled,
        mic_ptt_on_tip,
        diversity_enabled,
        diversity_gain_db,
        diversity_phase_deg,
        diversity_main_raw_iq,
        puresignal_enabled,
        tx_power_watts,
        cw_keyer,
        cw_mode_active,
        pa_gain_db,
        tx_forward_power,
        tx_reverse_power,
        adc0_overload,
        adc1_overload,
        cw_ptt_active,
        cw_paddle_contacts,
        tx_fifo_underrun,
        tx_fifo_overrun,
        lost_packets,
        received_packets,
        stop_flag,
        sender_thread: None,
        receiver_thread: Some(receiver_thread),
        tx_iq_thread: pluto_tx,
        pluto_tx_stop,
        rx_audio_thread: None,
        diversity_combiner_thread: None,
        diversity_combiner_stop: None,
        protocol: 1,
        radio_ip: device.address.ip(),
        stop_socket: UdpSocket::bind(("0.0.0.0", 0))?,
        is_ozy: false,
        saturn: None,
        powered: Arc::new(AtomicBool::new(true)),
        ozy_versions: None,
        ozy_atlas: None,
        ozy_i2c_thread: None,
        is_rx888: false,
        usb_control_thread: Some(control_thread),
        rtlsdr_mac: (!is_mirisdr && !is_pluto).then_some(device.mac),
        rtlsdr_controls: controls,
        mirisdr_mac: is_mirisdr.then_some(device.mac),
        pluto_addr: is_pluto.then_some(device.address),
        pluto_scan,
        dongle_rate: Some(dongle_rate),
    })
}

/// RTL-SDR / MSi2500: the software decimation the receiver thread
/// applies, shared with the control thread (the tuning offset depends on
/// it). The dongle itself always streams at `input_rate_hz`
/// (rtlsdr::DONGLE_RATE_HZ, or the MSI.SDR's wide rate), so a
/// sample rate change only rewrites `decimation` -- the stick stays open
/// and streaming. REAL REPORT (2026-10-19, MSI.SDR on Windows): closing
/// and reopening the stick for a rate change left its stream endpoint
/// failing ("endpoint stalled") until it was replugged; Linux's
/// reset-on-open hid it, WinUSB can't reset a device, and neither an
/// alt-setting round trip nor stopping the stick after the reads were
/// cancelled helped. Every rate started fine from a fresh plug.
struct DongleRate {
    /// The rate the dongle streams at -- fixed for the session.
    input_rate_hz: u32,
    decimation: AtomicU32,
    /// Set by stop_usb_sdr_threads while main.rs rebuilds the WDSP
    /// channel: the receiver keeps reading the USB stream (so nothing
    /// backs up in the stick) but drops the samples.
    paused: AtomicBool,
    /// See WidebandTap -- lives here because both threads already share
    /// this, and survives a receiver reopen like the rate does.
    tap: Arc<WidebandTap>,
}

impl DongleRate {
    fn new(input_rate_hz: u32, decimation: u32) -> Arc<Self> {
        Arc::new(Self {
            input_rate_hz,
            decimation: AtomicU32::new(decimation),
            paused: AtomicBool::new(false),
            tap: WidebandTap::new(input_rate_hz),
        })
    }
}

/// Opens the dongle and starts its receiver + control threads. Shared
/// by start_usb_dongle and RadioSession::restart_dongle_at_rate.
fn spawn_rtlsdr_threads(
    mac: [u8; 6],
    iq_buffer: &Arc<Mutex<VecDeque<IqSample>>>,
    frequency_hz: &Arc<AtomicU32>,
    rx_attenuation: &Arc<AtomicU32>,
    controls: &Arc<rtlsdr::Controls>,
    stop_flag: &Arc<AtomicBool>,
    rate: &Arc<DongleRate>,
) -> io::Result<(JoinHandle<()>, JoinHandle<()>)> {
    let decimation = rate.decimation.load(Ordering::Relaxed);
    // See rtlsdr::Decimator's doc comment -- the dongle sits this far
    // above the dial so its own centre spike stays out of the way.
    let offset_hz = rtlsdr::tuning_offset_hz(decimation);
    let (device, rx_endpoint, name) = rtlsdr::initialise(
        mac,
        frequency_hz.load(Ordering::Relaxed) + offset_hz,
        rx_attenuation.load(Ordering::Relaxed),
        controls.tuner_agc.load(Ordering::Relaxed),
        controls.direct_sampling.load(Ordering::Relaxed),
    )?;
    println!("RTL-SDR: {name} streaming at {} Hz, decimating by {decimation}", rtlsdr::DONGLE_RATE_HZ);
    controls.blog_v4.store(device.is_blog_v4(), Ordering::Relaxed);

    let receiver_buffer = Arc::clone(iq_buffer);
    let receiver_stop = Arc::clone(stop_flag);
    let receiver_rate = Arc::clone(rate);
    let receiver_frequency_hz = Arc::clone(frequency_hz);
    let receiver_thread = thread::spawn(move || {
        rtlsdr_receiver_loop(rx_endpoint, receiver_buffer, receiver_stop, receiver_rate, receiver_frequency_hz);
    });

    let control_frequency_hz = Arc::clone(frequency_hz);
    let control_rx_attenuation = Arc::clone(rx_attenuation);
    let control_controls = Arc::clone(controls);
    let control_stop = Arc::clone(stop_flag);
    let control_rate = Arc::clone(rate);
    let control_thread = thread::spawn(move || {
        rtlsdr_control_loop(device, control_frequency_hz, control_rate, control_rx_attenuation, control_controls, control_stop);
    });
    Ok((receiver_thread, control_thread))
}

/// RTL-SDR receiver thread -- owns the bulk endpoint exclusively (see
/// rx888_receiver_loop's doc comment for why control transfers live on
/// a different thread) and decimates straight into iq_buffers[0]. No
/// worker fan-out: one receiver, and a 1.536MS/s CIC is a trivial load.
fn rtlsdr_receiver_loop(
    mut rx_endpoint: rtlsdr::RxEndpoint,
    iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
    stop_flag: Arc<AtomicBool>,
    rate: Arc<DongleRate>,
    frequency_hz: Arc<AtomicU32>,
) {
    let mut decimation = rate.decimation.load(Ordering::Relaxed);
    let mut decimator = rtlsdr::Decimator::new(decimation);
    let mut buf = vec![0u8; rtlsdr::STREAM_READ_SIZE];
    while !stop_flag.load(Ordering::Relaxed) {
        let n = match rx_endpoint.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => {
                eprintln!("RTL-SDR: stream read failed: {e}");
                break;
            }
        };
        // See DongleRate.
        if rate.paused.load(Ordering::Acquire) {
            continue;
        }
        let wanted = rate.decimation.load(Ordering::Relaxed);
        if wanted != decimation {
            decimation = wanted;
            decimator = rtlsdr::Decimator::new(decimation);
        }
        if rate.tap.is_attached() {
            // Odd trailing bytes don't happen in practice (reads are
            // whole USB packets); dropping one would only cost a sample.
            let samples = buf[..n]
                .chunks_exact(2)
                .map(|p| [((2 * p[0] as i32 - 255) << 7) as i16, ((2 * p[1] as i32 - 255) << 7) as i16])
                .collect();
            let center_hz = frequency_hz.load(Ordering::Relaxed) + rtlsdr::tuning_offset_hz(decimation);
            rate.tap.send(WidebandBlock { center_hz, samples });
        }
        decimator.process_block(&buf[..n], |(iv, qv)| {
            push_sample(&iq_buffer, IqSample { i: iv, q: qv }, IQ_BUFFER_CAPACITY);
        });
    }
}

/// How often rtlsdr_control_loop checks for changes. Short, because
/// this is also how tuning reaches the hardware -- unlike the RX-888's
/// software NCO, every VFO move is a real R82xx PLL retune.
const RTLSDR_CONTROL_POLL: Duration = Duration::from_millis(20);

/// Owns the dongle's control side: pushes VFO frequency, RF gain
/// (`rx_attenuation`, whole dB), tuner AGC and direct-sampling changes
/// to the hardware. Only the latest value of each is ever sent, so
/// spinning the VFO quickly coalesces into one retune per poll rather
/// than queuing a backlog of them.
///
/// The dongle is tuned rtlsdr::tuning_offset_hz above the dial (see
/// rtlsdr::Decimator's doc comment), which depends on `rate`'s current
/// decimation, so a rate change retunes too; the direct-sampling switch
/// below still goes by the dial frequency itself.
///
/// Direct sampling switches automatically: tuned below
/// rtlsdr::DIRECT_SAMPLING_BELOW_HZ -> the chosen ADC branch, otherwise
/// the tuner (see rtlsdr::direct_sampling_branch). Switching back to the tuner re-runs its init
/// (librtlsdr does the same), which resets its gain registers, so gain
/// is re-applied after every mode change.
fn rtlsdr_control_loop(
    mut device: rtlsdr::RtlSdrDevice,
    frequency_hz: Arc<AtomicU32>,
    rate: Arc<DongleRate>,
    rx_attenuation: Arc<AtomicU32>,
    controls: Arc<rtlsdr::Controls>,
    stop_flag: Arc<AtomicBool>,
) {
    // initialise() already applied these.
    let mut last_freq = frequency_hz.load(Ordering::Relaxed);
    let mut last_offset = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
    let mut last_gain = (rx_attenuation.load(Ordering::Relaxed), controls.tuner_agc.load(Ordering::Relaxed));
    while !stop_flag.load(Ordering::Relaxed) {
        let freq = frequency_hz.load(Ordering::Relaxed);
        let offset_hz = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
        let ds_setting = controls.direct_sampling.load(Ordering::Relaxed);
        let wanted_ds = rtlsdr::direct_sampling_branch(freq, ds_setting, device.is_blog_v4());
        let gain = (rx_attenuation.load(Ordering::Relaxed), controls.tuner_agc.load(Ordering::Relaxed));

        let mut force_gain = false;
        if wanted_ds != device.direct_sampling() {
            if let Err(e) = device.set_direct_sampling(wanted_ds) {
                eprintln!("RTL-SDR: direct sampling switch to {wanted_ds} failed: {e}");
            }
            force_gain = wanted_ds == 0;
            last_freq = u32::MAX; // retune in the new mode
        }
        if freq != last_freq || offset_hz != last_offset {
            // Hardware sits offset_hz above the dial -- see
            // rtlsdr::Decimator's doc comment.
            if let Err(e) = device.set_center_freq(freq + offset_hz) {
                eprintln!("RTL-SDR: tune to {} Hz failed: {e}", freq + offset_hz);
            }
            last_freq = freq;
            last_offset = offset_hz;
        }
        // Gain only means anything with the tuner in use.
        if device.direct_sampling() == 0 && (gain != last_gain || force_gain) {
            if let Err(e) = device.set_gain(gain.1, gain.0.min(50) as i32 * 10) {
                eprintln!("RTL-SDR: gain change failed: {e}");
            }
            last_gain = gain;
        }
        thread::sleep(RTLSDR_CONTROL_POLL);
    }
    device.close();
}

/// MSi2500 counterpart of spawn_rtlsdr_threads. Same Decimator and
/// tuning offset; streams at rtlsdr::DONGLE_RATE_HZ, or
/// mirisdr::WIDE_SAMPLE_RATE_HZ in wide mode.
fn spawn_mirisdr_threads(
    mac: [u8; 6],
    iq_buffer: &Arc<Mutex<VecDeque<IqSample>>>,
    frequency_hz: &Arc<AtomicU32>,
    rx_attenuation: &Arc<AtomicU32>,
    stop_flag: &Arc<AtomicBool>,
    rate: &Arc<DongleRate>,
) -> io::Result<(JoinHandle<()>, JoinHandle<()>)> {
    let decimation = rate.decimation.load(Ordering::Relaxed);
    let offset_hz = rtlsdr::tuning_offset_hz(decimation);
    let (device, rx_endpoint, name) = mirisdr::initialise(
        mac,
        frequency_hz.load(Ordering::Relaxed) + offset_hz,
        rx_attenuation.load(Ordering::Relaxed),
        rate.input_rate_hz == mirisdr::WIDE_SAMPLE_RATE_HZ,
    )?;
    println!("MSi2500: {name} streaming at {} Hz, decimating by {decimation}", rate.input_rate_hz);

    // Set by the receiver thread once it has dropped its reader (which
    // cancels the reads it keeps queued) -- see mirisdr_control_loop.
    let receiver_done = Arc::new(AtomicBool::new(false));
    let receiver_buffer = Arc::clone(iq_buffer);
    let receiver_stop = Arc::clone(stop_flag);
    let receiver_done_tx = Arc::clone(&receiver_done);
    let receiver_rate = Arc::clone(rate);
    let receiver_frequency_hz = Arc::clone(frequency_hz);
    let receiver_thread = thread::spawn(move || {
        mirisdr_receiver_loop(rx_endpoint, receiver_buffer, receiver_stop, receiver_rate, receiver_frequency_hz);
        receiver_done_tx.store(true, Ordering::Release);
    });

    let control_frequency_hz = Arc::clone(frequency_hz);
    let control_rx_attenuation = Arc::clone(rx_attenuation);
    let control_stop = Arc::clone(stop_flag);
    let control_rate = Arc::clone(rate);
    let control_thread = thread::spawn(move || {
        mirisdr_control_loop(device, control_frequency_hz, control_rate, control_rx_attenuation, control_stop, receiver_done);
    });
    Ok((receiver_thread, control_thread))
}

/// MSi2500 receiver thread -- same shape as rtlsdr_receiver_loop, with
/// mirisdr::Unpacker turning the stream's framed 14-bit blocks into
/// samples for the shared Decimator.
fn mirisdr_receiver_loop(
    mut rx_endpoint: mirisdr::RxEndpoint,
    iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
    stop_flag: Arc<AtomicBool>,
    rate: Arc<DongleRate>,
    frequency_hz: Arc<AtomicU32>,
) {
    let mut unpacker = mirisdr::Unpacker::new();
    let mut decimation = rate.decimation.load(Ordering::Relaxed);
    let mut decimator = rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, mirisdr::SAMPLE_FULL_SCALE);
    let mut buf = vec![0u8; mirisdr::STREAM_READ_SIZE];
    let mut push = |(iv, qv): (i32, i32)| push_sample(&iq_buffer, IqSample { i: iv, q: qv }, IQ_BUFFER_CAPACITY);
    let started = std::time::Instant::now();
    let mut total_bytes: u64 = 0;
    while !stop_flag.load(Ordering::Relaxed) {
        let n = match rx_endpoint.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => {
                eprintln!(
                    "MSi2500: stream read failed after {:.1} s and {total_bytes} bytes: {e}",
                    started.elapsed().as_secs_f64()
                );
                break;
            }
        };
        total_bytes += n as u64;
        // See DongleRate. Paused reads skip the Unpacker too, so its
        // sample counter check would report one gap on resume -- reset it.
        if rate.paused.load(Ordering::Acquire) {
            unpacker = mirisdr::Unpacker::new();
            continue;
        }
        let wanted = rate.decimation.load(Ordering::Relaxed);
        if wanted != decimation {
            decimation = wanted;
            decimator = rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, mirisdr::SAMPLE_FULL_SCALE);
        }
        let mut wide = rate.tap.is_attached().then(|| Vec::with_capacity(n / 4));
        unpacker.process(&buf[..n], |samples| {
            if let Some(wide) = wide.as_mut() {
                wide.extend(samples.iter().map(|&(i, q)| [i as i16, q as i16]));
            }
            decimator.process_samples(samples.iter().copied(), &mut push)
        });
        if let Some(samples) = wide {
            let center_hz = frequency_hz.load(Ordering::Relaxed) + rtlsdr::tuning_offset_hz(decimation);
            rate.tap.send(WidebandBlock { center_hz, samples });
        }
    }
    rx_endpoint.cancel_and_drain();
}

/// MSi2500 control thread -- rtlsdr_control_loop minus direct sampling
/// and tuner AGC (the MSi001 needs neither). RF gain is `rx_attenuation`
/// as whole dB, 0..=mirisdr::MAX_GAIN_DB.
fn mirisdr_control_loop(
    mut device: mirisdr::MiriSdrDevice,
    frequency_hz: Arc<AtomicU32>,
    rate: Arc<DongleRate>,
    rx_attenuation: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    receiver_done: Arc<AtomicBool>,
) {
    // initialise() already applied these.
    let mut last_freq = frequency_hz.load(Ordering::Relaxed);
    let mut last_offset = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
    let mut last_gain = rx_attenuation.load(Ordering::Relaxed);
    while !stop_flag.load(Ordering::Relaxed) {
        let freq = frequency_hz.load(Ordering::Relaxed);
        let offset_hz = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
        if freq != last_freq || offset_hz != last_offset {
            // Hardware sits offset_hz above the dial -- see
            // rtlsdr::Decimator's doc comment. set_center_freq also
            // re-applies the gain.
            if let Err(e) = device.set_center_freq(freq + offset_hz) {
                eprintln!("MSi2500: tune to {} Hz failed: {e}", freq + offset_hz);
            }
            last_freq = freq;
            last_offset = offset_hz;
        }
        let gain = rx_attenuation.load(Ordering::Relaxed);
        if gain != last_gain {
            if let Err(e) = device.set_gain(gain) {
                eprintln!("MSi2500: gain change failed: {e}");
            }
            last_gain = gain;
        }
        thread::sleep(RTLSDR_CONTROL_POLL);
    }
    // Stop the stick only after the receiver has cancelled its queued
    // reads and they've all completed -- libmirisdr's order (see
    // MiriSdrDevice::close). The receiver notices stop_flag within its
    // 500 ms read timeout, and cancel_and_drain takes up to 1 s.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !receiver_done.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    device.close();
}

/// Pluto counterpart of spawn_mirisdr_threads: the same Decimator and
/// tuning offset, with the stream and the control side each on their
/// own iiod connection (see pluto.rs's module doc comment).
fn spawn_pluto_threads(
    addr: std::net::SocketAddr,
    iq_buffer: &Arc<Mutex<VecDeque<IqSample>>>,
    frequency_hz: &Arc<AtomicU32>,
    rx_attenuation: &Arc<AtomicU32>,
    stop_flag: &Arc<AtomicBool>,
    rate: &Arc<DongleRate>,
    scan: &Arc<transponder::Scan>,
) -> io::Result<(JoinHandle<()>, JoinHandle<()>)> {
    let decimation = rate.decimation.load(Ordering::Relaxed);
    let offset_hz = rtlsdr::tuning_offset_hz(decimation);
    // A reopened Pluto starts at its normal rate, whatever the view was.
    scan.active_if_hz.store(0, Ordering::Relaxed);
    let (device, stream, name) = pluto::initialise(
        addr,
        frequency_hz.load(Ordering::Relaxed) + offset_hz,
        rx_attenuation.load(Ordering::Relaxed),
        rate.input_rate_hz,
    )?;
    println!("Pluto: {name} streaming at {} Hz, decimating by {decimation}", rate.input_rate_hz);

    let receiver_buffer = Arc::clone(iq_buffer);
    let receiver_stop = Arc::clone(stop_flag);
    let receiver_rate = Arc::clone(rate);
    let receiver_frequency_hz = Arc::clone(frequency_hz);
    let receiver_scan = Arc::clone(scan);
    let receiver_rx_attenuation = Arc::clone(rx_attenuation);
    let receiver_thread = thread::spawn(move || {
        pluto_receiver_loop(
            addr,
            stream,
            receiver_buffer,
            receiver_stop,
            receiver_rate,
            receiver_frequency_hz,
            receiver_rx_attenuation,
            receiver_scan,
        );
    });

    let control_frequency_hz = Arc::clone(frequency_hz);
    let control_rx_attenuation = Arc::clone(rx_attenuation);
    let control_stop = Arc::clone(stop_flag);
    let control_rate = Arc::clone(rate);
    let control_scan = Arc::clone(scan);
    let control_thread = thread::spawn(move || {
        pluto_control_loop(addr, device, control_frequency_hz, control_rate, control_rx_attenuation, control_stop, control_scan);
    });
    Ok((receiver_thread, control_thread))
}

/// Pluto receiver thread -- same shape as mirisdr_receiver_loop. While
/// the transponder view is on (`scan`, see transponder.rs) its buffers
/// go to that view instead, and the receiver hears nothing.
#[allow(clippy::too_many_arguments)]
fn pluto_receiver_loop(
    addr: std::net::SocketAddr,
    mut stream: pluto::RxStream,
    iq_buffer: Arc<Mutex<VecDeque<IqSample>>>,
    stop_flag: Arc<AtomicBool>,
    rate: Arc<DongleRate>,
    frequency_hz: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    scan: Arc<transponder::Scan>,
) {
    let mut accumulator = transponder::Accumulator::new();
    // The view's IF as of the last buffer (0: normal), and buffers left to
    // drop after a change, which still hold the old rate's samples.
    let mut scan_if_hz = 0u32;
    let mut stale = 0usize;
    let mut decimation = rate.decimation.load(Ordering::Relaxed);
    let mut decimator = rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, pluto::SAMPLE_FULL_SCALE);
    let mut buf = vec![0u8; stream.buffer_samples() * 4];
    // Each buffer arrives whole, so its output is pushed in one burst --
    // at 768 kHz, 16384 samples every 21 ms, more than IQ_BUFFER_CAPACITY
    // holds: the oldest quarter of each burst was dropped before the
    // demodulator could take it. REAL REPORT (QO-100 SSB on a Pluto at
    // 768 kHz): audio "under water", where an MSI.SDR (whose reads are a
    // few thousand samples) was clean. Room for two bursts at the current
    // decimation; the demodulator drains it as it goes, so this only adds
    // latency if it falls behind.
    let buffer_samples = buf.len() / 4;
    let capacity = |decimation: u32| IQ_BUFFER_CAPACITY.max(2 * buffer_samples / decimation.max(1) as usize);
    let mut iq_capacity = capacity(decimation);
    // iiod never says when the Pluto's buffers overflowed, so compare
    // what arrived against the clock instead: a shortfall means samples
    // were lost, which breaks anything that needs a continuous stream
    // (DATV, most of all).
    let mut window_start = std::time::Instant::now();
    let mut window_samples = 0u64;
    while !stop_flag.load(Ordering::Relaxed) {
        // Any error, a timeout included, leaves the connection somewhere
        // mid-reply, so there's no picking it back up: start a fresh one.
        // REAL REPORT (Pluto clone on Ethernet through a USB adapter):
        // "stream read failed: Resource temporarily unavailable" after a
        // while -- no data for the 2 s read timeout -- and the receiver
        // then stayed dead until a reconnect.
        if let Err(e) = stream.read(&mut buf) {
            eprintln!("Pluto: stream read failed: {e} -- reconnecting");
            match pluto_reconnect_stream(addr, &stop_flag, &rate, &frequency_hz, &rx_attenuation, &scan) {
                Some(s) => {
                    stream = s;
                    buf.resize(stream.buffer_samples() * 4, 0);
                    decimator =
                        rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, pluto::SAMPLE_FULL_SCALE);
                    window_start = std::time::Instant::now();
                    window_samples = 0;
                    continue;
                }
                None => break, // stopping
            }
        }
        let active = scan.active_if_hz.load(Ordering::Relaxed);
        if active != scan_if_hz {
            scan_if_hz = active;
            stale = pluto::RATE_CHANGE_STALE_BUFFERS;
            window_start = std::time::Instant::now();
            window_samples = 0;
            if active == 0 {
                // Back to the receiver: start its filters afresh.
                decimator = rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, pluto::SAMPLE_FULL_SCALE);
            }
        }
        if stale > 0 {
            stale -= 1;
            continue;
        }
        if scan_if_hz != 0 {
            let samples: Vec<[i16; 2]> =
                buf.chunks_exact(4).map(|p| [i16::from_le_bytes([p[0], p[1]]), i16::from_le_bytes([p[2], p[3]])]).collect();
            accumulator.add(&samples, scan_if_hz, pluto::SCAN_SAMPLE_RATE_HZ, &scan);
            continue;
        }
        window_samples += (buf.len() / 4) as u64;
        let elapsed = window_start.elapsed().as_secs_f64();
        if elapsed >= 10.0 {
            let expected = elapsed * rate.input_rate_hz as f64;
            // The first window also counts the stream's start-up delay.
            if (window_samples as f64) < expected * 0.995 {
                eprintln!(
                    "{} Pluto: received {:.1}% of the expected samples over {elapsed:.1} s -- some were lost",
                    crate::iq_recorder::iso8601_now(),
                    100.0 * window_samples as f64 / expected
                );
            }
            window_start = std::time::Instant::now();
            window_samples = 0;
        }
        // See DongleRate.
        if rate.paused.load(Ordering::Acquire) {
            continue;
        }
        let wanted = rate.decimation.load(Ordering::Relaxed);
        if wanted != decimation {
            decimation = wanted;
            decimator = rtlsdr::Decimator::with_full_scale(rate.input_rate_hz, decimation, pluto::SAMPLE_FULL_SCALE);
            iq_capacity = capacity(decimation);
        }
        let samples = buf.chunks_exact(4).map(|p| (i16::from_le_bytes([p[0], p[1]]), i16::from_le_bytes([p[2], p[3]])));
        if rate.tap.is_attached() {
            // WidebandBlock wants +-32768 full scale; the ADC is 12-bit.
            let wide = samples.clone().map(|(i, q)| [i << 4, q << 4]).collect();
            let center_hz = frequency_hz.load(Ordering::Relaxed) + rtlsdr::tuning_offset_hz(decimation);
            rate.tap.send(WidebandBlock { center_hz, samples: wide });
        }
        decimator.process_samples(samples.map(|(i, q)| (i as f64, q as f64)), &mut |(iv, qv)| {
            push_sample(&iq_buffer, IqSample { i: iv, q: qv }, iq_capacity)
        });
    }
    stream.close();
}

/// After a stream failure: sets the Pluto up again from scratch and
/// opens a new stream, retrying once a second until it answers (it may
/// have dropped off the network, or rebooted and lost its settings).
/// None if the session stops meanwhile. A transponder view that was up
/// is marked inactive, so the control thread puts it back.
fn pluto_reconnect_stream(
    addr: std::net::SocketAddr,
    stop_flag: &AtomicBool,
    rate: &DongleRate,
    frequency_hz: &AtomicU32,
    rx_attenuation: &AtomicU32,
    scan: &transponder::Scan,
) -> Option<pluto::RxStream> {
    let mut attempts = 0u32;
    while !stop_flag.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(1));
        let offset_hz = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
        match pluto::initialise(
            addr,
            frequency_hz.load(Ordering::Relaxed) + offset_hz,
            rx_attenuation.load(Ordering::Relaxed),
            rate.input_rate_hz,
        ) {
            Ok((_device, stream, _)) => {
                scan.active_if_hz.store(0, Ordering::Relaxed);
                eprintln!("Pluto: reconnected");
                return Some(stream);
            }
            Err(e) => {
                // Once, then every 30 s, not every second.
                if attempts % 30 == 0 {
                    eprintln!("Pluto: reconnect failed, still trying: {e}");
                }
                attempts += 1;
            }
        }
    }
    None
}

/// Pluto control thread -- mirisdr_control_loop's tuning and gain,
/// as iiod attribute writes. RF gain is `rx_attenuation` as whole dB,
/// 0..=pluto::MAX_GAIN_DB. Also switches the Pluto to and from the
/// transponder view's rate and centre (`scan`), with the stream left
/// open -- see pluto::RATE_CHANGE_STALE_BUFFERS.
fn pluto_control_loop(
    addr: std::net::SocketAddr,
    mut device: pluto::PlutoDevice,
    frequency_hz: Arc<AtomicU32>,
    rate: Arc<DongleRate>,
    rx_attenuation: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    scan: Arc<transponder::Scan>,
) {
    // initialise() already applied these.
    let mut last_freq = frequency_hz.load(Ordering::Relaxed);
    let mut last_offset = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
    let mut last_gain = rx_attenuation.load(Ordering::Relaxed);
    // A failed write leaves the connection unusable (see
    // pluto_receiver_loop's reconnect): set when one fails, then a fresh
    // connection is tried once a second, and everything re-sent.
    let mut broken = false;
    let mut last_attempt = Instant::now();
    while !stop_flag.load(Ordering::Relaxed) {
        if broken {
            if last_attempt.elapsed() < Duration::from_secs(1) {
                thread::sleep(RTLSDR_CONTROL_POLL);
                continue;
            }
            last_attempt = Instant::now();
            match pluto::PlutoDevice::connect(addr) {
                Ok(d) => {
                    device = d;
                    broken = false;
                    // Force a re-send of both on this pass.
                    last_freq = u32::MAX;
                    last_gain = u32::MAX;
                }
                Err(_) => continue,
            }
        }
        let requested = scan.request_if_hz.load(Ordering::Relaxed);
        let active = scan.active_if_hz.load(Ordering::Relaxed);
        if requested != active {
            let result = if requested != 0 {
                device.set_scan_rate().and_then(|()| device.set_center_freq(requested))
            } else {
                // Back to the receiver's own rate and frequency.
                last_freq = frequency_hz.load(Ordering::Relaxed);
                last_offset = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
                device.set_stream_rate(rate.input_rate_hz).and_then(|()| device.set_center_freq(last_freq + last_offset))
            };
            if let Err(e) = result {
                eprintln!("Pluto: switching the transponder view failed: {e}");
                broken = true;
                continue;
            }
            scan.active_if_hz.store(requested, Ordering::Relaxed);
        }
        let freq = frequency_hz.load(Ordering::Relaxed);
        let offset_hz = rtlsdr::tuning_offset_hz(rate.decimation.load(Ordering::Relaxed));
        // While the view is up, tuning waits until it's closed.
        if requested == 0 && (freq != last_freq || offset_hz != last_offset) {
            // Hardware sits offset_hz above the dial -- see
            // rtlsdr::Decimator's doc comment.
            if let Err(e) = device.set_center_freq(freq + offset_hz) {
                eprintln!("Pluto: tune to {} Hz failed: {e} -- reconnecting", freq + offset_hz);
                broken = true;
                continue;
            }
            last_freq = freq;
            last_offset = offset_hz;
        }
        let gain = rx_attenuation.load(Ordering::Relaxed);
        if gain != last_gain {
            if let Err(e) = device.set_gain(gain) {
                eprintln!("Pluto: gain change failed: {e} -- reconnecting");
                broken = true;
                continue;
            }
            last_gain = gain;
        }
        thread::sleep(RTLSDR_CONTROL_POLL);
    }
}

/// Pluto TX: I/Q pairs to have queued (at pluto::TX_INPUT_RATE_HZ)
/// before the first buffer is sent, ~21 ms -- the same cushion as
/// TX_PREBUFFER_PAIRS gives Protocol 2 at its 192 kHz.
const PLUTO_TX_PREBUFFER_PAIRS: usize = 1024;

/// Pluto transmit thread, with its own iiod connections. While MOX is
/// on (and the Pluto is at its normal rate -- see below) it powers the
/// TX LO up, sets frequency and drive, and streams tx_iq through
/// pluto::TxInterpolator; at key-up it closes the stream and powers the
/// LO back down, so nothing leaks out between transmissions. The
/// receiver keeps running throughout: the AD936x is full duplex, with
/// its own TX LO (QO-100's 2400 MHz uplink while the RX hears the LNB's
/// IF, for one).
///
/// Only at the normal stream's rate (pluto::SAMPLE_RATE_HZ, or
/// DIRECT_SAMPLE_RATE_HZ on firmware without working FPGA rate
/// conversion -- ~24 MB/s for RX and TX together then, near what the
/// link carries): the TX sample rate is tied to the receiver's, and at
/// the wide stream's rate RX and TX together need ~36 MB/s, more than
/// the USB link carries (~26 MB/s measured); the transponder view's
/// rate is beyond it on its own. main.rs disables TX in both cases;
/// this is the backstop.
///
/// I/Q: tx.rs's pairs are in the HPSDR convention, the analytic signal
/// being pair[1] + j*pair[0] (the same as received IqSamples -- see
/// IqSample) -- so the Pluto, which takes standard I + jQ, gets
/// I = pair[1], Q = pair[0].
#[allow(clippy::too_many_arguments)]
fn pluto_tx_loop(
    addr: std::net::SocketAddr,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tx_frequency_hz: Arc<AtomicU32>,
    tx_power_watts: Arc<AtomicU32>,
    rate: Arc<DongleRate>,
    scan: Arc<transponder::Scan>,
    stop: Arc<AtomicBool>,
) {
    let normal_rate = rate.input_rate_hz != pluto::WIDE_SAMPLE_RATE_HZ;
    let mut control: Option<pluto::PlutoDevice> = None;
    let mut stream: Option<pluto::TxStream> = None;
    let mut interp = pluto::TxInterpolator::new(rate.input_rate_hz);
    let mut buf = vec![0u8; pluto::TX_BUFFER_SAMPLES * 4];
    let pairs_per_buffer = pluto::TX_BUFFER_SAMPLES / interp.interpolation();
    let (mut last_freq, mut last_drive) = (0u32, u32::MAX);
    let mut warmed_up = false;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let keyed = mox.load(Ordering::Relaxed)
            && normal_rate
            && scan.request_if_hz.load(Ordering::Relaxed) == 0
            && scan.active_if_hz.load(Ordering::Relaxed) == 0;
        if !keyed {
            if stream.take().is_some() {
                if let Some(c) = control.as_mut() {
                    if let Err(e) = c.set_tx_powerdown(true) {
                        eprintln!("Pluto TX: powering the TX LO down failed: {e}");
                    }
                }
            }
            if mox.load(Ordering::Relaxed) && !normal_rate && !warned {
                eprintln!("Pluto TX: not transmitting -- the wide stream is on (turn it off to transmit)");
                warned = true;
            }
            warmed_up = false;
            // Nothing queued while unkeyed is sent: this sender doesn't
            // send the end of an over (radio.rs's TxEnd), so it mustn't
            // start the next one.
            tx_iq.lock().unwrap().clear();
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        warned = false;

        if stream.is_none() {
            let started = (|| -> io::Result<pluto::TxStream> {
                if control.is_none() {
                    control = Some(pluto::PlutoDevice::connect(addr)?);
                }
                let c = control.as_mut().unwrap();
                last_freq = tx_frequency_hz.load(Ordering::Relaxed);
                last_drive = tx_power_watts.load(Ordering::Relaxed);
                c.set_tx_freq(last_freq)?;
                c.set_tx_drive_db(pluto::tx_drive_db(last_drive))?;
                c.set_tx_powerdown(false)?;
                pluto::TxStream::open(addr)
            })();
            match started {
                Ok(s) => {
                    stream = Some(s);
                    interp = pluto::TxInterpolator::new(rate.input_rate_hz);
                }
                Err(e) => {
                    eprintln!("Pluto TX: couldn't start transmitting: {e}");
                    // It may have got as far as powering the LO up.
                    if let Some(c) = control.as_mut() {
                        let _ = c.set_tx_powerdown(true);
                    }
                    control = None;
                    // Don't spin on a Pluto that's gone; MOX stays on, so
                    // this retries.
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let c = control.as_mut().unwrap();
        let freq = tx_frequency_hz.load(Ordering::Relaxed);
        if freq != last_freq {
            if let Err(e) = c.set_tx_freq(freq) {
                eprintln!("Pluto TX: tune to {freq} Hz failed: {e}");
            }
            last_freq = freq;
        }
        let drive = tx_power_watts.load(Ordering::Relaxed);
        if drive != last_drive {
            if let Err(e) = c.set_tx_drive_db(pluto::tx_drive_db(drive)) {
                eprintln!("Pluto TX: drive change failed: {e}");
            }
            last_drive = drive;
        }

        {
            let mut q = tx_iq.lock().unwrap();
            if !warmed_up && q.len() >= PLUTO_TX_PREBUFFER_PAIRS * 2 {
                warmed_up = true;
            }
            let mut out = buf.chunks_exact_mut(4);
            for _ in 0..pairs_per_buffer {
                let (p0, p1) = if warmed_up {
                    (q.pop_front().unwrap_or(0.0), q.pop_front().unwrap_or(0.0))
                } else {
                    (0.0, 0.0)
                };
                interp.push(p1, p0, |i, q| {
                    let o = out.next().unwrap();
                    o[..2].copy_from_slice(&((i.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
                    o[2..].copy_from_slice(&((q.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
                });
            }
        }
        // Blocks until the Pluto has room: this is the loop's pacing.
        if let Err(e) = stream.as_mut().unwrap().write(&buf) {
            eprintln!("Pluto TX: stream write failed: {e}");
            stream = None;
            if let Some(c) = control.as_mut() {
                let _ = c.set_tx_powerdown(true);
            }
            control = None;
            thread::sleep(Duration::from_millis(500));
        }
    }
    drop(stream);
    if let Some(c) = control.as_mut() {
        let _ = c.set_tx_powerdown(true);
    }
}

/// RX-888 receiver thread -- owns the bulk streaming `RxEndpoint`
/// EXCLUSIVELY, doing nothing else on this thread. Deliberately does
/// NOT also own the control-transfer `Rx888Device` (see
/// rx888_control_loop below for that) -- an earlier version of this
/// code merged both onto one thread, checking/pushing attenuator
/// changes once per bulk read in this same loop. A real report traced a
/// severe bug to exactly that: changing the RX Attenuation slider
/// caused the audio to lock up at a constant full-scale value (100% of
/// samples pinned to exactly +32767, confirmed by direct WAV analysis,
/// not just "sounds distorted") from that point on, for the rest of the
/// session. Root cause theory: this thread's own blocking USB control
/// transfer (the attenuator command) pauses its bulk reads for the
/// transfer's round-trip time; the RX-888's own onboard buffer is small
/// relative to its ~130MB/s streaming rate, so even a few milliseconds
/// of not reading it can overflow and drop real ADC bytes at the
/// firmware level -- and since this module's own sample parser is a
/// simple sequential 2-byte-pair split with NO resync mechanism (raw
/// ADC noise has no natural sync pattern to lock onto, unlike a real
/// protocol's framing), losing even a single byte permanently shifts
/// every subsequent sample's byte alignment for the rest of the
/// connection, turning real data into garbage from that point on.
/// Splitting the control transfer back onto its own thread (this
/// module's ORIGINAL design, before a since-understood-to-be-unrelated
/// "double free" bug -- actually a missing wdsp_sys::SETUP_LOCK on
/// WDSP's own CloseChannel, see SpectrumAnalyzer::drop's doc comment --
/// led to merging them) removes the artificial pause this loop would
/// otherwise impose on itself.
///
/// Reads raw real i16 ADC samples and fans each block out to
/// `1 + extra_frequencies_hz.len()` INDEPENDENT NCO+CIC DDC worker
/// threads -- one per configured receiver slot (index 0 = the main
/// `frequency_hz`, index i = `extra_frequencies_hz[i-1]`, matching
/// iq_buffers' own indexing), each retuning itself to its own current
/// frequency (checked once per block, same cadence as the original
/// single-DDC design).
///
/// PARALLEL ACROSS THREADS, not just across receiver slots --
/// ADDED/REVISED (2026-09-20, real request: "can we have more than 1
/// DDC for the RX888" -> "lets try 3 and see what the CPU utilization
/// is like" -> "What if we run them in parallel on separate threads.
/// This computer is 8 core, 16 threads"). An earlier version of this
/// function ran every active Ddc sequentially on THIS thread, so 3
/// active receivers cost 3x one receiver's CPU time on a SINGLE core --
/// fine on a few cores of headroom, but wasteful on a machine with
/// plenty of otherwise-idle cores to spread that same work across.
/// Worker threads are spawned ONCE here (not per USB read/block, which
/// happens roughly 1000-2000 times/sec at this module's own
/// STREAM_READ_SIZE -- real OS thread creation at that rate would
/// plausibly cost more than the parallelism saves) and joined again
/// before this function returns, each fed via its own small bounded
/// `mpsc::sync_channel` of `Arc<[i16]>` blocks (cheap to hand off --
/// just a refcount bump, no sample data copied per worker).
///
/// A worker's queue filling up (it's fallen behind) means `try_send`
/// below drops that ONE block for that ONE receiver rather than
/// blocking -- deliberately, for two reasons: blocking would let a
/// single slow worker head-of-line-block the fan-out to every OTHER
/// worker queued after it in the loop below, and (more importantly) it
/// would prevent this function's own `while !stop_flag` check from
/// ever being reached again, hanging the whole session's shutdown on
/// one stuck receiver. A dropped block is a brief, self-contained glitch
/// for that one receiver's own audio/spectrum, not a stall or a crash.
///
/// Only the first `active_receiver_count` workers are actually sent
/// anything each read (checked once per read) -- an inactive slot's
/// worker thread is still spawned and holds a live, correctly-tuned Ddc
/// (simplest way to give it stable, persistent CIC state whenever it
/// DOES get activated, rather than spawning/joining threads on every
/// "Add Receiver" click), but sits blocked in `recv()` using no CPU at
/// all until then. This is what makes the feature's own CPU/thread cost
/// purely a function of how many receivers are actually turned on via
/// "Add Receiver", not how many slots this board happens to be
/// configured with.
fn rx888_receiver_loop(
    mut rx_endpoint: rx888::RxEndpoint,
    iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>>,
    frequency_hz: Arc<AtomicU32>,
    extra_frequencies_hz: Vec<Arc<AtomicU32>>,
    active_receiver_count: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    adc_rate_hz: u32,
    decimation: u32,
) {
    let receiver_count = 1 + extra_frequencies_hz.len();

    // Queue depth 2: a little elasticity against transient scheduling
    // jitter across many hardware threads, without letting a
    // persistently-behind worker queue up a meaningful amount of stale
    // latency before try_send below starts shedding blocks for it.
    const WORKER_QUEUE_DEPTH: usize = 2;

    let mut senders: Vec<mpsc::SyncSender<Arc<[i16]>>> = Vec::with_capacity(receiver_count);
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(receiver_count);
    for i in 0..receiver_count {
        let (tx, rx) = mpsc::sync_channel::<Arc<[i16]>>(WORKER_QUEUE_DEPTH);
        let iq_buffer = Arc::clone(&iq_buffers[i]);
        let freq_source =
            if i == 0 { Arc::clone(&frequency_hz) } else { Arc::clone(&extra_frequencies_hz[i - 1]) };
        let mut last_freq = freq_source.load(Ordering::Relaxed);
        let mut ddc = rx888::Ddc::new(adc_rate_hz, decimation, rx888::CIC_STAGES);
        ddc.set_tune_freq(last_freq as f64);
        workers.push(thread::spawn(move || {
            // Ends when every Sender for this worker's channel is
            // dropped -- see this function's own tail end, after the
            // main read loop exits.
            while let Ok(block) = rx.recv() {
                let freq = freq_source.load(Ordering::Relaxed);
                if freq != last_freq {
                    ddc.set_tune_freq(freq as f64);
                    last_freq = freq;
                }
                ddc.process_block(&block, |(iv, qv)| {
                    push_sample(&iq_buffer, IqSample { i: iv, q: qv }, IQ_BUFFER_CAPACITY);
                });
            }
        }));
        senders.push(tx);
    }

    let mut buf = vec![0u8; rx888::STREAM_READ_SIZE];

    while !stop_flag.load(Ordering::Relaxed) {
        let n = match rx_endpoint.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => continue, // normal idle case, see rx888.rs's IO_TIMEOUT doc comment
            Err(_) => break,
        };

        let active = (active_receiver_count.load(Ordering::Relaxed) as usize).clamp(1, receiver_count);

        // rx888::derandomize: REQUIRED because initialise() enables the
        // ADC's output randomizer (GPIO_RANDO) -- see that function's
        // own doc comment. Without this, roughly half of all samples
        // (every one with the LSB set) have their upper 15 bits
        // inverted -- not subtly wrong, full-scale noise on half the
        // stream. A fresh Vec (not a reused scratch buffer, unlike the
        // pre-parallel design) is unavoidable here: this block is about
        // to be shared across multiple worker threads via Arc, so it
        // can't be a buffer this loop goes on to mutate for the next
        // read while a worker might still be reading it.
        let block: Arc<[i16]> = buf[..n]
            .chunks_exact(2)
            .map(|pair| rx888::derandomize(i16::from_le_bytes([pair[0], pair[1]])))
            .collect::<Vec<i16>>()
            .into();

        for sender in senders.iter().take(active) {
            let _ = sender.try_send(Arc::clone(&block));
        }
    }

    drop(senders); // closes every worker's channel, ending its recv() loop above
    for w in workers {
        let _ = w.join();
    }
}

/// Small periodic control loop -- owns the RX-888's control-transfer
/// `Rx888Device` exclusively, on its OWN thread separate from
/// rx888_receiver_loop's bulk streaming (see that function's own doc
/// comment for why this split matters -- a real, confirmed data-
/// corruption bug when the two were merged onto one thread). Polls
/// `rx_attenuation` (the SAME shared setting standard boards' own step
/// attenuator uses -- reused here rather than adding a new UI control,
/// see rx888::Rx888Device::set_attenuator_db's doc comment) for changes
/// and pushes them down to the hardware, same "small, bounded poll"
/// idiom as ozy_i2c_loop.
fn rx888_control_loop(device: rx888::Rx888Device, rx_attenuation: Arc<AtomicU32>, stop_flag: Arc<AtomicBool>) {
    let mut last_atten = u32::MAX; // force an initial push even if the setting is 0
    while !stop_flag.load(Ordering::Relaxed) {
        let atten = rx_attenuation.load(Ordering::Relaxed);
        if atten != last_atten {
            let _ = device.set_attenuator_db(atten);
            last_atten = atten;
        }
        thread::sleep(Duration::from_millis(200));
    }
    rx888::stop(&device);
}

/// Builds one 512-byte USB frame: 3 sync bytes, 5 C&C bytes, rest
/// zeroed unless overwritten afterward (see fill_tx_payload -- the
/// tail carries TX audio/IQ while keyed, silence/zero otherwise).
fn build_usb_frame(c0: u8, c1: u8, c2: u8, c3: u8, c4: u8) -> [u8; USB_FRAME_SIZE] {
    let mut frame = [0u8; USB_FRAME_SIZE];
    frame[0] = 0x7F;
    frame[1] = 0x7F;
    frame[2] = 0x7F;
    frame[3] = c0;
    frame[4] = c1;
    frame[5] = c2;
    frame[6] = c3;
    frame[7] = c4;
    frame
}

/// Inverse of sign_extend_24: packs a [-1.0, 1.0] sample into 3
/// big-endian bytes, same 2^23-1 scale spectrum.rs's IQ_NORM uses on
/// the RX side. Rounding (round-half-away-from-zero rather than
/// truncation toward zero) confirmed against a working reference
/// (rustyHPSDR).
fn pack_24(v: f32) -> [u8; 3] {
    let scaled = (v.clamp(-1.0, 1.0) * 8_388_607.0) as f64;
    let rounded = if scaled >= 0.0 { (scaled + 0.5).floor() } else { (scaled - 0.5).ceil() };
    let b = (rounded as i32).to_be_bytes();
    [b[1], b[2], b[3]]
}

/// Fills `frame`'s payload (everything after the 8-byte sync+C&C
/// header) with interleaved I/Q pulled from `tx_iq`, padding with
/// silence if the buffer underruns so frame timing/size stays exact
/// regardless of how much real TX audio is available yet.
///
/// UNVERIFIED, and the least-confident part of the whole TX path: it's
/// not confirmed whether Protocol 1's outgoing C&C frames actually
/// carry interleaved I/Q here (mirroring how parse_iq_packet reads the
/// *incoming* RX frames) or instead expect raw audio samples for the
/// radio's own hardware to modulate -- see tx.rs's module note on why
/// this project's TxProcessor produces IQ rather than audio. If TX
/// sounds garbled or silent on a Protocol 1 radio, checking which of
/// those two this radio actually wants is the first thing to try.
/// Confirmed against a working reference (rustyHPSDR): this is NOT
/// simply a continuous stream of packed I/Q like RX's own payload is.
/// Each unit is 4 bytes of "dummy RX audio" (always zero while
/// actually transmitting -- the reference's own naming, not guessed)
/// followed by one 16-bit I/Q pair (NOT 24-bit -- TX uses a narrower
/// sample width than RX does), big-endian, scaled by 32767 (signed
/// 16-bit max). An earlier version of this function packed 24-bit I/Q
/// with no padding at all between samples -- structurally wrong on
/// every count (wrong width, wrong interleaving, missing the padding
/// bytes entirely), which a radio's firmware would have no way to
/// decode as valid TX audio.
///
/// ROOT CAUSE FIX for a real report (bad TX spectrum + non-decoding
/// WSJT-X/TCI audio specifically at a non-48k P1 RX sample rate, e.g.
/// 192k): this used to pop a "new" (i, q) pair from `tx_iq` on EVERY
/// 8-byte slot unconditionally -- the same bug class already found and
/// fixed once for the RX-audio-to-radio direction (see RxAudioPacer/
/// fill_rx_audio_payload's own doc comments) but never applied here.
/// `tx_iq` is filled by TxProcessor at a genuinely fixed 48kHz (P1's TX
/// IQ rate is always 48000 regardless of the RX DDC rate -- see
/// main.rs's duc_rate fix), while this function is called once per
/// 8-byte slot at whatever cadence sender_loop's packet rate currently
/// is, which tracks the RX sample rate. At anything other than exactly
/// 48kHz/1 receiver, slots arrive faster than 48kHz-real content is
/// produced, so unconditional popping drained the queue empty most of
/// the time -- silence-padding (this function's own existing underrun
/// behavior) filled in the rest, i.e. real TX audio was only present
/// in a fraction of slots (e.g. 1 in 4 at 192k), guaranteed to sound
/// broken regardless of anything upstream. Paced via `pacer`/
/// `slots_per_sample` exactly like fill_rx_audio_payload -- same ratio,
/// reused from the caller, since both are pacing a genuinely
/// fixed-48kHz source against the same variable slot cadence.
fn fill_tx_payload(
    frame: &mut [u8; USB_FRAME_SIZE],
    tx_iq: &Mutex<VecDeque<f32>>,
    pacer: &mut TxIqPacer,
    slots_per_sample: f64,
    // HermesLite2's digital fine-gain compensation for its coarse
    // 16-step hardware attenuator -- see hl2_drive_level_and_scale's
    // doc comment. 1.0 (no-op) for every other board.
    drive_scale: f32,
) {
    let mut buf = tx_iq.lock().unwrap();
    let mut b = HEADER_SIZE;
    while b + 8 <= USB_FRAME_SIZE {
        frame[b] = 0;
        frame[b + 1] = 0;
        frame[b + 2] = 0;
        frame[b + 3] = 0;
        pacer.accum += 1.0;
        if pacer.accum >= slots_per_sample {
            pacer.accum -= slots_per_sample;
            let i = buf.pop_front().unwrap_or(0.0) * drive_scale;
            let q = buf.pop_front().unwrap_or(0.0) * drive_scale;
            pacer.held_i = (i.clamp(-1.0, 1.0) * 32767.0) as i16;
            pacer.held_q = (q.clamp(-1.0, 1.0) * 32767.0) as i16;
        }
        let i_sample = pacer.held_i;
        let q_sample = pacer.held_q;
        frame[b + 4] = (i_sample >> 8) as u8;
        frame[b + 5] = i_sample as u8;
        frame[b + 6] = (q_sample >> 8) as u8;
        frame[b + 7] = q_sample as u8;
        b += 8;
    }
}

/// Wall-clock pacing state for fill_rx_audio_payload -- see that
/// function's doc comment for why pacing is needed at all: the 8-byte
/// slot cadence sender_loop sends at tracks the RX ADC sample rate (and
/// receiver count), NOT the fixed 48kHz spectrum.rs's demod audio is
/// actually produced at, so at any ADC rate above 48kHz there are more
/// slots per second than real audio samples.
///
/// History of fixes for a persistent real report (noise on the radio's
/// own audio-codec output, specifically for "Send RX audio to radio"):
/// (1) a flat zero-order hold across a theoretical `slots_per_sample`
/// ratio; (2) linear interpolation across that same theoretical ratio
/// -- a real A/B test against deskhpsdr on the same hardware found no
/// audible difference between (1) and (2), which pointed at the ratio
/// itself (computed from the nominal ADC rate, silently assuming every
/// packet lands exactly on schedule) rather than the smoothing choice,
/// confirmed by direct comparison against deskhpsdr's own
/// old_protocol.c pacing this stream from real measured audio arrival,
/// not a fixed ratio; (3) replaced the ratio with `tick()`, measuring
/// real elapsed wall-clock time since the last packet and holding the
/// result flat across however many slots that elapsed time spans --
/// this actually had its OWN bug (see tick()'s own doc comment: elapsed
/// time was measured per-FRAME instead of per-PACKET, discarding
/// roughly half of every real sample at 48/96kHz), confirmed via a
/// second real regression report (ANAN-100D) immediately after (3)
/// shipped. Fixing that accounting bug alone wasn't enough either -- a
/// THIRD real report, after the accounting fix, described the
/// remaining noise as "raspy, changes when someone is talking": that's
/// the textbook signature of a zero-order-hold reconstruction (more
/// audible exactly when the signal has more dynamic/high-frequency
/// content, i.e. active speech), which step (1) above already showed
/// was audible on its own -- but the earlier "no difference vs.
/// interpolation" A/B test was run while the accounting bug from (3)
/// was ALSO present, which very plausibly dominated/masked whatever
/// benefit smoothing would have shown. With that accounting now fixed,
/// linear interpolation is reinstated (this time on top of the
/// correctly-accounted real-time measurement, not the old theoretical
/// ratio) rather than discarded a second time on the strength of a
/// confounded comparison.
///
/// Reproducing deskhpsdr's architecture exactly would mean decoupling
/// this packet stream's send cadence from sender_loop's own (which
/// also carries the C&C register rotation and TX IQ, both already
/// relying on that cadence being ADC-rate-paced) -- a much bigger,
/// riskier change, deliberately not attempted here; this stays within
/// sender_loop's existing cadence and self-corrects for its real
/// timing via `tick()` instead of trusting a nominal one.
///
/// Owned by sender_loop for the whole session, same as before.
struct RxAudioPacer {
    /// Wall-clock time this pacer's sample timing was last anchored
    /// to -- real elapsed time since this (not a theoretical ratio)
    /// determines how many real samples get consumed next. See this
    /// struct's own doc comment.
    last_tick: Instant,
    /// Fractional progress (0.0..1.0) toward consuming the next queued
    /// sample, carried across calls so real elapsed time that doesn't
    /// add up to a whole sample yet isn't lost between them. Position
    /// within the interpolation interval between `prev` and `next`.
    frac: f64,
    /// (left, right) -- see spectrum::RadioAudioQueue.
    prev: (f32, f32),
    next: (f32, f32),
}

/// One full P1 packet's audio-carrying capacity: 2 USB frames x 63
/// 8-byte slots each (see fill_rx_audio_payload's HEADER_SIZE-based
/// stride) -- see RxAudioPacer::tick's doc comment for why this,
/// rather than one frame's own 63, is the right budget to cap a real-
/// time measurement against.
const PACKET_SLOT_COUNT: f64 = 126.0;

impl RxAudioPacer {
    fn new() -> Self {
        Self { last_tick: Instant::now(), frac: 0.0, prev: (0.0, 0.0), next: (0.0, 0.0) }
    }

    /// Call exactly ONCE per packet (not once per frame -- see this
    /// struct's own doc comment and fill_rx_audio_payload's call site
    /// for why): measures real elapsed wall-clock time since the last
    /// tick and returns how much fractional-sample progress each of
    /// this packet's 126 slots should advance by, so both frames share
    /// the SAME measurement instead of each re-measuring independently.
    ///
    /// BUG FIX for a real regression report (ANAN-100D, Protocol 1,
    /// "Send RX audio to radio" -- immediately after this pacer first
    /// switched from a nominal ratio to real-time measurement): an
    /// earlier version of this measured and capped elapsed time
    /// SEPARATELY inside each of fill_rx_audio_payload's two per-packet
    /// calls (frame0, then frame1), capped to that single call's own 63
    /// slots. Since frame1 is called immediately after frame0 with
    /// ~zero elapsed time of its own, essentially the ENTIRE packet's
    /// real elapsed time (up to 126 samples' worth, at 48kHz -- the
    /// lower, more common ADC rate a standard board like a 100D would
    /// actually run at, unlike the 192kHz this was originally verified
    /// against) landed in frame0's own measurement alone, and got
    /// silently capped to 63 -- discarding roughly HALF of every real
    /// sample, every single packet, at any ADC rate at or below 96kHz.
    /// Tracking one shared measurement per packet instead fixes that:
    /// the cap is now the full 126-slot packet budget, and both frames
    /// draw from the identical `per_slot_advance`, so a fast-changing
    /// packet's content is spread evenly across all 126 slots instead
    /// of crammed into frame0 while frame1 just repeats its last value.
    fn tick(&mut self) -> f64 {
        let now = Instant::now();
        // Capped to PACKET_SLOT_COUNT so a long stall -- a paused
        // thread, a sample-rate change, or simply this pacer's first-
        // ever tick -- can't burst-drain the whole queue trying to
        // "catch up": last_tick moves to `now` regardless, so any
        // backlog beyond the cap is simply dropped, same "resync,
        // don't chase" choice already made for sender_loop's own
        // next_send and tci.rs's next_audio_send.
        let total_advance = (now.duration_since(self.last_tick).as_secs_f64() * 48_000.0).min(PACKET_SLOT_COUNT);
        self.last_tick = now;
        total_advance / PACKET_SLOT_COUNT
    }
}

/// Same zero-order-hold pacing as RxAudioPacer, but for fill_tx_payload
/// (mic/TCI TX audio going TO the radio) -- see that function's own doc
/// comment for the full story: this exact class of bug (an 8-byte-slot
/// cadence that tracks the RX ADC sample rate, popping a queue entry
/// every slot regardless of whether the QUEUE is actually being filled
/// at that same rate) was already found and fixed once for the RX-
/// audio-to-radio direction, but fill_tx_payload itself never got the
/// same treatment. Holds an (I, Q) PAIR together (unlike RxAudioPacer's
/// single value) since each TX slot is one interleaved I/Q sample, not
/// a single audio value.
struct TxIqPacer {
    accum: f64,
    held_i: i16,
    held_q: i16,
}

impl TxIqPacer {
    fn new() -> Self {
        Self { accum: 0.0, held_i: 0, held_q: 0 }
    }
}

/// Fills the same 8-byte-per-sample slot fill_tx_payload uses (see its
/// doc comment for the reference's own naming: "dummy RX audio" while
/// transmitting), but for the receive side -- confirmed against
/// piHPSDR's old_protocol.c (old_protocol_audio_samples): mono
/// demodulated audio (L=R) in the first 4 bytes, big-endian 16-bit,
/// scaled by 32767, with the trailing 4 IQ bytes left zero (no IQ goes
/// out in this slot while not transmitting). Only ever called while
/// !mox_on -- see p1_build_packet's call site.
///
/// `per_slot_advance` -- see RxAudioPacer::tick's doc comment: computed
/// ONCE per packet by the caller (not once per frame -- fill_rx_audio_payload
/// itself is called twice per packet, frame0 then frame1) from real
/// measured elapsed time, not a nominal ADC-rate ratio, so it self-
/// corrects for however long packets are actually taking to go out.
/// Linearly interpolates between the previous and next real sample as
/// `frac` advances through the interval between them (see
/// RxAudioPacer's own doc comment for why a flat hold was tried and
/// reverted back to this) -- same interpolation math as
/// audio::RateConverter (already proven/tested elsewhere in this
/// codebase for an analogous resampling problem), adapted to this
/// module's pull-one-slot-at-a-time style rather than RateConverter's
/// whole-buffer-at-once one.
fn fill_rx_audio_payload(
    frame: &mut [u8; USB_FRAME_SIZE],
    rx_audio: &Mutex<VecDeque<(f32, f32)>>,
    pacer: &mut RxAudioPacer,
    per_slot_advance: f64,
    // See RADIO_AUDIO_SWAP.
    swap: bool,
) {
    let mut buf = rx_audio.lock().unwrap();
    let mut b = HEADER_SIZE;
    // Anti-VOX: see audio::SPEAKER_PEAK.
    let mut peak = 0.0f32;
    while b + 8 <= USB_FRAME_SIZE {
        let t = pacer.frac as f32;
        let left = pacer.prev.0 + (pacer.next.0 - pacer.prev.0) * t;
        let right = pacer.prev.1 + (pacer.next.1 - pacer.prev.1) * t;
        peak = peak.max(left.abs()).max(right.abs());
        let (left, right) = if swap { (right, left) } else { (left, right) };
        let l = (left.clamp(-1.0, 1.0) * 32767.0) as i16;
        let r = (right.clamp(-1.0, 1.0) * 32767.0) as i16;
        frame[b] = (l >> 8) as u8;
        frame[b + 1] = l as u8;
        frame[b + 2] = (r >> 8) as u8;
        frame[b + 3] = r as u8;
        frame[b + 4] = 0;
        frame[b + 5] = 0;
        frame[b + 6] = 0;
        frame[b + 7] = 0;
        b += 8;

        pacer.frac += per_slot_advance;
        while pacer.frac >= 1.0 {
            pacer.frac -= 1.0;
            pacer.prev = pacer.next;
            pacer.next = buf.pop_front().unwrap_or(pacer.prev);
        }
    }
    crate::audio::note_speaker_peak([peak].iter());
}

/// Reference's own default pa_calibration-table gain, in dB, before
/// any user calibration is applied. Used both as drive_byte_for_watts's
/// fallback and as the UI's slider default (see main.rs's PA Calibration
/// settings) so an unset/never-calibrated band behaves identically to
/// this uncalibrated reference starting point.
pub const DEFAULT_PA_GAIN_DB: f32 = 38.8;

/// Uncalibrated PA gain for a board. 38.8 dB is the reference's figure
/// for a 100 W radio; on a Hermes-Lite's 5 W PA it left even the top of
/// the TX Power slider at drive level ~59/255 -- the HL2's bottom
/// attenuator step scaled down, around a quarter of a watt (issue #13:
/// "no RF power out" until PA Calibration was done). 25.8 dB makes 5 W
/// full drive, which is what deskHPSDR's 100% drive gives. Only the
/// Hermes-Lite boards change: a Hermes-class board may sit inside a
/// 100 W ANAN, where a lower default would overdrive it.
///
/// The G2 (Saturn) is 53 dB, upstream piHPSDR's default for every radio.
/// REAL REPORT (G2 Ultra, PCB V3): at 38.8 dB the 8 W setting (drive 74)
/// gave over 100 W and 1 W (drive 26) gave 20 W, about 52 dB of gain.
pub fn default_pa_gain_db(board: Boards) -> f32 {
    match board {
        Boards::HermesLite | Boards::HermesLite2 => 25.8,
        Boards::Saturn => 53.0,
        _ => DEFAULT_PA_GAIN_DB,
    }
}

/// Converts a desired TX output power (watts) into a protocol drive
/// byte (0-255), via a dBm/DAC-voltage calibration curve using the
/// given per-band PA gain. Originally P1-only: confirmed against a
/// working reference (rustyHPSDR) that P1's command address=3 drive
/// byte is NOT a simple linear 0-255 scale (sending a raw slider value
/// directly, as an earlier version of this file did, doesn't
/// correspond to anything meaningful for P1 -- plausibly why "0 watts"
/// showed regardless of the slider value). P2's High Priority packet
/// byte 345 *is* confirmed linear 0-255 by the official protocol spec
/// at the wire level, but that says nothing about how a real PA
/// actually responds to it -- so P2 now uses this same conversion too,
/// purely host-side (nothing in the P2 protocol itself requires it).
///
/// `gain_db` is the current band's PA gain (main.rs resolves this from
/// its per-band PA Calibration sliders, falling back to
/// DEFAULT_PA_GAIN_DB for any band the user hasn't calibrated) --
/// real per-band calibration varies with the actual amplifier's
/// response per band, which no fixed constant here can capture.
fn drive_byte_for_watts(watts: f32, gain_db: f32) -> u8 {
    let watts = watts.max(0.01); // avoid log10(0)/log10(negative)
    let target_dbm = 10.0 * (watts * 1000.0).log10() - gain_db;
    let target_volts = (10.0_f32.powf(target_dbm * 0.1) * 0.05).sqrt();
    let volts = (target_volts / 0.8).min(1.0);
    let actual_volts = (volts / 0.98).clamp(0.0, 1.0);
    (actual_volts * 255.0) as u8
}

/// Splits drive_byte_for_watts's continuous 0-255 "level" into
/// HermesLite2's real two-part drive mechanism: a coarse hardware
/// attenuator step (the actual P1 command-3 C1 byte, one of 16 values
/// 0/16/32/.../240 spanning -7.5dB to 0dB) plus a digital TX IQ sample
/// scale factor supplying the finer/lower-power control the
/// attenuator alone can't reach. Ported directly from piHPSDR's
/// radio_calc_drive_level (radio.c, DEVICE_HERMES_LITE2 branch) --
/// same threshold table and per-step constants, chosen there so the
/// scale factor lands near 1.0 at the top of each step's range and
/// compensates down through it, keeping effective output continuous
/// across attenuator-step transitions. See this function's call site
/// (p1_build_packet) for the real-hardware report this fixes.
fn hl2_drive_level_and_scale(level: u8) -> (u8, f32) {
    let d = level as f32;
    if level > 240 {
        (240, d * 0.0039215)
    } else if level > 227 {
        (224, d * 0.0041539)
    } else if level > 214 {
        (208, d * 0.0044000)
    } else if level > 202 {
        (192, d * 0.0046607)
    } else if level > 191 {
        (176, d * 0.0049369)
    } else if level > 180 {
        (160, d * 0.0052295)
    } else if level > 170 {
        (144, d * 0.0055393)
    } else if level > 160 {
        (128, d * 0.0058675)
    } else if level > 151 {
        (112, d * 0.0062152)
    } else if level > 143 {
        (96, d * 0.0065835)
    } else if level > 135 {
        (80, d * 0.0069736)
    } else if level > 127 {
        (64, d * 0.0073868)
    } else if level > 120 {
        (48, d * 0.0078245)
    } else if level > 113 {
        (32, d * 0.0082881)
    } else if level > 107 {
        (16, d * 0.0087793)
    } else {
        (0, d * 0.0092995)
    }
}

fn sample_rate_code(rate: u32) -> u8 {
    match rate {
        48_000 => 0x00,
        96_000 => 0x01,
        192_000 => 0x02,
        384_000 => 0x03,
        _ => 0x00,
    }
}

/// Sends the confirmed-reference pre-config sequence (two full
/// rotations of all 11 C&C registers over raw, unacknowledged UDP)
/// followed by the Start command, at initial connection (start_protocol1).
///
/// NOTE: an earlier version of this project also called this from
/// sender_loop to recover from a detected frame desync via a full
/// stop+restart, on the theory (borrowed from rustyHPSDR) that a lost
/// USB-frame sync couldn't be recovered any other way. Real hardware
/// testing disproved that: the actual cause was a fixed, connection-
/// wide byte-phase offset (not per-frame corruption), which restarting
/// just reproduced identically every time (an infinite restart loop).
/// The real fix is in parse_iq_stream (receiver_loop) -- discover the
/// phase once via a byte scan, then track it for the rest of the
/// connection -- so no restart-on-desync path exists here anymore.
#[allow(clippy::too_many_arguments)]
fn p1_send_preconfig_and_start(
    socket: &UdpSocket,
    ps_wire_total: Option<u8>,
    // The receiver count actually being streamed from the very first
    // packet -- start_protocol1's `initial_active_receivers` (the value
    // `active_receiver_count` itself starts at), NOT `real_receivers`
    // (this board's full reported capacity, used only for buffer
    // sizing). See that call site's own BUG FIX comment: passing
    // `real_receivers` here previously left preconfig declaring a
    // receiver count the ongoing stream never actually used (e.g. 7 on
    // a board that only ever streams 2 for diversity), confirmed via a
    // real packet capture to coincide with the radio going silent about
    // a second into 2-receiver diversity streaming.
    receivers_fallback: u8,
    frequency_hz: u32,
    sample_rate: u32,
    is_hermes_lite: bool,
    rx_attenuation: u8,
    ps_tx_attenuation: u8,
    num_adcs: u8,
    // BUG FIX: this used to be hardcoded `false` in this function's own
    // call to p1_build_packet below, meaning the diversity-only C4 sync
    // bit (0x80) and C1 ADC1-forcing bit never went out during the
    // critical two-rotations-plus-Start handshake -- only afterward,
    // once the ongoing sender_loop took over post-Start. Now threaded
    // through so preconfig and the ongoing stream present an identical,
    // consistent diversity state from the very first packet.
    diversity_enabled: bool,
    // See sender_loop's identically-reasoned puresignal_enabled param --
    // this used to be derived as `ps_wire_total.is_some()` right below
    // (wire capacity was only ever reserved when PS started enabled, so
    // the two were equivalent); now that wire capacity is reserved
    // unconditionally on any PS-capable board (see start_protocol1's
    // ps_config doc comment), `ps_wire_total.is_some()` no longer tracks
    // whether PS is actually ON, only whether the board supports it --
    // the caller must pass the real live value.
    puresignal_enabled: bool,
    tx_iq: &Mutex<VecDeque<f32>>,
    mic_ptt_enabled: bool,
    mic_bias_enabled: bool,
    mic_ptt_on_tip: bool,
) -> io::Result<()> {
    let mut pre_seq: u32 = 0;
    let mut pre_ozy_command: u8 = 1;
    let mut pre_current_receiver: u8 = 0;
    let mut rotations = 0;
    let mut dummy_rx_audio_pacer = RxAudioPacer::new(); // send_rx_audio is false below -- never actually read
    let mut dummy_tx_iq_pacer = TxIqPacer::new(); // mox is false below -- never actually read
    let dummy_adc = Arc::new(AtomicU32::new(0)); // ADC0 -- nothing keyed yet this early, see extra_frequencies_hz's identical reasoning below
    while rotations < PRE_CONFIG_ROTATIONS {
        let packet = p1_build_packet(
            pre_seq,
            &mut pre_ozy_command,
            &mut pre_current_receiver,
            ps_wire_total.unwrap_or(receivers_fallback),
            frequency_hz,
            frequency_hz, // tx_frequency_hz: nothing keyed yet this early (mox false below), so this value is never actually used
            0, // rx_antenna_val: ANT1 default: nothing to key yet, live antenna updates once running
            0, // tx_antenna_val: ANT1 default, same reasoning
            false, // is_orion2: irrelevant at ANT1/no-EXT-selected default
            false, // new_pa_board: irrelevant at ANT1/no-EXT-selected default
            0, // tx_power_watts: not transmitting during startup config
            DEFAULT_PA_GAIN_DB, // irrelevant while not transmitting (drive forced to 0 above)
            sample_rate,
            false, // mox: never keyed during startup config
            is_hermes_lite,
            false, // hl2_ak4951_codec: irrelevant this early -- no RX audio flows until sender_loop takes over, whose live value applies to every subsequent packet
            false, // disable_pa: nothing to key yet this early -- sender_loop's live value takes over immediately after
            FILTER_BOARD_NONE, // filter_board: irrelevant this early, no Apollo/Charly25 bits possible before mox/preamp exist
            false, // charly25_preamp1: irrelevant this early, same reasoning
            false, // charly25_preamp2: irrelevant this early, same reasoning
            false, // tune_active: never during startup config, nothing keyed yet
            CwKeyerValues { mode: 0, speed_wpm: 0, weight: 0, sidetone_volume: 0, sidetone_freq_hz: 0, hang_time_ms: 0 }, // cw_keyer: irrelevant while cw_mode_active is false below
            false, // cw_mode_active: never during startup config, nothing keyed yet
            0, // oc_rx: nothing to key yet this early -- sender_loop's live value takes over immediately after
            0, // oc_tx: not transmitting during startup config (mox false above), so never actually used
            rx_attenuation,
            ps_tx_attenuation,
            num_adcs,
            &[], // no extra receivers active yet this early -- falls back to the main frequency
            &dummy_adc,
            &[], // no extra receivers' ADCs active yet this early either -- diversity_enabled below still forces wire 1 to ADC1 regardless
            diversity_enabled,
            tx_iq,
            &mut dummy_tx_iq_pacer,
            1.0, // tx_iq_slots_per_sample: irrelevant, mox is false below so fill_tx_payload never runs
            puresignal_enabled,
            &Mutex::new(VecDeque::new()), // send_rx_audio is false below, so this is never read
            false, // send_rx_audio: never during startup config, nothing keyed yet
            &mut dummy_rx_audio_pacer,
            mic_ptt_enabled,
            mic_bias_enabled,
            mic_ptt_on_tip,
            None, // hl2_iob_cc: sender_loop takes over the IO board once running
        );
        socket.send(&packet)?;
        pre_seq = pre_seq.wrapping_add(1);
        if pre_ozy_command == 1 && pre_current_receiver == 0 {
            rotations += 1;
        }
    }

    // BUG FIX: confirmed against piHPSDR's metis_restart() (the
    // function behind BOTH a fresh connect and resuming after a stop --
    // old_protocol_run() calls it directly): `usleep(250000);` right
    // here, between the preconfig rotations and the actual Start
    // packet, with the reference's own comment explaining why ("some
    // apps have very small buffers that over-run if too much data is
    // sent... before sending a METIS start packet"). This project never
    // had this delay at all. A fresh connect's own natural human-paced
    // discovery-screen delay likely papered over its absence there, but
    // an in-app reconnect (PureSignal/Diversity's "Enable" checkbox)
    // fires the new Start moments after the OLD session's Stop with
    // nothing to fill that gap.
    thread::sleep(Duration::from_millis(250));

    // Start command: <0xEF><0xFE><0x04><Command><60 zero bytes>.
    // Command byte and packet size both confirmed against the
    // reference (metis_start) -- corrects two previously-wrong
    // guesses: this was 0x01 in a 63-byte buffer; the reference uses
    // 0x03 in a 64-byte buffer.
    let mut start_pkt = [0u8; 64];
    start_pkt[0] = 0xEF;
    start_pkt[1] = 0xFE;
    start_pkt[2] = 0x04;
    start_pkt[3] = 0x03;
    socket.send(&start_pkt)?;
    Ok(())
}

/// N2ADR HL2 IO board (github.com/jimahlstrom/HL2IOBoard): a Pico on the
/// HermesLite2's I2C bus 2 that switches amplifiers, transverters and
/// receive inputs. It can't see the radio's frequencies, so the host must
/// write them: the TX frequency (the one thing its docs call required),
/// the RX1 frequency code, and REG_RF_INPUTS (J9 as the receive input).
/// Shared between main.rs (which knows the RF frequency, transverter
/// included), sender_loop (which writes the registers) and receiver_loop
/// (which sees the presence probe's answer).
/// VFO B as TCI sees it (`vfo:0,1,...`). VFO B itself lives in the UI
/// layer (ConnectedState::vfo_b_frequency_hz, IF, with its own
/// transverter), so main.rs keeps `frequency_hz` in sync every frame, in
/// RF space like rx_frequency_hz, and applies `requested_hz` (RF, 0 =
/// nothing pending) like a VFO-B keypad entry.
#[derive(Default)]
pub struct VfoBShared {
    pub frequency_hz: AtomicU64,
    pub requested_hz: AtomicU64,
}

/// One USB read's worth of a dongle's raw samples, before any
/// decimation: standard I/Q (not this codebase's conjugated IqSample
/// convention), full scale +-32768, centred on `center_hz` -- the
/// frequency the hardware was tuned to (the dial plus
/// rtlsdr::tuning_offset_hz), as of this read.
pub struct WidebandBlock {
    pub center_hz: u32,
    pub samples: Vec<[i16; 2]>,
}

/// RTL-SDR / MSi2500: the dongle's whole stream, for consumers that
/// need more than the receiver's decimated span -- the raw IQ recorder,
/// and DATV. At most one consumer at a time; the receiver thread costs
/// nothing extra while none is attached. Never blocks the receiver: if
/// the consumer falls behind, blocks are dropped and counted.
pub struct WidebandTap {
    pub rate_hz: u32,
    sink: Mutex<Option<mpsc::SyncSender<WidebandBlock>>>,
    pub dropped_blocks: AtomicU64,
}

impl WidebandTap {
    /// Room for ~0.5 s of reads before dropping.
    const QUEUE_BLOCKS: usize = 256;

    pub(crate) fn new(rate_hz: u32) -> Arc<Self> {
        Arc::new(Self { rate_hz, sink: Mutex::new(None), dropped_blocks: AtomicU64::new(0) })
    }

    /// Replaces any existing consumer.
    pub fn attach(&self) -> mpsc::Receiver<WidebandBlock> {
        let (tx, rx) = mpsc::sync_channel(Self::QUEUE_BLOCKS);
        self.dropped_blocks.store(0, Ordering::Relaxed);
        *self.sink.lock().unwrap() = Some(tx);
        rx
    }

    pub fn detach(&self) {
        *self.sink.lock().unwrap() = None;
    }

    fn is_attached(&self) -> bool {
        self.sink.lock().unwrap().is_some()
    }

    pub(crate) fn send(&self, block: WidebandBlock) {
        let mut sink = self.sink.lock().unwrap();
        if let Some(tx) = sink.as_ref() {
            match tx.try_send(block) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    self.dropped_blocks.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => *sink = None,
            }
        }
    }
}

#[derive(Default)]
pub struct Hl2IoBoardShared {
    /// Set once the board answers the presence probe.
    pub detected: AtomicBool,
    /// TX frequency as the operator sees it (transverter RF, not IF).
    pub tx_rf_frequency_hz: AtomicU64,
    /// HL2 clock jacks (Settings -> RX, see Hl2Clock): CL1 as an
    /// external 10 MHz reference input.
    pub cl1_ext_10mhz: AtomicBool,
    /// CL2's output frequency in kHz, 0 = off.
    pub cl2_khz: AtomicU32,
    /// CL2's frequency as set in Settings -> RX, kept while CL2 is off.
    pub cl2_setting_khz: AtomicU32,
}

/// HL2 I2C bus 1, which the VersaClock 5P49V5 clock generator is on
/// (I2C address 0x6A, written as 0xD4 by Thetis); same frame layout as
/// bus 2 above. As deskHPSDR's old_protocol.c and the HL2 project's
/// hermeslite.py (write_versa5).
const HL2_I2C1_C0: u8 = 0x3C << 1;
const HL2_VERSA5_ADDR: u8 = 0x6A;

/// CL1 as a 10 MHz reference: the clock chip's PLL runs from CL1 instead
/// of the 38.4 MHz crystal, 10 MHz x 288 = 2880 MHz, and its divider
/// brings that to the AD9866's 76.8 MHz. (Register, value) pairs, as
/// Thetis-HL2 (setup.cs clockRegisterData10MhzEnable), deskHPSDR
/// (HL2CL1on) and hermeslite.py (enable_cl1_cl2_10mhz).
const HL2_CL1_10MHZ_ON: [(u8, u8); 14] = [
    (0x10, 0xc0), (0x13, 0x03), (0x10, 0x40), (0x2d, 0x01), (0x2e, 0x20), (0x22, 0x03), (0x23, 0x00),
    (0x24, 0x00), (0x25, 0x00), (0x19, 0x00), (0x1a, 0x00), (0x1b, 0x00), (0x18, 0x00), (0x17, 0x12),
];
/// Back to the crystal (the HL2's power-on setup): 38.4 MHz x 68 =
/// 2611.2 MHz. As Thetis-HL2's clockRegisterData10MhzDisable.
const HL2_CL1_10MHZ_OFF: [(u8, u8); 14] = [
    (0x10, 0xc0), (0x13, 0x00), (0x10, 0x80), (0x2d, 0x01), (0x2e, 0x10), (0x22, 0x00), (0x23, 0x00),
    (0x24, 0x00), (0x25, 0x00), (0x19, 0x00), (0x1a, 0x00), (0x1b, 0x00), (0x18, 0x40), (0x17, 0x04),
];
/// CL2 off, as Thetis-HL2's clockRegisterDataCl2Off.
const HL2_CL2_OFF: [(u8, u8); 10] = [
    (0x62, 0x5b), (0x2c, 0x00), (0x31, 0x00), (0x3d, 0x00), (0x3e, 0x00), (0x32, 0x00), (0x33, 0x00),
    (0x34, 0x00), (0x35, 0x00), (0x63, 0x00),
];
/// CL2's output frequency range, kHz (Settings -> RX).
pub const HL2_CL2_KHZ_RANGE: std::ops::RangeInclusive<u32> = 1_000..=200_000;

/// CL2 on at `khz`: its output divider from the clock chip's VCO, which
/// reaches the dividers halved -- 1305.6 MHz from the crystal, 1440 MHz
/// with CL1 as a 10 MHz reference. Divider = VCO / f: a 12-bit integer
/// (registers 0x3d-0x3e) and a fraction in units of 2^-24 placed from
/// bit 29 of a 30-bit field (0x32-0x35, the last also holding the
/// spread-spectrum enable, left off). As Thetis-HL2's ControlCl2 and
/// hermeslite.py's enable_cl2_61p44 (61.44 MHz: 21.25, fraction 0x400000).
fn hl2_cl2_on(khz: u32, cl1_ext_10mhz: bool) -> [(u8, u8); 10] {
    let vco_mhz = if cl1_ext_10mhz { 1440.0 } else { 1305.6 };
    let divider = vco_mhz * 1000.0 / khz.max(1) as f64;
    let integer = (divider as u32).min(0xfff);
    let frac = ((divider - integer as f64) * (1u32 << 24) as f64) as u32 & 0xff_ffff;
    [
        (0x62, 0x3b), // CMOS output, 3.3 V
        (0x2c, 0x00), // no aux output on clock 1
        (0x31, 0x81), // clock 2 from its divider
        (0x3d, (integer >> 4) as u8),
        (0x3e, (integer << 4) as u8),
        (0x32, (frac >> 22) as u8),
        (0x33, (frac >> 14) as u8),
        (0x34, (frac >> 6) as u8),
        (0x35, ((frac << 2) & 0xfc) as u8),
        (0x63, 0x01), // clock 2 on
    ]
}

/// Programs the HL2's clock jacks through P1's HermesLite slot, ahead of
/// the IO board's writes (see Hl2IoBoard): one register write a slot,
/// whenever the settings differ from what was last written. The HL2
/// powers up with both off, so with both left off nothing is ever sent.
/// Written once, not repeated: rewriting the clock chip makes its PLL
/// relock. REAL REQUEST (issue #20): as Thetis-HL2's "Ext 10MHz (CL1
/// Input)" and "Enable CL2 ... MHz", and deskHPSDR's CL1 switch.
#[derive(Default)]
struct Hl2Clock {
    queue: VecDeque<(u8, u8)>,
    /// What the queued and sent writes set up: CL1 on, CL2's kHz (0 off).
    applied: (bool, u32),
}

impl Hl2Clock {
    fn next_cc(&mut self, cl1_ext_10mhz: bool, cl2_khz: u32) -> Option<(u8, u8, u8, u8, u8)> {
        if self.queue.is_empty() && (cl1_ext_10mhz, cl2_khz) != self.applied {
            let cl1_changed = cl1_ext_10mhz != self.applied.0;
            if cl1_changed {
                self.queue.extend(if cl1_ext_10mhz { HL2_CL1_10MHZ_ON } else { HL2_CL1_10MHZ_OFF });
            }
            // CL2's divider depends on the VCO, so it's set again when
            // CL1 changes too.
            if cl2_khz != 0 {
                self.queue.extend(hl2_cl2_on(cl2_khz, cl1_ext_10mhz));
            } else if self.applied.1 != 0 {
                self.queue.extend(HL2_CL2_OFF);
            }
            if cl1_changed || cl2_khz != self.applied.1 {
                eprintln!(
                    "HL2 clocks: CL1 {}, CL2 {}",
                    if cl1_ext_10mhz { "10 MHz reference in" } else { "off" },
                    if cl2_khz == 0 { "off".to_string() } else { format!("{:.3} MHz out", cl2_khz as f64 / 1000.0) }
                );
            }
            self.applied = (cl1_ext_10mhz, cl2_khz);
        }
        let (reg, val) = self.queue.pop_front()?;
        Some((HL2_I2C1_C0, HL2_I2C_WRITE, 0x80 | HL2_VERSA5_ADDR, reg, val))
    }
}

/// HL2 I2C tunnel: C&C address 0x3D (I2C bus 2) in C0, plus C0 bit 7
/// ("RQST") to make the gateware answer. C1 0x06 writes, 0x07 reads; C2
/// is 0x80 | the 7-bit I2C address. Byte layout matches deskHPSDR's
/// old_protocol.c and the HL2 protocol wiki.
const HL2_I2C2_C0: u8 = 0x3D << 1;
const HL2_I2C_RQST: u8 = 0x80;
const HL2_I2C_WRITE: u8 = 0x06;
const HL2_I2C_READ: u8 = 0x07;
/// The board's Pico.
const HL2_IOB_ADDR: u8 = 0x1D;
/// The board's hardware-version chip, answered even if the Pico isn't
/// running: reads back 0xF1 (0xF in the top nibble, version below).
const HL2_IOB_VERSION_ADDR: u8 = 0x41;
const HL2_IOB_REG_TX_FREQ_BYTE4: u8 = 0; // MSB; registers 1-3 follow, 4 is the LSB
const HL2_IOB_REG_CONTROL: u8 = 5;
const HL2_IOB_REG_RF_INPUTS: u8 = 11;
const HL2_IOB_REG_FCODE_RX1: u8 = 13;
/// Presence probe cadence while undetected, in HL2 slots (~30 ms each).
const HL2_IOB_PROBE_EVERY: u8 = 32;

/// The IO board's one-byte frequency code (its n2adr_lib hertz2fcode):
/// a log scale coarse enough to pick a band, 0 meaning "not set".
fn hl2_iob_fcode(hz: u64) -> u8 {
    if hz == 0 {
        0
    } else if hz < 20_000 {
        1
    } else if hz > 270_000_000_000 {
        255
    } else {
        (0.5 + 15.47 * (hz as f64 / 18748.1).ln()) as u8
    }
}

/// Whether a P1 reply frame's C0-C4 is the IO board's version chip
/// answering the presence probe: an I2C ACK frame (C0 bit 7) for address
/// 0x3D carrying the 0xF? version byte (deskHPSDR checks all four for 0xF1).
fn hl2_iob_probe_answered(c: &[u8]) -> bool {
    c[0] & 0x80 != 0 && (c[0] & 0x7E) >> 1 == 0x3D && c[1..5].iter().all(|&b| b & 0xF0 == 0xF0 && b == c[1])
}

/// Walks the IO board's register writes through P1's HermesLite slot
/// (rotation command 11, normally the 0x2E PTT-hang/TX-latency write).
/// Until the board is detected, every HL2_IOB_PROBE_EVERY-th slot probes
/// for it. Once detected: one REG_CONTROL reset (its registers outlive
/// whatever program set them last), then a repeating cycle of 0x2E, the
/// five TX frequency bytes (LSB last -- that write latches the rest),
/// REG_RF_INPUTS and REG_FCODE_RX1. Writes are re-sent every cycle
/// (~250 ms) rather than on change, so a lost UDP packet heals itself.
#[derive(Default)]
struct Hl2IoBoard {
    step: u8,
    probe_countdown: u8,
    reset_sent: bool,
}

impl Hl2IoBoard {
    /// C0-C4 for this HermesLite slot, or None for the normal 0x2E write.
    fn next_cc(&mut self, detected: bool, tx_hz: u64, rx_hz: u64, rf_inputs: u8) -> Option<(u8, u8, u8, u8, u8)> {
        let write = |reg: u8, val: u8| Some((HL2_I2C2_C0, HL2_I2C_WRITE, 0x80 | HL2_IOB_ADDR, reg, val));
        if !detected {
            if self.probe_countdown == 0 {
                self.probe_countdown = HL2_IOB_PROBE_EVERY;
                return Some((HL2_I2C2_C0 | HL2_I2C_RQST, HL2_I2C_READ, 0x80 | HL2_IOB_VERSION_ADDR, 0, 0));
            }
            self.probe_countdown -= 1;
            return None;
        }
        if !self.reset_sent {
            self.reset_sent = true;
            return write(HL2_IOB_REG_CONTROL, 1);
        }
        let step = self.step;
        self.step = if step >= 7 { 0 } else { step + 1 };
        match step {
            1..=5 => {
                let byte = 5 - step; // 4 (MSB) down to 0 (LSB)
                write(HL2_IOB_REG_TX_FREQ_BYTE4 + step - 1, (tx_hz >> (8 * byte as u32)) as u8)
            }
            6 => write(HL2_IOB_REG_RF_INPUTS, rf_inputs),
            7 => write(HL2_IOB_REG_FCODE_RX1, hl2_iob_fcode(rx_hz)),
            _ => None,
        }
    }
}

/// Builds one full P1 packet (general-control frame + whichever C&C
/// register is currently up in the rotation), advancing `ozy_command`
/// and `current_receiver` exactly as the confirmed reference does.
/// Shared between the pre-start "send two full rotations" sequence in
/// start_protocol1 and the ongoing sender_loop, so both send identical
/// packet content rather than two slightly-different implementations
/// drifting apart over time.
#[allow(clippy::too_many_arguments)]
fn p1_build_packet(
    seq: u32,
    ozy_command: &mut u8,
    current_receiver: &mut u8,
    receivers: u8,
    frequency_hz: u32,
    // See RadioSession::tx_frequency_hz's doc comment -- the value
    // actually programmed into command 1 (TX frequency) below, distinct
    // from `frequency_hz` (RX0/dial) so CTUN can be honored for TX.
    tx_frequency_hz: u32,
    // Raw RX/TX antenna port selections (0=ANT1, 1=ANT2, 2=ANT3, 3=EXT1,
    // 4=EXT2, 5=XVTR -- see AntennaMask's doc comment in main.rs). Passed
    // as a pair, not pre-resolved by mox_on like most other per-mode
    // values in this function, because the general-control register's
    // antenna encoding below needs BOTH simultaneously: rx_antenna_val
    // picks the EXT1/EXT2/XVTR/BYPASS routing bits while receiving, but
    // tx_antenna_val (clamped to 0-2) is also needed as the ANT1/2/3
    // relay-position fallback in that same case -- see the antenna
    // section's own doc comment below for why.
    rx_antenna_val: u32,
    tx_antenna_val: u32,
    // True for Orion2-family boards (ANAN-7000/7000DLE/8000/8000DLE) --
    // selects the ANAN7000_RX_SELECT bit layout for EXT1/EXT2/XVTR
    // routing, confirmed against piHPSDR's new_protocol.c AND
    // old_protocol.c (identical `device == *_ORION2` gate in both, this
    // board family supports EXT1/EXT2/XVTR on either protocol).
    is_orion2: bool,
    // See RadioSession::new_pa_board's doc comment -- only meaningful for
    // non-Orion2 Hermes/Angelia/Orion boards (the ANAN-10/100/200 family,
    // which shipped with two incompatible PA board revisions); ignored
    // when is_orion2 is true (that family is never ambiguous this way).
    new_pa_board: bool,
    tx_power_watts_val: u32,
    pa_gain_db: f32,
    sample_rate_hz: u32,
    mox_on: bool,
    is_hermes_lite: bool,
    // See RadioSession::hl2_ak4951_codec's doc comment. Only consulted
    // for command 4's C3 byte below (forces the codec-present/dither
    // bit) -- the RX-audio-vs-zeros decision itself is made by the
    // caller (see sender_loop's own send_rx_audio computation), not
    // here.
    hl2_ak4951_codec: bool,
    disable_pa: bool,
    // See RadioSession::filter_board's doc comment. Only consulted for
    // command 3's C2 byte below (Apollo's tuner-enable bits) and
    // command 4's C3 byte (Charly25's repurposed LT2208_GAIN_ON bit,
    // gated additionally on charly25_preamp1) -- confirmed against
    // piHPSDR's old_protocol.c (filter_board==APOLLO/CHARLY25 branches
    // at those exact two commands; P1 has no "Alex enable" concept at
    // all, Alex's own antenna/attenuation bits elsewhere in this
    // function are sent unconditionally regardless of this value).
    filter_board: u8,
    // See ConnectedState's own Charly25 doc comment in main.rs --
    // Charly25 repurposes the normal preamp/dither wire bits as two
    // cascaded +18dB gain stages; this is the first of those two
    // (LT2208_GAIN_ON, command 4's C3 byte). Ignored unless
    // filter_board == FILTER_BOARD_CHARLY25.
    charly25_preamp1: bool,
    // Second Charly25 stage -- see this function's own C3-byte doc
    // comment (command 4) for why this repurposes LT2208_DITHER_ON
    // (0x08) rather than a generic dither setting.
    charly25_preamp2: bool,
    // See RadioSession::tune_active's doc comment. HermesLite2-only
    // (see this function's own HermesLite2 branch below) -- ignored
    // entirely for every other board.
    tune_active: bool,
    // See RadioSession::cw_keyer/cw_mode_active's doc comments -- used
    // by commands 5/7/8 below.
    cw_keyer: CwKeyerValues,
    cw_mode_active: bool,
    // See RadioSession::oc_rx/oc_tx's doc comments -- resolved masks
    // (bits 0-6 = OC1-OC7), used raw here (this project has no per-band
    // config infrastructure for P1 yet elsewhere -- see this function's
    // own module doc comment -- but OC is simple enough to wire
    // directly from main.rs's per-frame resolution regardless).
    oc_rx: u8,
    oc_tx: u8,
    rx_attenuation: u8,
    ps_tx_attenuation: u8,
    num_adcs: u8,
    extra_frequencies_hz: &[Arc<AtomicU32>],
    // Diversity: wire 0's (main) ADC assignment, and each extra wire's
    // (index 0 = wire 1, etc.) -- see command 6/0x1C's own doc comment
    // below for the byte layout and the prerequisite-bug context.
    adc: &Arc<AtomicU32>,
    extra_adcs: &[Arc<AtomicU32>],
    // Diversity: when true, wire 1 is the reserved ADC1 aux feed -- its
    // RX frequency (command 2) tracks the main frequency directly
    // instead of its own independent extra_frequencies_hz entry, and
    // its ADC (command 6) is forced to 1 regardless of extra_adcs[0].
    diversity_enabled: bool,
    tx_iq: &Mutex<VecDeque<f32>>,
    // See fill_tx_payload's own doc comment -- paces TX IQ against the
    // fixed-48kHz-vs-variable-slot-cadence mismatch (the same class of
    // issue RxAudioPacer handles for the RX-audio-to-radio direction,
    // though that one now paces by a real wall-clock deadline instead
    // of this kind of ratio -- see its own doc comment for why this
    // side wasn't changed to match: TX IQ pacing is a separate, still-
    // open issue, not part of the report this fixed).
    tx_iq_pacer: &mut TxIqPacer,
    tx_iq_slots_per_sample: f64,
    // PureSignal: command 10 (0x24)'s C2 bit 0x40 -- see that command's
    // own doc comment below for what it does and why it matters.
    puresignal_enabled: bool,
    rx_audio: &Mutex<VecDeque<(f32, f32)>>,
    // Already resolved by the caller (not mox_on, not is_hermes_lite,
    // and the live setting itself) -- see
    // RadioSession::send_rx_audio_to_radio's doc comment.
    send_rx_audio: bool,
    rx_audio_pacer: &mut RxAudioPacer,
    // See RadioSession::mic_ptt_enabled/mic_bias_enabled/mic_ptt_on_tip's
    // doc comments.
    mic_ptt_enabled: bool,
    mic_bias_enabled: bool,
    mic_ptt_on_tip: bool,
    // HermesLite2 IO board writes for this packet's HermesLite slot, if
    // it carries one -- see Hl2IoBoard. None everywhere but sender_loop.
    hl2_iob_cc: Option<(u8, u8, u8, u8, u8)>,
) -> [u8; PACKET_SIZE] {
    // MOX/PTT bit: inferred to be C0's bit 0 on both frames, based
    // on every register value used elsewhere in this file (0x00,
    // 0x04, ...) already being even -- i.e. bit 0 has never been
    // meaningfully used for register selection, which is
    // consistent with (but not confirmed as) it being a separate
    // MOX flag orthogonal to the register address in bits 7:1.
    // Corroborated by public HPSDR/HL2 docs, not yet verified
    // against your old_protocol.c -- flag if this differs.
    let mox_bit: u8 = if mox_on { 0x01 } else { 0x00 };

    // BUG FIX for a real report: HermesLite2's C1 drive byte is NOT a
    // smooth linear/log DAC value like standard Hermes/Metis/Angelia
    // boards -- confirmed against piHPSDR's radio_calc_drive_level
    // (radio.c, DEVICE_HERMES_LITE2 branch): the byte only selects one
    // of 16 discrete hardware-attenuator steps spanning just -7.5dB to
    // 0dB (encoded as 0,16,32,...,240), with any finer/lower-power
    // control coming from scaling the outgoing TX IQ SAMPLE amplitude
    // digitally instead (piHPSDR's drive_scale, applied to
    // iq_output_buffer post-ALC in transmitter.c). Sending
    // drive_byte_for_watts's continuous byte straight to C1, as this
    // project previously did for every Hermes-family board including
    // this one, means most of that byte's computed dynamic range below
    // the top step collapses onto the SAME actual attenuation --
    // exactly matching a real report (5W slider calibrated to read 5W,
    // but 3W/1W/0W measured ~4.3W/~2W/~1.2W: the -7.5dB floor alone is
    // only a ~5.6x reduction, nowhere near enough range for "0W" to
    // mean silence). hl2_drive_level_and_scale ports piHPSDR's exact
    // threshold table/constants; tx_drive_scale is applied to tx_iq
    // samples in fill_tx_payload below, 1.0 (no-op) for every other
    // board.
    let drive_level = drive_byte_for_watts(tx_power_watts_val as f32, pa_gain_db);
    let (c1_drive, tx_drive_scale) =
        if is_hermes_lite { hl2_drive_level_and_scale(drive_level) } else { (drive_level, 1.0f32) };

    let mut packet = [0u8; PACKET_SIZE];
    packet[0] = 0xEF;
    packet[1] = 0xFE;
    packet[2] = 0x01;
    packet[3] = EP_COMMAND_AUDIO;
    packet[4..8].copy_from_slice(&seq.to_be_bytes());

    // USB frame 1: always register 0 (general control).
    //
    // C4 confirmed against a working reference (rustyHPSDR):
    // previously hardcoded to 0x00 here, which meant the radio was
    // NEVER told the actual receiver count at all -- a real bug,
    // not just a missing nicety, since the receiver count directly
    // determines the byte stride of the interleaved IQ stream the
    // radio sends back. Duplex (bit 2) is unconditionally set in
    // the reference.
    let c1 = sample_rate_code(sample_rate_hz);

    // Antenna selection: C3 bits 5-7 route Ext1/Ext2/XVTR-in to RX1
    // (BYPASS-style relay boards) or select the Orion2-family "master RX
    // select" bit, C4 bits 0-1 pick which of ANT1/2/3 the relay sits on
    // (or, on a "new PA board" Hermes/Angelia/Orion unit using Ext/XVTR,
    // disconnects ANT1/2/3 entirely) -- both confirmed against piHPSDR's
    // old_protocol.c (general-control-register case, immediately before
    // its own `output_buffer[C4]=0x04` duplex write). Ext1/Ext2/XVTR are
    // RX-only in the reference (TX always uses a plain ANT1/2/3 relay
    // position, matching this project's own Settings -> Antenna UI,
    // which only ever offers TX EXT/XVTR -- so tx_antenna_val is always
    // 0-2 here), and are meaningfully different per board family:
    // Orion2-class boards use a distinct "master select" bit unrelated to
    // Hermes/Angelia/Orion's two incompatible PA board revisions (the
    // `new_pa_board` setting -- see its own doc comment), which this
    // project has no way to auto-detect. Harmless (no-op) on any board
    // without a physical Alex front end, same as PA Calibration/Open
    // Collector.
    let ext_xvtr_selector = if mox_on { tx_antenna_val } else { rx_antenna_val };
    const EXT1: u8 = 0x40; // C3 bit 6
    const EXT2: u8 = 0x20; // C3 bit 5
    const XVTR: u8 = 0x60; // C3 bits 5+6 (EXT1|EXT2 together)
    const BYPASS: u8 = 0x80; // C3 bit 7 -- old (non-Orion2, non-new-PA-board) relay boards only
    let c3: u8 = match ext_xvtr_selector {
        // EXT2 on an Orion2-family board (ANAN-7000/8000/DLE) is
        // physically aliased to the SAME jack/bit as EXT1 -- confirmed
        // against piHPSDR's new_protocol.c ("EXT2 with ANAN-7000: does
        // not exist, use EXT1"), not a bug here.
        3 | 4 if is_orion2 => EXT1,
        3 if new_pa_board => EXT1,
        4 if new_pa_board => EXT2,
        3 => EXT1 | BYPASS,
        4 => EXT2 | BYPASS,
        5 if is_orion2 => XVTR,
        5 if new_pa_board => XVTR,
        5 => XVTR | BYPASS,
        _ => 0x00,
    };
    let mut c4: u8 = 0x04; // Duplex -- confirmed always set
    c4 |= if ext_xvtr_selector > 2 {
        // Using Ext1/Ext2/XVTR for RX: the ANT1/2/3 relay position is
        // either left on the TX antenna's own choice (harmless on most
        // boards, since that relay isn't in the EXT/XVTR signal path
        // anyway) or explicitly disconnected on a "new PA board" unit,
        // whose physical relay wiring does conflict -- see piHPSDR's own
        // "this happens only with the new pa board... here we have to
        // disconnect ANT1,2,3" comment.
        if new_pa_board { 0x03 } else { tx_antenna_val.min(2) as u8 }
    } else {
        ext_xvtr_selector as u8 // 0/1/2 = ANT1/2/3, matches C4 bits 0-1 directly
    };
    c4 |= (receivers.max(1) - 1) << 3;
    // BUG FIX (diversity): bit 7 was never set at all. Confirmed against
    // piHPSDR's old_protocol.c: `output_buffer[C4] |= 0x80;` whenever
    // diversity_enabled, with the comment "used to phase-synchronize RX1
    // and RX2 on some boards and enforces that the RX1 and RX2
    // frequencies are the same." Without it the radio has no signal that
    // the two DDCs it's now streaming need to stay synchronized -- a
    // very plausible cause for a real report of the radio going
    // completely silent (confirmed via packet capture: host keeps
    // sending correctly-paced packets, radio stops replying entirely)
    // roughly a second into 2-receiver P1 streaming, independent of
    // sample rate.
    if diversity_enabled {
        c4 |= 0x80;
    }
    // Open Collector outputs -- C2 of the general (C0=0) packet.
    // Confirmed against piHPSDR's old_protocol.c: `output_buffer[C2] |=
    // (rxband|txband)->OCrx/OCtx << 1` (bit 0 unused, OC1-OC7 in bits
    // 1-7). Resolved by main.rs's per-frame OC block (oc_tx already has
    // any active Tune mask ORed in), same rx/tx split as everything
    // else in this function that depends on mox_on.
    let oc_byte = (if mox_on { oc_tx } else { oc_rx }) << 1;
    let mut frame0 = build_usb_frame(0x00 | mox_bit, c1, oc_byte, c3, c4);

    // USB frame 2: the rotating command. Ported directly from the
    // reference where this project has equivalent state to feed
    // it (frequency, mox, receivers, drive); fixed/inert defaults
    // where it doesn't (CW keyer, mic bias, per-band LO
    // offset/attenuation, per-receiver ADC assignment) -- flagged
    // per-command below, not silently guessed.
    // Frequency calibration: see FREQ_CORRECTION.
    let freq = corrected_hz(frequency_hz) as i32;
    let tx_freq = corrected_hz(tx_frequency_hz) as i32;
    let (c0b, c1b, c2b, c3b, c4b) = match *ozy_command {
        1 => {
            // TX frequency. Still no independent split-VFO control (no
            // way to set a TX frequency other than by CTUN-ing) -- but
            // when CTUN is on, this follows the CTUN frequency rather
            // than staying parked at RX0's dial frequency, so PTT
            // transmits where you're actually listening. See
            // RadioSession::tx_frequency_hz's doc comment. No per-band
            // LO offset applied (not tracked here).
            (0x02, (tx_freq >> 24) as u8, (tx_freq >> 16) as u8, (tx_freq >> 8) as u8, tx_freq as u8)
        }
        2 => {
            // RX frequency for current_receiver. ROOT CAUSE FIX:
            // this previously sent the SAME frequency_hz for every
            // receiver index regardless of which one c0's register
            // address actually pointed at -- the cycling logic
            // itself was already correct (confirmed against the
            // reference), it just had no per-receiver frequency
            // source to pull from yet, so every receiver beyond the
            // first was silently retuned to the main frequency on
            // every single cycle. Now pulls each extra receiver's
            // own tracked frequency (extra_frequencies_hz, index 0 =
            // the second receiver overall), matching how Protocol 2
            // already gives each DDC its own independent VFO.
            let rx_index = *current_receiver;
            let c0 = 0x04 + (rx_index * 2);
            *current_receiver += 1;
            if *current_receiver >= receivers.max(1) {
                *current_receiver = 0;
            }
            let rx_freq = if rx_index == 0 || (diversity_enabled && rx_index == 1) {
                // Diversity's reserved wire 1 (ADC1 aux feed) is never
                // independently tunable -- it must stay locked to the
                // main frequency for the two ADCs' IQ to combine
                // meaningfully. See this function's diversity_enabled
                // doc comment.
                freq
            } else {
                extra_frequencies_hz
                    .get(rx_index as usize - 1)
                    .map(|f| corrected_hz(f.load(Ordering::Relaxed)) as i32)
                    .unwrap_or(freq)
            };
            (c0, (rx_freq >> 24) as u8, (rx_freq >> 16) as u8, (rx_freq >> 8) as u8, rx_freq as u8)
        }
        3 => {
            // Drive level (while transmitting) + mic boost. Confirmed
            // against the reference: computed from a desired power
            // target (watts) via a dBm/DAC-voltage calibration curve --
            // see p1_drive_byte_for_watts's doc comment. An earlier
            // version of this file sent the UI's 0-255 value directly
            // as a raw byte (correct for P2's confirmed-linear byte
            // 345, but not what P1 actually expects), which very
            // plausibly explains persistent "0 watts" TX output even
            // with a nonzero drive setting. Mic boost: see MIC_BOOST.
            // `c1_drive` (computed once above, before this
            // match, since fill_tx_payload below needs the paired
            // tx_drive_scale regardless of which C&C register is
            // active this packet) is HL2's quantized 16-step
            // attenuator byte -- see that computation's own doc
            // comment.
            let c1 = if mox_on {
                c1_drive
            } else {
                0x00
            };
            // HermesLite/HermesLite2's REAL PA-enable mechanism,
            // confirmed against piHPSDR's old_protocol.c (case 3,
            // the DEVICE_HERMES_LITE2 block): C2 bit 3 (0x08) is what
            // actually enables the PA on this board -- NOT the C4
            // byte in command 0x14 below (an earlier attempt touched
            // that instead, based on a DIFFERENT HL2-specific block
            // in the same reference for command 0x14; both blocks
            // are real, but 0x14's C4 controls an extended RX-gain
            // range, not PA enable, so it alone didn't fix TX output).
            // C2/C3/C4 are also explicitly zeroed for HL2 here
            // (piHPSDR's comment: "do not set any Apollo/Alex bits"),
            // since those bits mean something else on this board than
            // on standard Hermes-family hardware. Sent unconditionally
            // (not gated on mox_on) to match how this board's PA
            // enable works in the reference (a persistent "PA
            // enabled" mode, not a per-transmission key) and this
            // project's existing P2 "enable PA" fix, which is also
            // unconditional -- except now also gated on !disable_pa
            // (see RadioSession::disable_pa's doc comment), matching
            // piHPSDR's own `pa_enabled && !txband->disablePA` check at
            // this exact bit (old_protocol.c).
            //
            // ROOT CAUSE FIX for a real report (HL2, Tune button stuck
            // around 1.4W regardless of TX Power/PA Calibration/Tune %
            // settings -- none of which touch anything but this
            // register's C1 drive byte, so a fixed low ceiling
            // independent of C1 pointed at a firmware-side limit, not a
            // calibration problem): piHPSDR's own HL2 block ALSO sets
            // bit 4 (0x10) whenever `transmitter->tune` is active
            // ("ADDR=0x09 bit 20 follows TUNE state", old_protocol.c) --
            // this project had no equivalent bit at all, so the HL2
            // firmware never learned Tune was active and evidently
            // limited output as if it wasn't (plausibly a duty-cycle/
            // continuous-carrier safety limit that a real SSB/CW signal
            // wouldn't hit, but Tune's steady tone would). NOT set for
            // two-tone (a separate, distinct flag in the reference too --
            // only `tune` gets this bit).
            let (c2, c3, c4) = if is_hermes_lite {
                let mut c2 = 0x00;
                if !disable_pa {
                    c2 |= 0x08;
                }
                if tune_active && HL2_ATU_TUNE.load(Ordering::Relaxed) {
                    c2 |= 0x10;
                }
                (c2, 0x00, 0x00)
            } else if filter_board == FILTER_BOARD_APOLLO {
                // Confirmed against piHPSDR's old_protocol.c (command
                // 0x12's C2 byte): 0x2C is sent unconditionally once
                // Apollo is selected (bits 2/3/5 -- enables the Apollo
                // PA/ATU combo's own control logic), with bit 4 (0x10)
                // additionally ORed in only while Tune is active. Not
                // gated on mox_on -- matches the reference exactly,
                // same "persistent enable, not per-transmission" shape
                // as HL2's PA-enable bit just above.
                let mut c2 = 0x2C;
                if tune_active {
                    c2 |= 0x10;
                }
                (c2, 0x00, 0x00)
            } else {
                (0x00, 0x00, 0x00)
            };
            let c2 = if !is_hermes_lite && MIC_BOOST.load(Ordering::Relaxed) { c2 | 0x01 } else { c2 };
            (0x12, c1, c2, c3, c4)
        }
        4 => {
            // Mic bias/PTT-source config (C1) and RX/TX
            // attenuation (C4).
            //
            // C1 bits confirmed against piHPSDR's old_protocol.c
            // (command-4 case) and radio_menu.c (exact UI labels/
            // semantics) -- see RadioSession::mic_ptt_enabled/
            // mic_bias_enabled/mic_ptt_on_tip's doc comments. Live,
            // user-configurable settings (Settings -> TX, standard
            // Angelia/Orion/Orion2 boards -- matching piHPSDR's own UI
            // gating, though the wire encoding itself isn't board-
            // gated, same as ps_tx_attenuation). Default false/false/
            // false (PTT disabled, bias off, PTT-on-Ring) matches both
            // piHPSDR's own defaults and this project's prior hardcoded
            // "always 0x40, no mic PTT" behavior, so existing setups
            // see zero behavior change until this is explicitly turned
            // on.
            //
            // BUG FIX: an earlier session's "ROOT CAUSE FIX" claimed
            // piHPSDR sends 0x3F (all attenuator bits set) here while
            // transmitting, and that this magic value is what actually
            // enables the PA -- that was a misreading. Direct source
            // inspection of old_protocol.c's real command-4 case shows
            // no such thing: the standard (non-HermesLite,
            // !have_rx_gain) branch is `output_buffer[C4] = 0x20 |
            // (transmitter->attenuation & 0x1F)` while transmitting --
            // the SAME 0x20-enable-bit-plus-attenuation shape as
            // receiving, just a different attenuation source. The only
            // real `0x3F` in that file is a completely different byte
            // (command 5/0x16's C1, the SECOND ADC's attenuator on
            // 2-ADC boards) -- conflating the two was the bug. This
            // project has no separate TX-attenuation setting, so reuses
            // RadioSession::rx_attenuation for both cases, removing the
            // mox_on-dependent branch entirely for standard boards.
            //
            // ROOT CAUSE FIX (RX case, still valid): this was hardcoded
            // to a fixed 0x20 (0dB, no attenuation) regardless of
            // `rx_attenuation` -- confirmed via real hardware testing
            // (ANAN-100D/Angelia on a real HF antenna) that 0dB causes
            // genuine front-end overload from ordinary band signals.
            // piHPSDR's own reference for this byte while receiving is
            // `0x20 | ((int)adc[0].gain & 0x1F)` -- a real,
            // user-configured value, not a constant.
            //
            // HermesLite/HermesLite2 repurpose this byte entirely for a
            // completely different control, "RX Gain" -- see
            // RadioSession::rx_attenuation's own doc comment for the
            // real dB range/semantics and why the SAME field stores
            // both boards' values. bit 6 (0x40) flags "this is a
            // HermesLite gain value", bits 0-5 the wire-space 0-60
            // value. ROOT CAUSE FIX: this was hardcoded to a fixed 0x40
            // (wire value 0, i.e. -12dB / maximum attenuation) with no
            // UI at all -- a real report (RX Gain control expected,
            // same as other HPSDR radios' RX Attenuation) plus direct
            // inspection of piHPSDR's old_protocol.c/sliders.c showed
            // this is meant to be a live, user-adjustable value, not a
            // constant, exactly mirroring the standard-board case just
            // above.
            let c4: u8 = if is_hermes_lite {
                0x40 | (rx_attenuation & 0x3F)
            } else {
                0x20 | (rx_attenuation & 0x1F)
            };
            let mut c1 = 0u8;
            if !mic_ptt_enabled {
                c1 |= 0x40;
            }
            if mic_bias_enabled {
                c1 |= 0x20;
            }
            if mic_ptt_on_tip {
                c1 |= 0x10;
            }
            // See RadioSession::hl2_ak4951_codec's doc comment -- the
            // addon board's gateware uses this bit (LT2208_DITHER_ON,
            // 0x08 -- otherwise a real ADC dither-generator control this
            // project doesn't implement) as its own "codec present"
            // flag, ported directly from deskhpsdr's old_protocol.c.
            let mut c3: u8 = if is_hermes_lite && hl2_ak4951_codec { 0x08 } else { 0x00 };
            // Charly25 (a RedPitaya-based board, unrelated to
            // HermesLite): confirmed against piHPSDR's old_protocol.c
            // -- `LT2208_GAIN_ON` (0x04) is ORed into this same C3 byte
            // whenever Charly25 is selected AND its first preamp stage
            // is on, gated there on `active_receiver->preamp`. This
            // project has no generic per-receiver preamp concept, so
            // charly25_preamp1 (Settings -> Open Collector, only shown
            // for this board) stands in for that same check -- see
            // ConnectedState's own Charly25 doc comment in main.rs for
            // why this project repurposes it as a dedicated Charly25
            // control rather than inventing a generic preamp toggle no
            // other board here currently uses.
            if filter_board == FILTER_BOARD_CHARLY25 && charly25_preamp1 {
                c3 |= 0x04;
            }
            // Second Charly25 stage: piHPSDR drives this off the SAME
            // `active_receiver->dither` flag/LT2208_DITHER_ON bit every
            // board sends unconditionally when dither is on (no
            // filter_board gate on their side at all) -- on real
            // Charly25 hardware that GPIO line is simply wired to a
            // second +18dB preamp stage instead of real ADC dithering.
            // Since this project has no generic dither bit to repurpose
            // (0x08 above is reserved for hl2_ak4951_codec's unrelated
            // "codec present" flag, and the two boards can't be
            // selected simultaneously), gate this directly on
            // charly25_preamp2 instead of a nonexistent generic dither
            // setting.
            if filter_board == FILTER_BOARD_CHARLY25 && charly25_preamp2 {
                c3 |= 0x08;
            }
            (0x14, c1, 0x00, c3, c4)
        }
        5 => {
            // CW keyer settings (C2-C4) -- this project has no CW
            // keyer, so all inert/off.
            //
            // piHPSDR's old_protocol.c (case 5) shows that on 2-ADC
            // boards (Angelia, Orion, Orion2) C1 is the SECOND ADC's
            // step attenuator, and bit 5 (0x20, "Att enable") "must be
            // set all the time" regardless of whether the second ADC
            // is actually in use. This project previously left C1
            // hardcoded to 0x00 unconditionally -- an unconfigured
            // second-ADC attenuator circuit was the confirmed real
            // cause of a persistent comb-pattern spectrum + sawtooth-
            // sounding audio on ANAN-100D/Angelia (fixed by always
            // setting the enable bit, at 0dB, below).
            //
            // BUG FIX: a later pass wrongly flattened this to an
            // unconditional 0x20 in every case, based on a (correct)
            // observation that command 4/0x14's C4 byte does NOT use
            // 0x3F while transmitting -- but conflated that with THIS
            // byte, which per the same reference DOES: `if
            // (isTransmitting()) { output_buffer[C1] = 0x3F; }` (max
            // attenuation, "to protect the second ADC from strong
            // signals"). Confirmed via a real packet capture of
            // piHPSDR driving this exact radio with PureSignal active:
            // C1 reads 0x3F throughout the TX+PS session, never 0x20.
            // RX5 (this board family's TX-feedback receiver, see
            // ps_feedback_config) very plausibly taps this second ADC
            // -- sending 0dB instead of the expected max attenuation
            // during TX would let the TX-feedback signal run far
            // hotter into that ADC than intended, quite possibly
            // clipping it and corrupting exactly the kind of curve fit
            // PureSignal's calibration depends on. See the PureSignal
            // plan doc's real-hardware-findings section.
            let c1: u8 = if num_adcs == 2 {
                if mox_on { 0x3F } else { 0x20 }
            } else {
                0x00
            };
            // C3/C4: CW keyer speed/mode/weight -- see
            // RadioSession::cw_keyer's doc comment. Sent unconditionally
            // (not gated on cw_mode_active), same "always sent, only
            // meaningful while the radio's own CW-enable bit -- command
            // 7's C1 bit0 below -- is set" convention as tx_power_watts.
            // Byte layout confirmed against piHPSDR's old_protocol.c
            // (command 5 case): `output_buffer[C3] = cw_keyer_speed |
            // (cw_keyer_mode<<6); output_buffer[C4] = cw_keyer_weight |
            // (cw_keyer_spacing<<7);` -- C2's reversed-paddles bit and
            // C4's spacing bit aren't exposed as settings yet (left at
            // their reference defaults, both off).
            let c3 = (cw_keyer.speed_wpm as u8 & 0x3F) | ((cw_keyer.mode as u8 & 0x3) << 6);
            let c4 = cw_keyer.weight as u8 & 0x7F;
            (0x16, c1, 0x00, c3, c4)
        }
        6 => {
            // Per-receiver ADC assignment (C1), 2 bits per wire index:
            // adc[chan] << (2*chan) -- confirmed against piHPSDR's
            // old_protocol.c (command 6/0x1C case): `output_buffer[C1] |=
            // (receiver[0]->adc<<(2*rx1channel));` etc, gated on
            // `n_adc > 1` (this project only ever has 1 or 2 ADCs, so
            // `num_adcs == 2` is the equivalent gate already used for
            // command 5/0x16's neighboring C1 attenuator byte above).
            //
            // BUG FIX: this was hardcoded to 0x00 -- i.e. every wire
            // always read as ADC0 regardless of what the "Add Receiver"
            // ADC dropdown (extra_adcs) was actually set to, a silent
            // no-op on Protocol 1 (Protocol 2's equivalent,
            // p2_ddc_specific_packet, already did this correctly). Found
            // while implementing diversity, which requires wire 1 to
            // really land on ADC1 to have any effect at all.
            //
            // Diversity: piHPSDR fixes wire 1 to ADC1 unconditionally
            // while diversity is enabled ("use ADC0 for RX1 and ADC1 for
            // RX2 (fixed setting)"), overriding whatever extra_adcs[0]
            // would otherwise say -- matched here the same way.
            let c1: u8 = if num_adcs == 2 {
                let mut bits = adc.load(Ordering::Relaxed) & 0x3; // wire 0, bits 0-1
                // BUG FIX: forcing wire 1 to ADC1 used to happen only
                // inside the extra_adcs loop below, which the preconfig
                // handshake (p1_send_preconfig_and_start) always calls
                // with an EMPTY extra_adcs slice -- so wire 1's bit
                // never actually got set during that critical
                // two-rotations-plus-Start sequence, only afterward once
                // the ongoing sender_loop took over. Forced here
                // unconditionally instead, independent of extra_adcs'
                // length, so it's present from the very first packet of
                // the handshake -- a real, plausible reason the radio
                // was still going silent ~1s in even after the C4 sync
                // bit fix: the FPGA may only latch dual-DDC ADC routing
                // at Start time, not on every packet afterward.
                if diversity_enabled {
                    bits |= 1 << 2; // wire 1 (chan=1), bits 2-3 = ADC1
                }
                for (i, a) in extra_adcs.iter().enumerate() {
                    let chan = i + 1; // wire index (extra_adcs[0] = wire 1)
                    if chan > 3 {
                        break; // only 2 bits/channel fit in one byte (4 channels)
                    }
                    if diversity_enabled && chan == 1 {
                        continue; // already forced above
                    }
                    bits |= (a.load(Ordering::Relaxed) & 0x3) << (2 * chan);
                }
                bits as u8
            } else {
                0x00
            };
            // BUG FIX: C3 (step attenuator of the FIRST ADC, applied
            // only while transmitting -- see RadioSession::
            // ps_tx_attenuation's doc comment) was hardcoded to 0x00,
            // meaning PureSignal's feedback path (which shares ADC0 on
            // this board family) had no attenuation control at all.
            // Confirmed against piHPSDR's old_protocol.c: `output_buffer[C3]
            // |= transmitter->attenuation;`, sent unconditionally (the
            // radio only actually applies it during TX, per the
            // reference's own comment) -- matches this byte's mox-
            // independent send here too.
            (0x1C, c1, 0x00, ps_tx_attenuation & 0x1F, 0x00)
        }
        7 => {
            // CW mode bit (C1) + sidetone volume/PTT delay (C2/C3).
            // Byte layout confirmed against piHPSDR's old_protocol.c
            // (command 7 case): C1 bit0 set when
            // `(txmode==CWU||CWL) && !tune && cw_keyer_internal &&
            // !twotone` -- cw_mode_active already folds in the mode
            // check (main.rs only sets it true for Cwl/Cwu) and the
            // internal-keyer gate (this project has no other keyer
            // source yet -- see CwKeyerAtomics's doc comment); !tune is
            // reused directly from this function's own tune_active
            // param. !twotone isn't threaded through here (radio.rs has
            // no concept of it at all -- it's a tx.rs/WDSP-only PostGen
            // source selection) -- low risk to omit: the CW-enable bit
            // alone doesn't key anything by itself, it just arms the
            // radio's internal keyer to respond if its OWN paddle
            // contacts close, which Two Tone testing doesn't involve.
            let c1: u8 = if cw_mode_active && !tune_active { 0x01 } else { 0x00 };
            // C2: sidetone volume, clamped to this protocol's 7-bit
            // range -- same 0-127 range now used on both protocols,
            // see CwKeyerAtomics's own doc comment.
            let c2 = cw_keyer.sidetone_volume.min(127) as u8;
            // C3: PTT delay -- see CwKeyerValues::ptt_delay_byte's doc
            // comment (deskHPSDR's FPGA-iambic-keyer-bug workaround,
            // not exposed as a separate setting).
            (0x1E, c1, c2, cw_keyer.ptt_delay_byte(), 0x00)
        }
        8 => {
            // CW keyer hang time (C1/C2, "Break-in delay" in the UI)
            // and sidetone frequency (C3/C4). Byte layout confirmed
            // against piHPSDR's old_protocol.c (command 8 case):
            // `output_buffer[C1]=(cw_keyer_hang_time>>2)&0xFF;
            // output_buffer[C2]=cw_keyer_hang_time&0x03;
            // output_buffer[C3]=(cw_keyer_sidetone_frequency>>4)&0xFF;
            // output_buffer[C4]=cw_keyer_sidetone_frequency&0x0F;` --
            // i.e. a 10-bit hang time and a 12-bit frequency, each
            // split high-byte/low-bits across two registers.
            //
            // Previously a hardcoded fixed tuple confirmed from a real
            // reference capture (hang_time=0, sidetone_freq=650Hz) --
            // this project had no CW keyer yet, so no live settings to
            // encode. Replaced with the real computed values now that
            // CwKeyerAtomics exists.
            let hang = cw_keyer.hang_time_ms.min(1023);
            let freq = cw_keyer.sidetone_freq_hz.min(4095);
            let c1 = ((hang >> 2) & 0xFF) as u8;
            let c2 = (hang & 0x03) as u8;
            let c3 = ((freq >> 4) & 0xFF) as u8;
            let c4 = (freq & 0x0F) as u8;
            (0x20, c1, c2, c3, c4)
        }
        9 => (0x22, 0x19, 0x00, 0xC8, 0x00),
        10 => {
            // BUG FIX: C2 bit 0x40 ("Synchronize RX5 and TX frequency
            // on transmit (ANAN-7000)") was never set at all -- this
            // command was hardcoded to all-zeros. Confirmed via a real
            // packet capture of piHPSDR driving the same ANAN-8000DLE
            // over P1 with PureSignal enabled: this exact byte reads
            // 0x40 throughout the session (piHPSDR's old_protocol.c:
            // `if (transmitter->puresignal) { output_buffer[C2] |=
            // 0x40; }`, sent unconditionally whenever PS is enabled,
            // not gated on mox). RX5 is this board family's TX-feedback
            // receiver (see ps_feedback_config) -- without this bit,
            // firmware has no reason to keep it tracking the actual TX
            // frequency, so the "TX feedback" signal PureSignal
            // calibrates against may not even be tuned to the right
            // passband. This was found only by comparing wire bytes
            // directly against a confirmed-working reference; see the
            // PureSignal plan doc's real-hardware-findings section.
            //
            // C1 bit 0x80 ("ground RX2 on transmit") -- same capture,
            // same command, also never implemented (was hardcoded to
            // 0x00 always). piHPSDR: `if (isTransmitting()) {
            // output_buffer[C1] |= 0x80; }`, unconditional on any
            // board, not just PS -- included alongside the PS fix
            // above since it's the same command and equally confirmed,
            // even though it isn't itself PS-specific.
            //
            // C1 bits 0-6 ("BPF2" -- Alex2/RX2 bandpass filter bank,
            // ANAN-7000/8000DLE (Orion2, num_adcs==2) only): this
            // project's P1 path never set these at all. Confirmed bit
            // layout from Thetis (the reference Windows app for this
            // hardware family) -- Project Files/Source/ChannelMaster/
            // networkproto1.c, command 0x24 case ("BPF2"):
            // `C1 = _13MHz_HPF | (_20MHz_HPF<<1) | (_9_5MHz_HPF<<2) |
            // (_6_5MHz_HPF<<3) | (_1_5MHz_HPF<<4) | (_Bypass<<5) |
            // (_6M_preamp<<6) | (_rx2_gnd<<7)`, independently
            // cross-checked against netInterface.c's matching
            // bit-to-field parse of an incoming BPF2 word. Same
            // frequency-threshold ladder as alex0_word's HPF bits and
            // alex1_word's P2 equivalent (1.5M/2.1M/5.5M/11M/22M/35M),
            // just mapped to bits 0-6 here instead of alex0_word's/
            // alex1_word's own bit positions. RX2's effective frequency
            // mirrors p2_sender_loop's rx2_freq_hz (see its doc comment
            // for the real-hardware finding this priority order is based
            // on): the main receiver's own frequency whenever the main
            // receiver's own ADC dropdown is set to 1 (there's only one
            // physical Alex1 board -- if wire 0 itself is using it,
            // that's what matters) or diversity is on (both ADCs must
            // look at the same passband to combine); otherwise wire 1's
            // own independently-tuned frequency (extra_frequencies_hz[0]),
            // same as an ordinary "Add Receiver" on ADC1.
            const BPF2_13MHZ_HPF: u8 = 0x01;
            const BPF2_20MHZ_HPF: u8 = 0x02;
            const BPF2_9_5MHZ_HPF: u8 = 0x04;
            const BPF2_6_5MHZ_HPF: u8 = 0x08;
            const BPF2_1_5MHZ_HPF: u8 = 0x10;
            const BPF2_BYPASS: u8 = 0x20;
            const BPF2_6M_PREAMP: u8 = 0x40;
            let bpf2 = if num_adcs == 2 {
                let rx2_freq_hz = if diversity_enabled || adc.load(Ordering::Relaxed) == 1 {
                    frequency_hz
                } else {
                    extra_frequencies_hz.first().map(|f| f.load(Ordering::Relaxed)).unwrap_or(frequency_hz)
                };
                let f = rx2_freq_hz as f64;
                if f < 1_500_000.0 {
                    BPF2_BYPASS
                } else if f < 2_100_000.0 {
                    BPF2_1_5MHZ_HPF
                } else if f < 5_500_000.0 {
                    BPF2_6_5MHZ_HPF
                } else if f < 11_000_000.0 {
                    BPF2_9_5MHZ_HPF
                } else if f < 22_000_000.0 {
                    BPF2_13MHZ_HPF
                } else if f < 35_000_000.0 {
                    BPF2_20MHZ_HPF
                } else {
                    BPF2_6M_PREAMP
                }
            } else {
                0x00
            };
            let c1 = bpf2 | if mox_on { 0x80 } else { 0x00 };
            // Alex2 XVTR enable -- confirmed against piHPSDR's
            // old_protocol.c (command 10/0x24 case): gated on the RX
            // antenna preference alone (`receiver[0]->alex_antenna==5`),
            // NOT on mox_on/ext_xvtr_selector like the general-control
            // register's C3/C4 antenna bits above -- the XVTR input
            // jack's own enable relay stays armed whenever XVTR is the
            // configured RX antenna, transmitting or not.
            let mut c2 = if rx_antenna_val == 5 { 0x02 } else { 0x00 };
            if puresignal_enabled {
                c2 |= 0x40;
            }
            (0x24, c1, c2, 0x00, 0x00)
        }
        _ => hl2_iob_cc.unwrap_or((0x2E, 0x00, 0x00, 0x04, 0x15)),
    };
    if *current_receiver == 0 {
        *ozy_command = if *ozy_command >= 11 { 1 } else { *ozy_command + 1 };
    }
    let mut frame1 = build_usb_frame(c0b | mox_bit, c1b, c2b, c3b, c4b);

    // While keyed, both frames' payloads carry TX audio/IQ instead
    // of staying zeroed -- see fill_tx_payload's confidence note.
    // Keep sending real (or silence-padded) TX data on every
    // packet while mox_on, never a stale/half-built one: an
    // under-full or garbage payload going out while the
    // transmitter is actually keyed is worse than silence.
    if mox_on {
        fill_tx_payload(&mut frame0, tx_iq, tx_iq_pacer, tx_iq_slots_per_sample, tx_drive_scale);
        fill_tx_payload(&mut frame1, tx_iq, tx_iq_pacer, tx_iq_slots_per_sample, tx_drive_scale);
    } else if send_rx_audio {
        // Same 8-byte-per-sample slot fill_tx_payload uses while
        // transmitting, but for the receive side: local audio in
        // bytes 0..4 (see fill_rx_audio_payload), no IQ in bytes
        // 4..8 -- confirmed against piHPSDR's old_protocol.c
        // (old_protocol_audio_samples, sent continuously whenever
        // NOT transmitting). Paced via rx_audio_pacer -- see its doc
        // comment for why a straight one-sample-per-slot pop would
        // starve/glitch at any ADC rate other than exactly 48kHz with
        // 1 receiver. tick() called ONCE here, shared by both frame
        // calls below -- see its own doc comment for why measuring
        // separately per frame was a real, confirmed bug.
        let per_slot_advance = rx_audio_pacer.tick();
        let swap = RADIO_AUDIO_SWAP.load(Ordering::Relaxed);
        fill_rx_audio_payload(&mut frame0, rx_audio, rx_audio_pacer, per_slot_advance, swap);
        fill_rx_audio_payload(&mut frame1, rx_audio, rx_audio_pacer, per_slot_advance, swap);
    }

    packet[HEADER_SIZE..HEADER_SIZE + USB_FRAME_SIZE].copy_from_slice(&frame0);
    packet[HEADER_SIZE + USB_FRAME_SIZE..].copy_from_slice(&frame1);
    packet
}

fn sender_loop(
    socket: UdpSocket,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    sample_rate: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    // See TxEnd.
    tx_end: TxEnd,
    active_receiver_count: Arc<AtomicU32>,
    extra_frequencies_hz: Vec<Arc<AtomicU32>>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    // See RadioSession::new_pa_board's doc comment. is_orion2 is a plain
    // bool (not Arc) since board type is fixed for the session, same as
    // is_hermes_lite below.
    new_pa_board: Arc<AtomicBool>,
    is_orion2: bool,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    is_hermes_lite: bool,
    disable_pa: Arc<std::sync::atomic::AtomicBool>,
    // See RadioSession::tune_active's doc comment -- read live, same as
    // disable_pa just above.
    tune_active: Arc<std::sync::atomic::AtomicBool>,
    // See RadioSession::oc_rx/oc_tx's doc comments.
    oc_rx: Arc<AtomicU8>,
    oc_tx: Arc<AtomicU8>,
    num_adcs: u8,
    // See p1_build_packet's identically-named params' doc comments.
    adc: Arc<AtomicU32>,
    extra_adcs: Vec<Arc<AtomicU32>>,
    // Live -- see RadioSession::diversity_enabled's doc comment. This
    // loop watches it itself (comparing against the value last seen)
    // and, on a change, replays the whole preconfig+Start burst on its
    // own socket before resuming normal operation -- see the main loop
    // body below for the actual edge-detection. Reuses this loop's OWN
    // socket for the replay (see RadioSession::stop_socket's doc
    // comment for why port consistency matters here), so it happens
    // sequentially on the one thread already doing all of this loop's
    // sending -- no concurrent-sender interleaving risk, exactly
    // mirroring piHPSDR's own single-threaded diversity_cb.
    diversity_enabled: Arc<AtomicBool>,
    // PureSignal: overrides active_receiver_count's live value with a
    // FIXED total when Some -- see start_protocol1's ps_wire_total doc
    // comment for why these need to be decoupled (active_receiver_count
    // only tracks how many REAL slots the Add Receiver UI has turned
    // on; the wire-level total must stay fixed so the feedback indices
    // always land at the same position regardless of that).
    ps_wire_total: Option<u8>,
    // Live -- see RadioSession::puresignal_enabled's doc comment. Same
    // edge-detection-and-replay treatment as diversity_enabled just
    // above, as an independent check (own last-seen value, own replay
    // call) -- see the main loop body below.
    puresignal_enabled: Arc<AtomicBool>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    // See RadioSession::hl2_ak4951_codec's doc comment.
    hl2_ak4951_codec: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named param's doc comment.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See Hl2IoBoardShared. rx_frequency_hz is RadioSession's (RF, CTUN
    // and transverter included).
    hl2_io_board: Arc<Hl2IoBoardShared>,
    rx_frequency_hz: Arc<AtomicU64>,
    // receiver_loop's count of IQ packets: watched by a StallWatch, to
    // start the radio again when they stop coming.
    received_packets: Arc<AtomicU64>,
    // See RadioSession::powered: watched for changes as diversity_enabled
    // is -- off sends Stop and then nothing, on replays the
    // preconfig+Start burst.
    powered: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut seq: u32 = 0;
    let mut send_log = NetErrorLog::new("P1: sending to the radio");
    let mut stall = StallWatch::new(received_packets.load(Ordering::Relaxed), Instant::now());
    let mut ozy_command: u8 = 1;
    let mut current_receiver: u8 = 0;
    let mut rx_audio_pacer = RxAudioPacer::new();
    let mut tx_iq_pacer = TxIqPacer::new();
    let mut tx_drain = TxDrain::new(tx_end);
    let mut hl2_iob = Hl2IoBoard::default();
    let mut hl2_clock = Hl2Clock::default();

    // Absolute-deadline pacing, not `thread::sleep(interval)` computed
    // fresh each iteration (which this loop used until now) -- same
    // fix, same reasoning, as p2_tx_iq_loop's own next_send (see its
    // doc comment for the full explanation): relative sleep-based
    // pacing lets any one iteration's jitter (packet-build time,
    // socket.send() time, OS scheduling contention with this
    // process's several other real-time-ish threads) get permanently
    // baked into every later send's timing rather than corrected on
    // the next one. This loop carries P1's TX IQ (fill_tx_payload
    // pulls from the same tx_iq queue tx.rs produces into) as well as
    // RX control, so drifting send timing here doesn't just risk a
    // late control update -- it corrupts the TX IQ stream's actual
    // timing, which for a radio whose DAC expects a steady sample
    // clock is exactly the kind of transport-level jitter that shows
    // up as broadband splatter identical regardless of the underlying
    // audio content (matching a report of the same wide/splattering
    // signal from both WDSP's own Tune tone and WSJT-X's).
    let mut next_send = Instant::now();
    // See diversity_enabled's own doc comment above for the full story
    // on this edge-detection. Initialized from the CURRENT value (not a
    // fixed `false`) so a fresh connect that starts with diversity
    // already on doesn't spuriously replay the burst it just sent
    // moments ago (in start_protocol1's own p1_send_preconfig_and_start
    // call, before this thread even existed).
    let mut last_diversity_enabled = diversity_enabled.load(Ordering::Relaxed);
    let mut last_puresignal_enabled = puresignal_enabled.load(Ordering::Relaxed);
    // See RadioSession::powered. Initialized from the current value, as
    // the two above: start_protocol1 already sent (or, powered off,
    // didn't send) the start burst.
    let mut last_powered = powered.load(Ordering::Relaxed);

    while !stop.load(Ordering::Relaxed) {
        let now_powered = powered.load(Ordering::Relaxed);
        if now_powered != last_powered {
            if now_powered {
                // Power on: the same preconfig+Start burst the session
                // starts with, with the settings as they are now.
                let receivers_fallback = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
                let _ = p1_send_preconfig_and_start(
                    &socket,
                    ps_wire_total,
                    receivers_fallback,
                    frequency_hz.load(Ordering::Relaxed),
                    sample_rate.load(Ordering::Relaxed),
                    is_hermes_lite,
                    rx_attenuation.load(Ordering::Relaxed) as u8,
                    ps_tx_attenuation.load(Ordering::Relaxed) as u8,
                    num_adcs,
                    diversity_enabled.load(Ordering::Relaxed),
                    puresignal_enabled.load(Ordering::Relaxed),
                    &tx_iq,
                    mic_ptt_enabled.load(Ordering::Relaxed),
                    mic_bias_enabled.load(Ordering::Relaxed),
                    mic_ptt_on_tip.load(Ordering::Relaxed),
                );
                next_send = Instant::now(); // resync pacing after the burst
                stall.reset(next_send);
            } else {
                // Power off: Stop, as RadioSession::send_stop_command.
                let mut stop_pkt = [0u8; 64];
                stop_pkt[0] = 0xEF;
                stop_pkt[1] = 0xFE;
                stop_pkt[2] = 0x04;
                stop_pkt[3] = 0x00;
                let _ = socket.send(&stop_pkt);
            }
            last_powered = now_powered;
        }
        if !now_powered {
            // Nothing to send while off. Diversity/PureSignal changed now
            // are in the burst that powers it on, so not replayed here.
            last_diversity_enabled = diversity_enabled.load(Ordering::Relaxed);
            last_puresignal_enabled = puresignal_enabled.load(Ordering::Relaxed);
            tx_iq.lock().unwrap().clear();
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        // Data stopped (the network went, and the radio's watchdog
        // stopped it -- see NetErrorLog): start it again as Power on
        // does, Stop first in case it's still running. Every
        // RX_DATA_STALL_AFTER until data comes back; while the network is
        // still gone these sends just fail.
        let now = Instant::now();
        if stall.check(received_packets.load(Ordering::Relaxed), now) {
            eprintln!(
                "radio: P1: no data from the radio for {:.0} s, starting it again",
                stall.stalled_for(now).as_secs_f64()
            );
            let mut stop_pkt = [0u8; 64];
            stop_pkt[0] = 0xEF;
            stop_pkt[1] = 0xFE;
            stop_pkt[2] = 0x04;
            stop_pkt[3] = 0x00;
            let _ = socket.send(&stop_pkt);
            let receivers_fallback = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
            let _ = p1_send_preconfig_and_start(
                &socket,
                ps_wire_total,
                receivers_fallback,
                frequency_hz.load(Ordering::Relaxed),
                sample_rate.load(Ordering::Relaxed),
                is_hermes_lite,
                rx_attenuation.load(Ordering::Relaxed) as u8,
                ps_tx_attenuation.load(Ordering::Relaxed) as u8,
                num_adcs,
                diversity_enabled.load(Ordering::Relaxed),
                puresignal_enabled.load(Ordering::Relaxed),
                &tx_iq,
                mic_ptt_enabled.load(Ordering::Relaxed),
                mic_bias_enabled.load(Ordering::Relaxed),
                mic_ptt_on_tip.load(Ordering::Relaxed),
            );
            next_send = Instant::now(); // resync pacing after the burst
        }

        let now_diversity_enabled = diversity_enabled.load(Ordering::Relaxed);
        if now_diversity_enabled != last_diversity_enabled {
            // Diversity was just toggled live (RadioSession::
            // set_diversity_enabled) -- replay piHPSDR's own
            // diversity_cb sequence (Stop, flip, restart) right here,
            // on this thread's own socket, sequentially: this loop is
            // the ONLY thing that ever sends on it, so there's no
            // concurrent-sender interleaving to worry about, exactly
            // matching the reference's single-threaded model (unlike
            // the old approach of tearing down this whole thread/socket
            // and starting a completely new one, which reliably hung
            // this board's P1 firmware -- see diversity_enabled's doc
            // comment for the full story).
            let mut stop_pkt = [0u8; 64];
            stop_pkt[0] = 0xEF;
            stop_pkt[1] = 0xFE;
            stop_pkt[2] = 0x04;
            stop_pkt[3] = 0x00;
            let _ = socket.send(&stop_pkt);
            let receivers_fallback = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
            let _ = p1_send_preconfig_and_start(
                &socket,
                ps_wire_total,
                receivers_fallback,
                frequency_hz.load(Ordering::Relaxed),
                sample_rate.load(Ordering::Relaxed),
                is_hermes_lite,
                rx_attenuation.load(Ordering::Relaxed) as u8,
                ps_tx_attenuation.load(Ordering::Relaxed) as u8,
                num_adcs,
                now_diversity_enabled,
                puresignal_enabled.load(Ordering::Relaxed),
                &tx_iq,
                mic_ptt_enabled.load(Ordering::Relaxed),
                mic_bias_enabled.load(Ordering::Relaxed),
                mic_ptt_on_tip.load(Ordering::Relaxed),
            );
            last_diversity_enabled = now_diversity_enabled;
            next_send = Instant::now(); // resync pacing after the burst
            stall.reset(next_send);
        }

        // See RadioSession::puresignal_enabled's doc comment -- an
        // independent edge-check from diversity's own just above (not
        // merged into one: if both change in the same tick, two
        // back-to-back Stop+replay bursts are harmless, and keeping them
        // separate is the smaller diff against the proven diversity
        // pattern). Initialized from the CURRENT value for the same
        // reason diversity's is -- a fresh connect that starts with PS
        // already on already sent this exact state via
        // p1_send_preconfig_and_start above, moments before this thread
        // existed.
        let now_puresignal_enabled = puresignal_enabled.load(Ordering::Relaxed);
        if now_puresignal_enabled != last_puresignal_enabled {
            let mut stop_pkt = [0u8; 64];
            stop_pkt[0] = 0xEF;
            stop_pkt[1] = 0xFE;
            stop_pkt[2] = 0x04;
            stop_pkt[3] = 0x00;
            let _ = socket.send(&stop_pkt);
            let receivers_fallback = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
            let _ = p1_send_preconfig_and_start(
                &socket,
                ps_wire_total,
                receivers_fallback,
                frequency_hz.load(Ordering::Relaxed),
                sample_rate.load(Ordering::Relaxed),
                is_hermes_lite,
                rx_attenuation.load(Ordering::Relaxed) as u8,
                ps_tx_attenuation.load(Ordering::Relaxed) as u8,
                num_adcs,
                diversity_enabled.load(Ordering::Relaxed),
                now_puresignal_enabled,
                &tx_iq,
                mic_ptt_enabled.load(Ordering::Relaxed),
                mic_bias_enabled.load(Ordering::Relaxed),
                mic_ptt_on_tip.load(Ordering::Relaxed),
            );
            last_puresignal_enabled = now_puresignal_enabled;
            next_send = Instant::now(); // resync pacing after the burst
            stall.reset(next_send);
        }

        let current_rate = sample_rate.load(Ordering::Relaxed);

        // Read live each cycle (not a fixed value captured at session
        // start) so a receiver added mid-session via the "Add
        // Receiver" button is actually told to the radio, matching
        // how p2_sender_loop already reads active_receiver_count.
        // PureSignal overrides this with a fixed total when active --
        // see this function's ps_wire_total doc comment.
        let receivers =
            ps_wire_total.unwrap_or_else(|| (active_receiver_count.load(Ordering::Relaxed) as u8).max(1));

        // ROOT CAUSE FIX for a persistent real report (raspy/distorted
        // "Send RX audio to radio" output, confirmed on three separate
        // P1 boards -- ANAN-100D, HermesLite2+AK4951, and an
        // ANAN-8000DLE specifically when switched from a clean-sounding
        // Protocol 2 to Protocol 1 on the SAME hardware, ruling out any
        // board-specific cause). Confirmed via the ORIGINAL piHPSDR/
        // deskHPSDR author (this project's P1 wire format is ported
        // from their code): the real reference implementation has NO
        // explicit send-interval timer at all. WDSP's OpenChannel fixes
        // audio output at 48000 regardless of ADC rate; fexchange0
        // produces audio at that fixed rate; those bytes accumulate
        // into a fixed-size output buffer, and a packet is sent only
        // when that buffer fills -- a purely event-driven design whose
        // EMERGENT packet rate is always ~48000/126 ~= 381/sec,
        // independent of ADC rate. Audio sent to the radio is single-
        // active-receiver only (no mixing), so receiver count was never
        // a factor in that timing either.
        //
        // This function instead computed an explicit interval scaled by
        // BOTH current_rate and receivers (see git history for the
        // removed samples_per_frame/samples_per_packet computation) --
        // a design that was never part of the original architecture. A
        // real Wireshark capture confirmed this pushed the packet rate
        // to ~6400/sec (156us apart) with PureSignal's reserved
        // receivers=5 at 192kHz -- 16x the original design's natural
        // cadence. A careful two-pass reconstruction of the actual wire
        // bytes from that capture, resampled onto a true 48kHz grid and
        // confirmed clean by ear, ruled out RxAudioPacer's content/
        // sample-selection logic -- the remaining difference was purely
        // this cadence.
        //
        // KNOWN RISK: an earlier "ROOT CAUSE FIX" (now removed, see git
        // history) added the receivers-based scaling this reverts,
        // citing a real hardware test where a fixed, receivers-
        // unaware rate caused a garbled/aliased waterfall with
        // PureSignal's forced receivers=5. The original author's
        // description of the real design doesn't mention receiver count
        // affecting send timing at all, and piHPSDR/deskHPSDR support
        // PureSignal today with no such scaling -- strongly suggesting
        // that old bug was actually compensating for a problem specific
        // to THIS project's own now-removed timer formula, not a
        // genuine protocol requirement. Not proven with certainty,
        // though -- if a garbled/aliased P1 waterfall resurfaces
        // specifically with PureSignal/Diversity (receivers>1) active,
        // this is the first place to look.
        let interval = Duration::from_secs_f64(PACKET_SLOT_COUNT / 48_000.0);
        // MOX, or still sending the end of the over -- see TxEnd.
        let mox_on = tx_drain.keyed(
            mox.load(Ordering::Relaxed),
            cw_mode_active.load(Ordering::Relaxed),
            &tx_iq,
            PACKET_SLOT_COUNT as usize * 2,
        );
        let hl2_ak4951_codec_on = hl2_ak4951_codec.load(Ordering::Relaxed);
        // See RadioSession::send_rx_audio_to_radio's doc comment -- never
        // sent while transmitting (fill_tx_payload owns this slot then).
        // On HermesLite/HermesLite2, also requires hl2_ak4951_codec --
        // see RadioSession::hl2_ak4951_codec's doc comment for why real
        // audio is only sent there when that add-on board (and its
        // firmware) is actually present; the bytes are sent as zero
        // otherwise (fill_rx_audio_payload/fill_tx_payload are simply
        // not called below, and build_usb_frame already zero-
        // initializes the frame).
        let send_rx_audio = !mox_on
            && send_rx_audio_to_radio.load(Ordering::Relaxed)
            && (!is_hermes_lite || hl2_ak4951_codec_on);
        // See TxIqPacer's doc comment -- TX IQ is still zero-order-hold
        // (a separate, previously-flagged, not-yet-fixed issue), but
        // the ratio it's fed is now always exactly 1.0: `interval` above
        // is fixed to represent precisely 126 real 48kHz-rate samples,
        // so there's no longer a mismatch to bridge with a computed
        // ratio the way there was when interval scaled with
        // current_rate/receivers. RxAudioPacer doesn't use this ratio
        // at all -- see its own doc comment (it measures real elapsed
        // time directly instead).
        let tx_iq_slots_per_sample = 1.0;

        // See Hl2IoBoard -- only advanced when this packet actually
        // carries the HermesLite slot (command 11), so no write is
        // skipped. RF inputs: J9 replaces the HL2's receive input when
        // the band's RX antenna is anything but ANT1, with J10 (the
        // PureSignal input) passed through on TX when PureSignal is on.
        let hl2_iob_cc = if is_hermes_lite && ozy_command == 11 {
            let rf_inputs = match (rx_antenna.load(Ordering::Relaxed), now_puresignal_enabled) {
                (0, _) => 0,
                (_, false) => 1,
                (_, true) => 2,
            };
            hl2_clock
                .next_cc(
                    hl2_io_board.cl1_ext_10mhz.load(Ordering::Relaxed),
                    hl2_io_board.cl2_khz.load(Ordering::Relaxed),
                )
                .or_else(|| {
                    hl2_iob.next_cc(
                        hl2_io_board.detected.load(Ordering::Relaxed),
                        hl2_io_board.tx_rf_frequency_hz.load(Ordering::Relaxed),
                        rx_frequency_hz.load(Ordering::Relaxed),
                        rf_inputs,
                    )
                })
        } else {
            None
        };

        let packet = p1_build_packet(
            seq,
            &mut ozy_command,
            &mut current_receiver,
            receivers,
            frequency_hz.load(Ordering::Relaxed),
            tx_frequency_hz.load(Ordering::Relaxed),
            rx_antenna.load(Ordering::Relaxed),
            tx_antenna.load(Ordering::Relaxed),
            is_orion2,
            new_pa_board.load(Ordering::Relaxed),
            tx_power_watts.load(Ordering::Relaxed),
            f32::from_bits(pa_gain_db.load(Ordering::Relaxed)),
            current_rate,
            mox_on,
            is_hermes_lite,
            hl2_ak4951_codec_on,
            disable_pa.load(Ordering::Relaxed),
            filter_board.load(Ordering::Relaxed),
            charly25_preamp1.load(Ordering::Relaxed),
            charly25_preamp2.load(Ordering::Relaxed),
            tune_active.load(Ordering::Relaxed),
            CwKeyerValues::load(&cw_keyer),
            cw_mode_active.load(Ordering::Relaxed),
            oc_rx.load(Ordering::Relaxed),
            oc_tx.load(Ordering::Relaxed),
            rx_attenuation.load(Ordering::Relaxed) as u8,
            ps_tx_attenuation.load(Ordering::Relaxed) as u8,
            num_adcs,
            &extra_frequencies_hz,
            &adc,
            &extra_adcs,
            now_diversity_enabled,
            &tx_iq,
            &mut tx_iq_pacer,
            tx_iq_slots_per_sample,
            now_puresignal_enabled,
            &rx_audio_to_radio,
            send_rx_audio,
            &mut rx_audio_pacer,
            mic_ptt_enabled.load(Ordering::Relaxed),
            mic_bias_enabled.load(Ordering::Relaxed),
            mic_ptt_on_tip.load(Ordering::Relaxed),
            hl2_iob_cc,
        );

        // A failed send (e.g. the network is gone) is logged and the
        // loop carries on: see NetErrorLog.
        send_log.check(socket.send(&packet));

        seq = seq.wrapping_add(1);

        next_send += interval;
        let now = Instant::now();
        if next_send > now {
            thread::sleep(next_send - now);
        } else {
            // Fell behind real time -- resync to now rather than
            // bursting several packets back-to-back to "catch up",
            // same reasoning as p2_tx_iq_loop's own fallback.
            next_send = now;
        }
    }
}

// ---------------------------------------------------------------------
// RX audio -> radio (P2). Separate UDP stream to P2_AUDIO_PORT, NOT
// part of the DDC-specific/High-Priority C&C cadence -- confirmed
// against piHPSDR's new_protocol.c (new_protocol_audio_samples/
// AUDIO_FROM_HOST_PORT): a 4-byte sequence number followed by 64
// interleaved 16-bit L/R samples (4 + 64*4 = 260 bytes), sent
// continuously at the audio production rate whenever not transmitting.
// Mono here (spectrum.rs's demod output), so L=R same as P1's own
// fill_rx_audio_payload.
// ---------------------------------------------------------------------

const P2_AUDIO_SAMPLES_PER_FRAME: usize = 64;
const P2_AUDIO_PACKET_SIZE: usize = 4 + P2_AUDIO_SAMPLES_PER_FRAME * 4;
const P2_AUDIO_RATE_HZ: f64 = 48_000.0; // matches spectrum.rs's OUTPUT_RATE

/// Cushion p2_rx_audio_loop waits for rx_audio_to_radio to accumulate
/// before it starts actually draining it, each time streaming (re)starts
/// -- same "absorb scheduling jitter with a buffer instead of relying on
/// razor-precise sub-millisecond thread::sleep pacing" reasoning as
/// p2_tx_iq_loop's own TX_PREBUFFER_PAIRS (see its doc comment). Without
/// this, any momentary scheduling delay on this ~1.33ms-interval loop
/// (contending with several other real-time-ish threads in this
/// process) immediately either starves the queue into silence or -- once
/// it falls behind -- lets the writer's own drop-oldest overflow handling
/// discard chunks of real audio, both of which are exactly what a real
/// report of scratchy/staticky RX audio at the radio's local output
/// sounds like. 50ms (2400 samples @ 48kHz) is a small, inaudible extra
/// latency for a monitor-audio feature (unlike TX IQ, this isn't
/// real-time-critical the way keying a transmitter is).
const AUDIO_PREBUFFER_SAMPLES: usize = 2_400;

/// Speaker samples p2_rx_audio_loop keeps queued in a Saturn's FPGA
/// (through XDMA): about half its 2048-sample FIFO, ~21 ms.
const SATURN_SPEAKER_TARGET_SAMPLES: u32 = 1_024;
/// The same while transmitting, ~8 ms: the queue then carries the TX
/// monitor, where every millisecond of lag behind the voice is heard
/// (REAL REPORT, G2), and a rare pop matters less than in received audio.
const SATURN_SPEAKER_TARGET_MOX_SAMPLES: u32 = 384;

/// Waits until p2_rx_audio_loop's next packet is due.
///
/// Over the network: absolute deadlines from the PC's clock, `interval`
/// apart. Through XDMA (an ANAN G2's own Pi): until the FPGA's speaker
/// FIFO has room below SATURN_SPEAKER_TARGET_SAMPLES. REAL REPORT
/// 2026-12-03 (first G2 tester): "lots of pops and crackles" in the
/// radio's own audio output. Paced by the Pi's clock at exactly the
/// codec's rate, the FIFO was never filled ahead -- it held about one
/// packet -- so any scheduling delay over ~1.3 ms on the busy Pi ran it
/// dry. Kept half full instead, it rides out ~20 ms of delay; and as the
/// codec and the DDCs run from the same FPGA clock, the receiver's audio
/// arrives at exactly the rate the codec plays it, so this never drifts.
fn pace_audio(socket: &P2Socket, next_send: &mut Instant, interval: Duration, stop: &AtomicBool, mox: bool) {
    if socket.speaker_queued_samples().is_some() {
        let target = if mox { SATURN_SPEAKER_TARGET_MOX_SAMPLES } else { SATURN_SPEAKER_TARGET_SAMPLES };
        while socket.speaker_queued_samples().is_some_and(|q| q >= target)
            && !stop.load(Ordering::Relaxed)
        {
            thread::sleep(Duration::from_millis(1));
        }
        *next_send = Instant::now();
        return;
    }
    *next_send += interval;
    let now = Instant::now();
    if *next_send > now {
        thread::sleep(*next_send - now);
    } else {
        *next_send = now;
    }
}

fn p2_audio_packet(seq: u32, rx_audio: &Mutex<VecDeque<(f32, f32)>>, swap: bool) -> [u8; P2_AUDIO_PACKET_SIZE] {
    let mut p = [0u8; P2_AUDIO_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());

    let mut buf = rx_audio.lock().unwrap();
    let mut b = 4;
    // Anti-VOX: see audio::SPEAKER_PEAK.
    let mut peak = 0.0f32;
    for _ in 0..P2_AUDIO_SAMPLES_PER_FRAME {
        // Left, then right, as piHPSDR's new_protocol.c.
        let (left, right) = buf.pop_front().unwrap_or((0.0, 0.0));
        peak = peak.max(left.abs()).max(right.abs());
        // See RADIO_AUDIO_SWAP.
        let (left, right) = if swap { (right, left) } else { (left, right) };
        let l = (left.clamp(-1.0, 1.0) * 32767.0) as i16;
        let r = (right.clamp(-1.0, 1.0) * 32767.0) as i16;
        p[b] = (l >> 8) as u8;
        p[b + 1] = l as u8;
        p[b + 2] = (r >> 8) as u8;
        p[b + 3] = r as u8;
        b += 4;
    }
    drop(buf);
    crate::audio::note_speaker_peak([peak].iter());
    p
}

/// Streams locally-demodulated RX audio (and, while transmitting, the TX
/// monitor) to the radio's own local audio output while
/// send_rx_audio_to_radio is on -- see RadioSession::
/// send_rx_audio_to_radio's doc comment. Same absolute-deadline pacing
/// approach as p2_tx_iq_loop, for the same reason (avoid jitter baked
/// into the send schedule); no prebuffer/warm-up needed here the way
/// p2_tx_iq_loop has one, since this isn't a real-time-sensitive RF
/// signal and a brief startup gap of silence is harmless.
///
/// ROOT CAUSE FIX for a real report (confirmed via an A/B comparison
/// against deskHPSDR on the same radio): the radio's own internal CW
/// keyer sidetone never produced ANY audible output via this project,
/// on any keying mode, even though the CW-enable/sidetone-volume/
/// frequency bytes were confirmed correct byte-for-byte against
/// piHPSDR/deskHPSDR. The missing piece was this stream, not the CW
/// config bytes: piHPSDR's/deskHPSDR's own transmitter.c comment reads
/// "In the new protocol, we MUST maintain a constant flow of audio
/// samples to the radio (at least for ANAN-200D and ANAN-7000 internal
/// side tone generation) -- so we ship out audio: silence if CW is
/// internal, side tone if CW is local" -- i.e. on this class of
/// hardware, the internal keyer's own sidetone generator apparently
/// needs this exact "RX audio to radio" pipe to be actively flowing
/// (even carrying pure silence) in order to produce any output at all,
/// completely independent of send_rx_audio_to_radio's own on/off
/// setting. This function used to pause entirely (send nothing, not
/// even silence) for the ENTIRE duration mox was set -- exactly the
/// condition CW keying needs it most. Now kept flowing (silence,
/// bypassing rx_audio_to_radio's own queue/warm-up machinery entirely
/// -- there's no real RX audio to send during TX) specifically while
/// cw_mode_active as well as mox, regardless of the user's own
/// send_rx_audio_to_radio setting -- CW sidetone shouldn't silently
/// depend on an unrelated, off-by-default, general-purpose setting the
/// user has no reason to know CW needs.
fn p2_rx_audio_loop(
    socket: P2Socket,
    radio_ip: std::net::IpAddr,
    mox: Arc<AtomicBool>,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    cw_mode_active: Arc<AtomicBool>,
    // See RadioSession::powered: nothing is sent while off.
    powered: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut send_log = NetErrorLog::new("P2: sending RX audio to the radio");
    let mut seq: u32 = 0;
    let interval = Duration::from_secs_f64(P2_AUDIO_SAMPLES_PER_FRAME as f64 / P2_AUDIO_RATE_HZ);
    let mut next_send = Instant::now();
    // See AUDIO_PREBUFFER_SAMPLES's doc comment. Reset false whenever
    // streaming (re)starts (mox clears or the setting is turned back on)
    // so each fresh start gets its own cushion rather than trusting
    // whatever's left in the queue from before.
    let mut warmed_up = false;
    let mut was_mox = false;

    while !stop.load(Ordering::Relaxed) {
        let mox_on = mox.load(Ordering::Relaxed);
        // Nothing reaches the queue from the receiver while transmitting
        // (spectrum.rs), so at the end of an over it starts from empty:
        // build the cushion again.
        if was_mox && !mox_on {
            warmed_up = false;
        }
        was_mox = mox_on;
        // See this function's own doc comment -- keep the stream
        // flowing (silence) during CW TX specifically, regardless of
        // send_rx_audio_to_radio, so the radio's own internal keyer
        // sidetone generator has the continuous audio pipe it needs.
        let cw_tx = mox_on && cw_mode_active.load(Ordering::Relaxed);
        if cw_tx {
            let mut p = [0u8; P2_AUDIO_PACKET_SIZE];
            p[0..4].copy_from_slice(&seq.to_be_bytes());
            send_log.check(socket.send_to(&p, (radio_ip, P2_AUDIO_PORT)));
            seq = seq.wrapping_add(1);
            pace_audio(&socket, &mut next_send, interval, &stop, mox_on);
            // No cushion is built while sending silence -- a real RX
            // resume afterward (mox clearing) starts its own fresh
            // warm-up rather than trusting anything from before.
            warmed_up = false;
            continue;
        }
        // Kept streaming while transmitting (not CW, above): the queue
        // then carries the TX monitor (tx::TxHandle::set_radio_monitor),
        // or runs dry and sends silence, as piHPSDR. REAL REPORT (G2
        // tester): the monitor was queued but never sent, because this
        // loop stopped during MOX.
        if !send_rx_audio_to_radio.load(Ordering::Relaxed) || !powered.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
            next_send = Instant::now();
            warmed_up = false;
            continue;
        }

        if !warmed_up {
            if rx_audio_to_radio.lock().unwrap().len() >= AUDIO_PREBUFFER_SAMPLES {
                warmed_up = true;
            } else {
                // Still building the cushion -- send silence without
                // touching the queue, so it actually accumulates instead
                // of being drained back down as fast as it fills (same
                // approach as p2_tx_iq_loop's own warm-up).
                let mut p = [0u8; P2_AUDIO_PACKET_SIZE];
                p[0..4].copy_from_slice(&seq.to_be_bytes());
                send_log.check(socket.send_to(&p, (radio_ip, P2_AUDIO_PORT)));
                seq = seq.wrapping_add(1);
                pace_audio(&socket, &mut next_send, interval, &stop, mox_on);
                continue;
            }
        }

        let packet = p2_audio_packet(seq, &rx_audio_to_radio, RADIO_AUDIO_SWAP.load(Ordering::Relaxed));
        // A failed send is logged and the loop carries on (it used to
        // end this thread): see NetErrorLog.
        send_log.check(socket.send_to(&packet, (radio_ip, P2_AUDIO_PORT)));
        seq = seq.wrapping_add(1);

        pace_audio(&socket, &mut next_send, interval, &stop, mox_on);
    }
}

fn receiver_loop(
    socket: UdpSocket,
    buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>>,
    active_receiver_count: Arc<AtomicU32>,
    sample_rate: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    // PureSignal -- see start_protocol1's ps_wire_total/ps_feedback_indices
    // doc comments. All None/unused when PS wasn't requested.
    ps_wire_total: Option<u8>,
    ps_feedback_indices: Option<(u8, u8)>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    // Diversity -- see RadioSession::diversity_main_raw_iq's doc comment.
    // When enabled, wire 0's samples are redirected here instead of
    // `buffers[0]` (parse_iq_stream), and the combiner thread (spawned
    // in RadioSession::start, or live via set_diversity_enabled) is the
    // one that ends up filling `buffers[0]` with the actual combined
    // signal. Live -- see RadioSession::diversity_enabled's doc comment;
    // read fresh each packet, same as active_receiver_count just above.
    diversity_enabled: Arc<AtomicBool>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    hl2_io_board: Arc<Hl2IoBoardShared>,
    lost_packets: Arc<AtomicU64>,
    received_packets: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut sequence = SequenceGaps::default();
    let mut buf = [0u8; PACKET_SIZE + 64]; // a little slack in case of larger packets
    // Persistent byte-stream parse state for parse_iq_stream -- see its
    // doc comment. Owned here (not per-packet) because a "frame" can
    // straddle two packets once the discovered sync phase isn't a
    // multiple of the packet size, and the discovered phase itself is
    // a connection-wide constant, not something to rediscover per call.
    let mut carry: Vec<u8> = Vec::new();
    let mut frame_synced = false;
    let mut mic_count: u32 = 0;
    // See parse_iq_stream's fwd_acc/rev_acc doc comment -- smooths raw
    // per-address-cycle forward/reverse power samples across calls,
    // same fix p2_receiver_loop already has for the same class of
    // problem (real report: HL2's on-screen meter bouncing 0.5-1W/
    // SWR 1.1-1.9 while an external wattmeter read a steady 5.0W).
    let mut fwd_acc: u32 = 0;
    let mut rev_acc: u32 = 0;
    let mut recv_log = NetErrorLog::new("P1: receiving from the radio");
    while !stop.load(Ordering::Relaxed) {
        match recv_log.pass(socket.recv(&mut buf)) {
            Ok(n) if n == PACKET_SIZE => {
                if buf[0] == 0xEF && buf[1] == 0xFE && buf[2] == 0x01 && buf[3] == EP_IQ_DATA {
                    received_packets.fetch_add(1, Ordering::Relaxed);
                    let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let lost = sequence.lost_before(seq);
                    if lost > 0 {
                        lost_packets.fetch_add(lost as u64, Ordering::Relaxed);
                    }
                    let capacity = iq_buffer_capacity_for_rate(sample_rate.load(Ordering::Relaxed));
                    // Read live (not a fixed value captured at session
                    // start) so the interleaving stride matches
                    // however many receivers sender_loop is CURRENTLY
                    // telling the radio to stream -- same reasoning as
                    // sender_loop's own live read just above. PureSignal
                    // overrides this with a fixed total, same as
                    // sender_loop, so both sides of the wire always
                    // agree on the stride.
                    let receivers = ps_wire_total
                        .unwrap_or_else(|| (active_receiver_count.load(Ordering::Relaxed) as u8).max(1));
                    // Return value (rx/tx feedback sample counts) was
                    // only ever consumed by a since-removed once/sec
                    // diagnostic -- see parse_iq_stream's own doc
                    // comment, kept returning the tuple regardless
                    // since it's cheap and harmless to leave bound to
                    // real behavior other callers might want later.
                    let _ = parse_iq_stream(
                        &buf[HEADER_SIZE..PACKET_SIZE],
                        receivers,
                        &buffers,
                        capacity,
                        &tx_forward_power,
                        &tx_reverse_power,
                        &adc0_overload,
                        &adc1_overload,
                        &cw_ptt_active,
                        &cw_paddle_contacts,
                        ps_feedback_indices,
                        &ps_rx_feedback_iq,
                        &ps_tx_feedback_iq,
                        &radio_mic_audio,
                        p1_mic_divisor(sample_rate.load(Ordering::Relaxed)),
                        &mut mic_count,
                        diversity_enabled.load(Ordering::Relaxed),
                        &diversity_main_raw_iq,
                        &mut fwd_acc,
                        &mut rev_acc,
                        &mut carry,
                        &mut frame_synced,
                        &hl2_io_board.detected,
                    );
                }
                // EP_WIDEBAND (0x04) and anything else: ignored for now.
            }
            Ok(_) => continue, // unexpected length, ignore
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue
            }
            // Anything else (e.g. the network gone, or an ICMP error from
            // the radio's address) used to end this thread: logged, and
            // tried again shortly -- see NetErrorLog.
            Err(e) => {
                recv_log.error(&e);
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Atlas bus configuration bits in register 0's C1 (piHPSDR
/// old_protocol.c's CONFIG_* / *_SOURCE). Hermes-family boards ignore
/// them, which is why p1_build_packet doesn't set them; an Ozy needs
/// them -- piHPSDR: "CONFIG_BOTH seems to be critical to getting ozy to
/// respond". REAL REPORT (issue #8, Ozy + Mercury + Penny): start-up
/// completed but no spectrum or audio, with these bits all zero
/// ("neither Mercury nor Penny present").
const ATLAS_CONFIG_PENELOPE: u8 = 0x20;
const ATLAS_CONFIG_MERCURY: u8 = 0x40;
const ATLAS_MERCURY_122_88MHZ_SOURCE: u8 = 0x10;
const ATLAS_PENELOPE_10MHZ_SOURCE: u8 = 0x04;
const ATLAS_MERCURY_10MHZ_SOURCE: u8 = 0x08;

/// OzyAtlas::clock_122_88 values (piHPSDR's atlas_clock_source_128mhz).
pub const OZY_122_88_PENELOPE: u8 = 0;
pub const OZY_122_88_MERCURY: u8 = 1;
/// OzyAtlas::clock_10mhz values (piHPSDR's atlas_clock_source_10mhz).
pub const OZY_10MHZ_ATLAS: u8 = 0;
pub const OZY_10MHZ_PENELOPE: u8 = 1;
pub const OZY_10MHZ_MERCURY: u8 = 2;

/// Ozy only: which boards supply the Atlas bus's 122.88 MHz clock and
/// 10 MHz reference (Settings -> RX), read by ozy_sender_loop for every
/// packet so a change applies at once.
pub struct OzyAtlas {
    pub clock_122_88: AtomicU8,
    pub clock_10mhz: AtomicU8,
    /// Whether a Penelope answered at start-up (ozy::OzyVersions).
    pub has_penny: bool,
}

/// piHPSDR's ozy_send_buffer logic: Mercury always present; Penny
/// present if detected, and also whenever it's chosen as a clock source
/// (piHPSDR then assumes one implicitly). Its defaults -- Penny for
/// 122.88 MHz, Atlas for 10 MHz -- give 0x60.
fn ozy_atlas_config(has_penny: bool, clock_122_88: u8, clock_10mhz: u8) -> u8 {
    let mut c1 = ATLAS_CONFIG_MERCURY;
    if has_penny {
        c1 |= ATLAS_CONFIG_PENELOPE;
    }
    if clock_122_88 == OZY_122_88_MERCURY {
        c1 |= ATLAS_MERCURY_122_88MHZ_SOURCE;
    } else {
        c1 |= ATLAS_CONFIG_PENELOPE; // PENELOPE_122_88MHZ_SOURCE is 0
    }
    match clock_10mhz {
        OZY_10MHZ_PENELOPE => c1 |= ATLAS_PENELOPE_10MHZ_SOURCE | ATLAS_CONFIG_PENELOPE,
        OZY_10MHZ_MERCURY => c1 |= ATLAS_MERCURY_10MHZ_SOURCE,
        _ => {} // ATLAS_10MHZ_SOURCE is 0
    }
    c1
}

/// Ozy USB counterpart to sender_loop -- same packet-content
/// construction (p1_build_packet, unchanged), just written as two
/// separate 512-byte USB bulk OUT transfers instead of one 1032-byte
/// UDP `socket.send()`. See start_protocol1_ozy_usb's doc comment for
/// why diversity/PureSignal are hardcoded off here rather than threaded
/// through as live params the way sender_loop does.
#[allow(clippy::too_many_arguments)]
fn ozy_sender_loop(
    mut tx_endpoint: ozy::TxEndpoint,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    sample_rate: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    active_receiver_count: Arc<AtomicU32>,
    extra_frequencies_hz: Vec<Arc<AtomicU32>>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    // Deliberately unused -- see this function's own p1_build_packet
    // call site for why Ozy always sends cw_mode_active=false.
    _cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>,
    ps_tx_attenuation: Arc<AtomicU32>,
    disable_pa: Arc<AtomicBool>,
    oc_rx: Arc<AtomicU8>,
    oc_tx: Arc<AtomicU8>,
    num_adcs: u8,
    adc: Arc<AtomicU32>,
    extra_adcs: Vec<Arc<AtomicU32>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    // See ozy_atlas_config. OR'd into frame 1's C1 (frame 1 is always
    // register 0; frame 2 cycles through 1-11 and never is).
    ozy_atlas: Arc<OzyAtlas>,
    stop: Arc<AtomicBool>,
) {
    let mut seq: u32 = 0;
    let mut ozy_command: u8 = 1;
    let mut frames_sent: u64 = 0;
    let mut timeout_reported = false;
    let mut last_atlas_c1: Option<u8> = None;
    let mut current_receiver: u8 = 0;
    let mut rx_audio_pacer = RxAudioPacer::new();
    let mut tx_iq_pacer = TxIqPacer::new();
    let mut next_send = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let current_rate = sample_rate.load(Ordering::Relaxed);
        let receivers = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
        // See sender_loop's own "ROOT CAUSE FIX" doc comment for the
        // full story: the send interval is fixed to the original
        // design's natural event-driven cadence (126 real 48kHz-rate
        // samples), not scaled by current_rate/receivers.
        let interval = Duration::from_secs_f64(PACKET_SLOT_COUNT / 48_000.0);
        let mox_on = mox.load(Ordering::Relaxed);
        // This sender doesn't send the end of an over (TxEnd): nothing
        // queued while unkeyed may start the next one.
        if !mox_on {
            tx_iq.lock().unwrap().clear();
        }
        let send_rx_audio = !mox_on && send_rx_audio_to_radio.load(Ordering::Relaxed);
        // See sender_loop's own identical comment -- always unity now
        // that interval is fixed to represent exactly 126 samples.
        let tx_iq_slots_per_sample = 1.0;

        let mut packet = p1_build_packet(
            seq,
            &mut ozy_command,
            &mut current_receiver,
            receivers,
            frequency_hz.load(Ordering::Relaxed),
            tx_frequency_hz.load(Ordering::Relaxed),
            rx_antenna.load(Ordering::Relaxed),
            tx_antenna.load(Ordering::Relaxed),
            false, // is_orion2 -- Ozy is never an Orion2-family board
            false, // new_pa_board -- Ozy predates the Hermes-family PA board revision this distinguishes; irrelevant here
            tx_power_watts.load(Ordering::Relaxed),
            f32::from_bits(pa_gain_db.load(Ordering::Relaxed)),
            current_rate,
            mox_on,
            false, // is_hermes_lite -- Ozy is never a HermesLite-family board
            false, // hl2_ak4951_codec -- irrelevant when is_hermes_lite is false above
            disable_pa.load(Ordering::Relaxed),
            FILTER_BOARD_NONE, // filter_board -- Ozy predates Alex/Apollo/Charly25 entirely, same reasoning as new_pa_board above
            false, // charly25_preamp1 -- irrelevant when filter_board is forced to NONE above
            false, // charly25_preamp2 -- same reasoning
            false, // tune_active -- irrelevant when is_hermes_lite is false above
            CwKeyerValues::load(&cw_keyer),
            // cw_mode_active: classic Ozy/Mercury/Penny hardware is a
            // different, older device family than the Hermes/Angelia/
            // Orion boards this feature was verified against (piHPSDR
            // reference + this project's own real P2 packet capture,
            // see CwKeyerAtomics's doc comment) -- no reference
            // confirmation this board's firmware even implements the
            // same command 5/7/8 CW keyer fields, so left inert here
            // rather than guessed at, same "fail closed" reasoning as
            // diversity/puresignal being hardcoded off just below.
            false,
            oc_rx.load(Ordering::Relaxed),
            oc_tx.load(Ordering::Relaxed),
            rx_attenuation.load(Ordering::Relaxed) as u8,
            ps_tx_attenuation.load(Ordering::Relaxed) as u8,
            num_adcs,
            &extra_frequencies_hz,
            &adc,
            &extra_adcs,
            false, // diversity -- out of scope for Ozy, see start_protocol1_ozy_usb's doc comment
            &tx_iq,
            &mut tx_iq_pacer,
            tx_iq_slots_per_sample,
            false, // puresignal -- out of scope for Ozy, same reasoning
            &rx_audio_to_radio,
            send_rx_audio,
            &mut rx_audio_pacer,
            mic_ptt_enabled.load(Ordering::Relaxed),
            mic_bias_enabled.load(Ordering::Relaxed),
            mic_ptt_on_tip.load(Ordering::Relaxed),
            None, // hl2_iob_cc -- Ozy is never a HermesLite
        );

        // Frame 1's C1 (sync x3, C0, then C1) -- see ozy_atlas.
        let atlas_c1 = ozy_atlas_config(
            ozy_atlas.has_penny,
            ozy_atlas.clock_122_88.load(Ordering::Relaxed),
            ozy_atlas.clock_10mhz.load(Ordering::Relaxed),
        );
        if last_atlas_c1 != Some(atlas_c1) {
            eprintln!("ozy: Atlas bus config (C1) 0x{atlas_c1:02x}");
            last_atlas_c1 = Some(atlas_c1);
        }
        packet[HEADER_SIZE + 4] |= atlas_c1;

        // `packet` is [8-byte Metis header][512-byte frame][512-byte
        // frame] (see PACKET_SIZE's own doc comment) -- Ozy sends those
        // same two frames directly over USB bulk OUT, no Metis header,
        // no UDP wrapping.
        let result = tx_endpoint
            .write(&packet[HEADER_SIZE..HEADER_SIZE + USB_FRAME_SIZE])
            .and_then(|()| tx_endpoint.write(&packet[HEADER_SIZE + USB_FRAME_SIZE..PACKET_SIZE]));
        match result {
            Ok(()) => {
                if frames_sent == 0 {
                    eprintln!("ozy: first C&C frames sent to EP2");
                }
                frames_sent += 2;
            }
            // Ozy not taking frames: report once, keep trying (see
            // ozy::TxEndpoint's write timeout).
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                if !timeout_reported {
                    eprintln!("ozy: EP2 write timed out after {frames_sent} frames -- the radio isn't accepting C&C frames");
                    timeout_reported = true;
                }
            }
            Err(e) => {
                eprintln!("ozy: EP2 write failed after {frames_sent} frames: {e}");
                break; // device gone; let the thread exit
            }
        }

        seq = seq.wrapping_add(1);

        next_send += interval;
        let now = Instant::now();
        if next_send > now {
            thread::sleep(next_send - now);
        } else {
            next_send = now;
        }
    }
}

/// Ozy USB counterpart to receiver_loop. No Metis 8-byte header to
/// strip and no fixed 1032-byte packet size to match -- USB bulk reads
/// come back as raw, concatenated 512-byte P1 sub-frames with no outer
/// framing at all, so the bytes actually read are fed to
/// parse_iq_stream directly. parse_iq_stream already treats its input
/// as a continuous byte stream with its own sync-byte recovery (see its
/// own doc comment), so this needs no frame-boundary handling of its
/// own regardless of how many bytes one USB read happens to return.
#[allow(clippy::too_many_arguments)]
fn ozy_receiver_loop(
    mut rx_endpoint: ozy::RxEndpoint,
    buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>>,
    active_receiver_count: Arc<AtomicU32>,
    sample_rate: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = [0u8; ozy::EP6_READ_SIZE];
    let mut carry: Vec<u8> = Vec::new();
    let mut frame_synced = false;
    let mut mic_count: u32 = 0;
    // See parse_iq_stream's fwd_acc/rev_acc doc comment -- smooths raw
    // per-address-cycle forward/reverse power samples across calls,
    // same fix p2_receiver_loop already has for the same class of
    // problem (real report: HL2's on-screen meter bouncing 0.5-1W/
    // SWR 1.1-1.9 while an external wattmeter read a steady 5.0W).
    let mut fwd_acc: u32 = 0;
    let mut rev_acc: u32 = 0;
    // No PureSignal/diversity on Ozy (see start_protocol1_ozy_usb's doc
    // comment) -- parse_iq_stream needs somewhere to route samples it
    // WOULD send there, but ps_feedback_indices=None/diversity=false
    // below mean neither queue is ever actually touched.
    let ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>> = Arc::new(Mutex::new(VecDeque::new()));
    let ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>> = Arc::new(Mutex::new(VecDeque::new()));
    let diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>> = Arc::new(Mutex::new(VecDeque::new()));
    // Logged because a start-up that completes and then shows nothing
    // (issue #8) needs to say whether data arrived at all.
    let started = Instant::now();
    let mut total_bytes: u64 = 0;
    let mut warned_no_data = false;
    let mut reported_sync = false;

    while !stop.load(Ordering::Relaxed) {
        if total_bytes == 0 && !warned_no_data && started.elapsed() >= Duration::from_secs(3) {
            eprintln!("ozy: no EP6 (RX) data 3 s after starting");
            warned_no_data = true;
        }
        match rx_endpoint.read(&mut buf) {
            Ok(n) if n > 0 => {
                if total_bytes == 0 {
                    eprintln!(
                        "ozy: first EP6 (RX) data after {} ms ({n} bytes, starting {:02x?})",
                        started.elapsed().as_millis(),
                        &buf[..n.min(8)]
                    );
                }
                total_bytes += n as u64;
                let capacity = iq_buffer_capacity_for_rate(sample_rate.load(Ordering::Relaxed));
                let receivers = (active_receiver_count.load(Ordering::Relaxed) as u8).max(1);
                let _ = parse_iq_stream(
                    &buf[..n],
                    receivers,
                    &buffers,
                    capacity,
                    &tx_forward_power,
                    &tx_reverse_power,
                    &adc0_overload,
                    &adc1_overload,
                    &cw_ptt_active,
                    &cw_paddle_contacts,
                    None,
                    &ps_rx_feedback_iq,
                    &ps_tx_feedback_iq,
                    &radio_mic_audio,
                    p1_mic_divisor(sample_rate.load(Ordering::Relaxed)),
                    &mut mic_count,
                    false,
                    &diversity_main_raw_iq,
                    &mut fwd_acc,
                    &mut rev_acc,
                    &mut carry,
                    &mut frame_synced,
                    &AtomicBool::new(false), // no HL2 IO board on Ozy
                );
                if frame_synced && !reported_sync {
                    eprintln!("ozy: EP6 frame sync found after {total_bytes} bytes");
                    reported_sync = true;
                } else if !frame_synced && !reported_sync && total_bytes >= 64 * 1024 {
                    eprintln!("ozy: no EP6 frame sync in the first {total_bytes} bytes");
                    reported_sync = true;
                }
            }
            Ok(_) => continue, // 0 bytes -- transient, keep polling
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue // the NORMAL idle case -- see ozy.rs's IO_TIMEOUT doc comment
            }
            Err(e) => {
                eprintln!("ozy: EP6 read failed after {total_bytes} bytes: {e}");
                break; // device gone
            }
        }
    }
}

/// Periodic I2C telemetry poll -- Penny's forward/reverse power + ALC,
/// Mercury's ADC overload flags. Writes results into the SAME
/// `tx_forward_power`/`tx_reverse_power`/`adc0_overload`/
/// `adc1_overload` atomics real Metis/Hermes-class P1 packets populate
/// (see ozy_receiver_loop's params -- Ozy's own receiver_loop
/// equivalent never gets these from the wire the way UDP boards do,
/// since Ozy's C&C reply frames don't carry them; only I2C does), so
/// the existing TX meter/red-needle-while-transmitting/Max-SWR-cutback
/// UI (main.rs) works for Ozy with no changes at all.
///
/// `adc0_overload` isn't written here -- Mercury1/ADC0's overload flag
/// mirrors what old_protocol.c's C&C reply frame carries on other P1
/// boards, but this project's own receiver_loop/parse_iq_stream has no
/// wire-level source for it on Ozy (see ozy_receiver_loop above); only
/// `read_mercury_overload(1)` (Mercury2/ADC1, the aux/second board) is
/// something this poll can source over I2C alone (I2C_MERC1_ADC_OFS's
/// "channel 0" 2-byte reply format wasn't confirmed against a real
/// single-Mercury reference at the time this was written -- flag if
/// ADC0 overload never lights up on real hardware).
///
/// Only boards that answered at connect time (ozy::OzyVersions) are
/// polled, as piHPSDR's own ozy_i2c_thread does for Mercury2: polling
/// a missing board stalls the control endpoint on every cycle and
/// floods the log (issue #8, a single-Mercury system).
fn ozy_i2c_loop(
    device: ozy::OzyDevice,
    has_penny: bool,
    has_mercury2: bool,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc1_overload: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    // Matches piHPSDR's own ozy_i2c_thread cadence (its own doc comment
    // ports as "should be executed periodically" without a fixed
    // number) -- 250ms is fast enough for a meter to feel live without
    // saturating the I2C bus with back-to-back control transfers.
    const POLL_INTERVAL: Duration = Duration::from_millis(250);
    while !stop.load(Ordering::Relaxed) {
        if has_penny {
            if let Ok((fwd, rev, _alc)) = device.read_penny_power() {
                tx_forward_power.store(fwd as u32, Ordering::Relaxed);
                tx_reverse_power.store(rev as u32, Ordering::Relaxed);
            }
        }
        if has_mercury2 {
            if let Ok(overload) = device.read_mercury_overload(1) {
                adc1_overload.store(overload, Ordering::Relaxed);
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// ~0.25s worth of samples at the given rate, floored so very low rates
/// still get a sane minimum. Computed live (not a fixed constant) so
/// the buffer represents a constant TIME duration regardless of actual
/// sample rate -- a fixed sample count would represent much less time
/// at high rates, giving the demod thread far less headroom before a
/// brief hiccup causes samples to be dropped (heard as audio glitches).
fn iq_buffer_capacity_for_rate(sample_rate_hz: u32) -> usize {
    ((sample_rate_hz as usize) / 4).max(4_000)
}

/// `payload` is the two 512-byte USB frames (no outer 8-byte header).
///
/// ROOT CAUSE FIX for the intermittent P1 comb-pattern bug -- replaces
/// an earlier, WRONG fixed-position model (frame 0 always starts at
/// payload byte 0, frame 1 always at byte 512) that assumed every
/// received packet's 512-byte "USB frames" line up with the packet
/// boundary. Real hardware testing proved that's false: the radio's
/// actual sync preamble sits at a CONSTANT but non-zero phase offset
/// relative to that assumption (confirmed via a byte-scan diagnostic --
/// e.g. exactly 360 bytes in one observed session, identical at every
/// single frame for the entire session, never drifting). That's a
/// FIXED, connection-wide phase shift (plausibly some one-time
/// leftover-FIFO condition right after Start), not per-frame
/// corruption -- which also explains why an earlier stop+restart
/// attempt looped forever: restarting just reproduces the identical
/// fixed shift again, since whatever causes it recurs on every fresh
/// Start too.
///
/// The correct fix, confirmed by rustyHPSDR's own ACTIVE (not the
/// red-herring commented-out) protocol1/mod.rs::process_ozy_buffer,
/// which is 100% reliable on this exact hardware: treat the incoming
/// data as a continuous BYTE STREAM, not discrete fixed-size frames.
/// Discover the true sync phase once via a byte scan, then carry any
/// leftover bytes across packet boundaries indefinitely (a "frame" can
/// -- and after a phase shift, will -- straddle two packets) rather
/// than assuming each 1024-byte payload starts a fresh frame at byte 0.
/// `carry`/`frame_synced` are owned by the caller (receiver_loop) and
/// persist for the whole connection, exactly like the reference
/// client's own persistent parse state. Confirmed working on real
/// hardware, P1 with PureSignal both off and on.
#[allow(clippy::too_many_arguments)]
/// See parse_iq_stream's mic_divisor.
fn p1_mic_divisor(sample_rate_hz: u32) -> u32 {
    (sample_rate_hz / 48_000).max(1)
}

fn parse_iq_stream(
    payload: &[u8],
    receivers: u8,
    buffers: &[Arc<Mutex<VecDeque<IqSample>>>],
    capacity: usize,
    tx_forward_power: &Arc<AtomicU32>,
    tx_reverse_power: &Arc<AtomicU32>,
    // ADC front-end overload flags -- see RadioSession::adc0_overload's
    // doc comment. P1: confirmed against piHPSDR's old_protocol.c,
    // address 0's C1 bit 0 (ADC0) and address 4's C1/C2 bit 0
    // (ADC0/ADC1 respectively).
    adc0_overload: &Arc<AtomicBool>,
    adc1_overload: &Arc<AtomicBool>,
    // Radio's own real-time keyed/PTT status -- see
    // RadioSession::cw_ptt_active's doc comment. P1: C0 byte bit 0 of
    // the incoming status frame, confirmed against piHPSDR's
    // old_protocol.c (`local_ptt`).
    cw_ptt_active: &Arc<AtomicBool>,
    // Raw paddle-contact bits (bit 0 = dot, bit 1 = dash) -- see
    // RadioSession::cw_paddle_contacts's doc comment.
    cw_paddle_contacts: &Arc<AtomicU8>,
    // PureSignal: `ps_feedback_indices` is `Some((rx_feedback_idx,
    // tx_feedback_idx))` when active -- see ps_feedback_config's doc
    // comment. Those two wire indices are diverted into the dedicated
    // feedback queues below INSTEAD of `buffers`, which is only sized
    // to the real/user-visible receiver count (see start_protocol1's
    // real_receivers) and would be out of bounds for them.
    ps_feedback_indices: Option<(u8, u8)>,
    ps_rx_feedback_iq: &Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: &Arc<Mutex<VecDeque<IqSample>>>,
    radio_mic_audio: &Arc<Mutex<VecDeque<f32>>>,
    // The radio's mic is 48 kHz, but a mic sample comes with every IQ
    // sample group: keep one in `mic_divisor` (sample rate / 48000), as
    // piHPSDR's old_protocol.c ("reduce to 48000"); `mic_count` carries
    // the position between calls. REAL BUG (found with HPSDR_MIC_TRACE on
    // an ANAN-100D at 192 kHz: 192,000 mic samples a second): every one
    // was kept, filling the 48 kHz Radio Mic queue 2-8 times too fast.
    mic_divisor: u32,
    mic_count: &mut u32,
    // Diversity: when true, wire 0's samples go to
    // `diversity_main_raw_iq` instead of `buffers[0]` -- the combiner
    // thread (spawned in RadioSession::start) pairs them with wire 1's
    // raw samples (which land in `buffers[1]` completely unchanged, see
    // RadioSession::diversity_main_raw_iq's doc comment) and fills
    // `buffers[0]` itself with the combined result.
    diversity_enabled: bool,
    diversity_main_raw_iq: &Arc<Mutex<VecDeque<IqSample>>>,
    // Persistent, caller-owned exponential moving average state for
    // tx_forward_power/tx_reverse_power -- same fix p2_receiver_loop
    // already has (see its own doc comment: "TX power cycling 35-55W
    // ... while an external wattmeter showed a steady 100W", raw ADC
    // noise sampled far too sparsely to average out on its own). P1's
    // address-1/address-2 C&C replies recur far less often than P2's
    // per-packet HP status, but the same 15/16-old + 1/16-new weighting
    // still smooths a real report of an HL2's on-screen meter bouncing
    // 0.5-1W/SWR 1.1-1.9 while an external wattmeter read a steady
    // 5.0W/1.45:1.
    fwd_acc: &mut u32,
    rev_acc: &mut u32,
    // DIAGNOSTIC (Phase 1 -- protocol plumbing verification, see
    // receiver_loop's per-second summary): returns how many samples
    // this call routed into (ps_rx_feedback_iq, ps_tx_feedback_iq), so
    // the caller can report a real arrival rate rather than just a
    // queue depth (which plateaus at PS_FEEDBACK_BUFFER_CAPACITY and
    // stops moving once full, misleadingly looking "stalled"). Remove
    // this return value once PS's real WDSP consumer exists and this
    // diagnostic is no longer needed.
    carry: &mut Vec<u8>,
    frame_synced: &mut bool,
    // See Hl2IoBoardShared::detected -- set when a reply frame is the
    // IO board answering sender_loop's presence probe.
    hl2_iob_detected: &AtomicBool,
) -> (u32, u32) {
    let mut rx_fb_pushed: u32 = 0;
    let mut tx_fb_pushed: u32 = 0;

    carry.extend_from_slice(payload);

    if !*frame_synced {
        let found = (0..carry.len().saturating_sub(2))
            .find(|&i| carry[i] == 0x7F && carry[i + 1] == 0x7F && carry[i + 2] == 0x7F);
        match found {
            Some(i) => {
                if i > 0 {
                    carry.drain(0..i);
                }
                *frame_synced = true;
            }
            None => {
                // Sync pattern not found yet -- keep accumulating, but
                // cap growth so a stream that never contains one
                // (e.g. no cable connected) doesn't grow unbounded.
                if carry.len() > 8192 {
                    carry.clear();
                }
                return (0, 0);
            }
        }
    }

    while carry.len() >= USB_FRAME_SIZE {
        // Defensive re-check: if a frame boundary we expect to be
        // sync-aligned isn't, alignment has genuinely been lost (not
        // just this code's own wrong initial assumption, since that's
        // already been corrected above) -- force full rediscovery
        // rather than silently parsing garbage.
        if carry[0] != 0x7F || carry[1] != 0x7F || carry[2] != 0x7F {
            eprintln!("radio: P1 frame sync lost mid-stream, rediscovering");
            *frame_synced = false;
            carry.clear();
            return (rx_fb_pushed, tx_fb_pushed);
        }

        // frame[0..3] = sync, frame[3..8] = C0-C4 status from the radio.
        //
        // Confirmed against a working reference: C0's bits mirror the
        // same layout the host uses when *sending* commands -- bit 0 =
        // PTT, bits 1-2 = dot/dash, and bits 3-7 = a status "address"
        // the radio cycles through on its own, the same way the host
        // cycles through C&C registers. Address 1 carries exciter power
        // (C1-C2) and Alex forward power (C3-C4); address 2 carries
        // Alex reverse power (C1-C2).
        let frame = &carry[0..USB_FRAME_SIZE];
        let c0 = frame[3];
        // An HL2 I2C acknowledgement (sender_loop's IO board probe) puts
        // its own address in C0 bits 6:1, where dot/dash normally live;
        // only PTT (bit 0) still means what it usually does.
        let i2c_ack = c0 & 0x80 != 0 && matches!((c0 & 0x7E) >> 1, 0x3D | 0x3F);
        if hl2_iob_probe_answered(&frame[3..8]) && !hl2_iob_detected.swap(true, Ordering::Relaxed) {
            eprintln!("radio: HL2 IO board detected (version 0x{:02X})", frame[4]);
        }
        let address = (c0 >> 3) & 0x1F;
        // See RadioSession::cw_ptt_active's doc comment -- bit 0
        // ("local_ptt" in piHPSDR), NOT the dot/dash contact bits.
        cw_ptt_active.store(c0 & 0x01 != 0, Ordering::Relaxed);
        // See RadioSession::cw_paddle_contacts's doc comment -- P1's
        // raw bit positions are SWAPPED relative to P2's (confirmed
        // against piHPSDR's old_protocol.c: bit 2 = dot, bit 1 = dash),
        // normalized here to bit 0 = dot, bit 1 = dash either way.
        if !i2c_ack {
            let dot = (c0 >> 2) & 0x01;
            let dash = (c0 >> 1) & 0x01;
            cw_paddle_contacts.store(dot | (dash << 1), Ordering::Relaxed);
        }
        if address == 1 {
            let forward = u16::from_be_bytes([frame[6], frame[7]]) as u32;
            // ROOT CAUSE FIX for a real HL2 report (meter settling at a
            // steady but way-too-low ~1W vs an external wattmeter's
            // steady 5.0W). A plain averaging filter (this project's
            // and piHPSDR's own formula/constants were independently
            // confirmed correct via rustyHPSDR reading the SAME
            // hardware right) was the wrong tool: real captured data
            // (temporary debug prints) showed the raw reading hitting
            // ~3100 -- matching 5W almost exactly -- for several
            // consecutive updates, then DECAYING smoothly down to
            // ~250-300 over the next dozen or so, before snapping back
            // to ~3100 and repeating, on a steady cycle, the whole time
            // the external wattmeter read a rock-steady 5.0W. That's
            // the signature of a peak-detector-with-decay circuit
            // (typical for this kind of RF power sensing) discharging
            // between refreshes, not a real fluctuation in output --
            // any AVERAGING filter necessarily drags the result down
            // toward those decay troughs. Fixed with peak-hold
            // ballistics instead (matching how a real analog wattmeter
            // handles exactly this): snap up immediately to a new
            // higher reading, decay slowly otherwise. Started at /32
            // (simulated against the captured sequence: held within
            // ~2100-3150 vs. ~250-750 with plain averaging) but a real
            // retest still showed a residual ~3.5-4W bounce against a
            // steady 4.9W external reading -- tightened to /256 (same
            // sequence: holds within ~4.1-4.6W-equivalent throughout
            // the whole cycle). There's also a SEPARATE, independent
            // smoothing layer in main.rs (ConnectedState::
            // smoothed_fwd_power, a slow symmetric filter predating
            // this fix, added for a different Two-Tone-related report)
            // that could still be compounding on top of this -- if a
            // slower decay here still doesn't fully close the gap,
            // that's the next thing to check, not a further divisor
            // bump here.
            *fwd_acc = if forward >= *fwd_acc { forward } else { *fwd_acc - (*fwd_acc - forward) / 256 };
            tx_forward_power.store(*fwd_acc, Ordering::Relaxed);
        } else if address == 2 {
            let reverse = u16::from_be_bytes([frame[4], frame[5]]) as u32;
            // Same peak-hold reasoning as forward power just above.
            *rev_acc = if reverse >= *rev_acc { reverse } else { *rev_acc - (*rev_acc - reverse) / 256 };
            tx_reverse_power.store(*rev_acc, Ordering::Relaxed);
        } else if address == 0 {
            adc0_overload.store(frame[4] & 0x01 != 0, Ordering::Relaxed);
        } else if address == 4 {
            adc0_overload.store(frame[4] & 0x01 != 0, Ordering::Relaxed);
            adc1_overload.store(frame[5] & 0x01 != 0, Ordering::Relaxed);
        }

        let mut b = 8;
        let iq_samples = (USB_FRAME_SIZE - 8) / ((receivers as usize * 6) + 2);

        for _s in 0..iq_samples {
            for rx in 0..receivers as usize {
                let i = sign_extend_24(frame[b], frame[b + 1], frame[b + 2]);
                b += 3;
                let q = sign_extend_24(frame[b], frame[b + 1], frame[b + 2]);
                b += 3;
                let sample = IqSample { i, q };
                match ps_feedback_indices {
                    Some((rx_fb, _)) if rx as u8 == rx_fb => {
                        push_sample(ps_rx_feedback_iq, sample, PS_FEEDBACK_BUFFER_CAPACITY);
                        rx_fb_pushed += 1;
                    }
                    Some((_, tx_fb)) if rx as u8 == tx_fb => {
                        push_sample(ps_tx_feedback_iq, sample, PS_FEEDBACK_BUFFER_CAPACITY);
                        tx_fb_pushed += 1;
                    }
                    // Diversity: wire 0's raw ADC0 samples go to the
                    // combiner's input queue instead of buffers[0] --
                    // see this function's diversity_enabled doc comment.
                    // Wire 1 (the ADC1 aux feed) needs no special case
                    // here at all: it already lands in buffers[1], which
                    // nothing else reads while reserved.
                    _ if diversity_enabled && rx == 0 => {
                        push_sample(diversity_main_raw_iq, sample, capacity);
                    }
                    _ => push_sample(&buffers[rx], sample, capacity),
                }
            }
            // Radio's own mic ADC sample -- confirmed against piHPSDR's
            // old_protocol.c: signed 16-bit big-endian, immediately
            // after this sample-group's IQ data (same slot this project
            // previously just skipped past). See
            // RadioSession::radio_mic_audio's doc comment.
            let mic_sample = i16::from_be_bytes([frame[b], frame[b + 1]]);
            b += 2;
            *mic_count += 1;
            if *mic_count >= mic_divisor {
                *mic_count = 0;
                push_audio_sample(radio_mic_audio, mic_sample as f32 / 32767.0, RADIO_MIC_AUDIO_CAPACITY);
            }
        }

        carry.drain(0..USB_FRAME_SIZE);
    }

    (rx_fb_pushed, tx_fb_pushed)
}

/// Diversity combiner -- pairs ADC0's raw IQ (`diversity_main_raw_iq`,
/// redirected there by the demux instead of `iq_buffers[0]`, see
/// parse_iq_stream/p2_receiver_loop) with ADC1's raw IQ (`iq_buffers[1]`,
/// the reserved wire-1 slot, untouched by the demux) and pushes the
/// phase/gain-rotated sum into `iq_buffers[0]` -- where SpectrumHandle
/// for receiver 0 already reads from, unmodified. Ported from piHPSDR's
/// own diversity feature (`add_div_iq_samples`/`set_gain_phase` in
/// `~/github/pihpsdr/receiver.c`/`diversity_menu.c`, which the user
/// originally wrote): same formula, same live-adjustable gain(dB)/
/// phase(degrees) semantics -- `amp = 10^(gain_db/20)`, combined =
/// main + amp*(cos(phase)+j*sin(phase))*aux.
///
/// Protocol-agnostic: works identically for P1 (wire 0/1's samples
/// arrive already interleaved, sample-for-sample, within the same USB
/// frame) and P2 (DDC0/DDC1 arrive as independent, potentially jittered
/// UDP packet streams) -- pairs whatever's oldest-available from each
/// side, draining only as many samples as both queues currently have, so
/// a transient one-sided lead just leaves the surplus queued rather than
/// desyncing the pairing (same philosophy as tx.rs's drain_ps_feedback:
/// never touch one queue without the other).
///
/// Spawned whenever `session.diversity_enabled` is true -- either at
/// connect time (see RadioSession::start) or live (P1, see
/// RadioSession::set_diversity_enabled) -- `iq_buffers[1]` is guaranteed
/// to exist by then, since start_protocol1/2 both force
/// `real_receivers.max(2)` whenever diversity is on at connect time (and
/// live toggling on P1 never changes real_receivers, only which wire is
/// actively used -- see set_diversity_enabled).
///
/// `stop` is a DEDICATED flag for this combiner specifically, not
/// `session.stop_flag` (which sender_loop/receiver_loop/etc. all share
/// and which must keep running when diversity is merely toggled off) --
/// see RadioSession::diversity_combiner_stop's doc comment.
fn spawn_diversity_combiner(session: &RadioSession, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let main_raw = Arc::clone(&session.diversity_main_raw_iq);
    let aux_raw = Arc::clone(&session.iq_buffers[1]);
    let output = Arc::clone(&session.iq_buffers[0]);
    let gain_db = Arc::clone(&session.diversity_gain_db);
    let phase_deg = Arc::clone(&session.diversity_phase_deg);
    let sample_rate = Arc::clone(&session.sample_rate);
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let pairs = {
                let main_q = main_raw.lock().unwrap();
                let aux_q = aux_raw.lock().unwrap();
                main_q.len().min(aux_q.len())
            };
            if pairs == 0 {
                // Idle poll -- same interval spectrum.rs's own run() loop
                // uses while its input queue is empty.
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            let amp = 10f32.powf(f32::from_bits(gain_db.load(Ordering::Relaxed)) / 20.0);
            let phase_rad = f32::from_bits(phase_deg.load(Ordering::Relaxed)).to_radians();
            let (cos, sin) = (amp * phase_rad.cos(), amp * phase_rad.sin());
            let mut combined = Vec::with_capacity(pairs);
            {
                let mut main_q = main_raw.lock().unwrap();
                let mut aux_q = aux_raw.lock().unwrap();
                for _ in 0..pairs {
                    let main = main_q.pop_front().unwrap();
                    let aux = aux_q.pop_front().unwrap();
                    let (i0, q0) = (main.i as f32, main.q as f32);
                    let (i1, q1) = (aux.i as f32, aux.q as f32);
                    let i_out = i0 + (cos * i1 - sin * q1);
                    let q_out = q0 + (sin * i1 + cos * q1);
                    // Clamped to the same +/-8_388_607 (24-bit signed)
                    // range every other raw IqSample in this file
                    // represents -- gain > 0dB can genuinely push the sum
                    // outside it.
                    combined.push(IqSample {
                        i: i_out.clamp(-8_388_607.0, 8_388_607.0) as i32,
                        q: q_out.clamp(-8_388_607.0, 8_388_607.0) as i32,
                    });
                }
            }
            let capacity = iq_buffer_capacity_for_rate(sample_rate.load(Ordering::Relaxed));
            for s in combined {
                push_sample(&output, s, capacity);
            }
        }
    })
}

fn sign_extend_24(b0: u8, b1: u8, b2: u8) -> i32 {
    if b0 & 0x80 != 0 {
        i32::from_be_bytes([0xFF, b0, b1, b2])
    } else {
        i32::from_be_bytes([0, b0, b1, b2])
    }
}

fn push_sample(buf: &Arc<Mutex<VecDeque<IqSample>>>, s: IqSample, capacity: usize) {
    let mut q = buf.lock().unwrap();
    if q.len() >= capacity {
        q.pop_front();
    }
    q.push_back(s);
}

fn push_audio_sample(buf: &Arc<Mutex<VecDeque<f32>>>, s: f32, capacity: usize) {
    mic_trace(s);
    let mut q = buf.lock().unwrap();
    if q.len() >= capacity {
        q.pop_front();
    }
    q.push_back(s);
}

// ---------------------------------------------------------------------
// Protocol 2
//
// Unlike Protocol 1's single shared port, P2 uses four fixed destination
// ports on the radio (General/DDC-specific/TX-specific/High-priority),
// and the radio streams data back to whatever address+port the host
// used to make contact -- so one unconnected local socket handles
// everything, with incoming packets demultiplexed by source port.
//
// "Start" is not a dedicated command: setup packets are sent once
// (General, DDC-specific, TX-specific), then a High Priority packet
// with the run bit set actually starts streaming. All four are then
// resent together on the keep-alive timer, since the radio drops back
// to standby if it doesn't see a C&C packet within ~1 second.
// ---------------------------------------------------------------------

/// phase_word[31:0] = 2^32 * frequency(Hz) / DSP clock frequency (Hz),
/// after frequency calibration (FREQ_CORRECTION).
fn phase_word(freq_hz: u32) -> u32 {
    ((4294967296.0_f64 * freq_hz as f64 * freq_correction()) / P2_DSP_CLOCK_HZ) as u32
}

fn start_protocol2(
    device: &Device,
    settings: RadioSettings,
    frequency_hz: Arc<AtomicU32>,
    tx_frequency_hz: Arc<AtomicU32>,
    rx_frequency_hz: Arc<AtomicU64>,
    requested_frequency_hz: Arc<AtomicU64>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    rx_attenuation: Arc<AtomicU32>, // P1-only setting; carried here purely to populate RadioSession's shared field
    ps_tx_attenuation: Arc<AtomicU32>, // P1-only setting; carried here purely to populate RadioSession's shared field
    mox: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    rx_audio_to_radio: crate::spectrum::RadioAudioQueue,
    send_rx_audio_to_radio: Arc<AtomicBool>,
    // See RadioSession::hl2_ak4951_codec's doc comment.
    hl2_ak4951_codec: Arc<AtomicBool>,
    // See RadioSession::new_pa_board's doc comment.
    new_pa_board: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment.
    filter_board: Arc<AtomicU8>,
    // See p1_build_packet's identically-named params' doc comments --
    // only meaningful on P1 (start_protocol1), stored/threaded through
    // unused elsewhere so RadioSession's own field is always populated
    // regardless of board/protocol.
    charly25_preamp1: Arc<AtomicBool>,
    charly25_preamp2: Arc<AtomicBool>,
    // See RadioSession::tx_tail_delay_ms/mox_tail_generation's doc
    // comments -- consumed entirely by RadioSession::set_mox, nothing
    // here needs to read them, just store them into the session.
    tx_tail_delay_ms: Arc<AtomicU32>,
    mox_tail_generation: Arc<AtomicU32>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    tx_audio_source: Arc<AtomicU8>,
    tci_wants_mic: Arc<AtomicBool>,
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    diversity_enabled: Arc<AtomicBool>,
    diversity_gain_db: Arc<AtomicU32>,
    diversity_phase_deg: Arc<AtomicU32>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    // Live -- see RadioSession::puresignal_enabled's doc comment.
    puresignal_enabled: Arc<AtomicBool>,
) -> io::Result<RadioSession> {
    // PureSignal (P2): see ps_feedback_config's doc comment. DDC0/DDC1
    // are reserved ahead of real receivers, which start at DDC2 instead
    // of DDC0 (p2_sender_loop/p2_receiver_loop) -- so real-receiver
    // capacity (and therefore the "Add Receiver" UI cap, which derives
    // from iq_buffers.len()) is reduced by 2 here on any board that
    // supports PS.
    //
    // BUG FIX: this used to leave `settings.receivers` (from the
    // board's discovery reply) unreduced, on the wrong assumption that
    // PS's 2 reserved DDCs came out of that same total "for free". They
    // don't -- p2_sender_loop ADDS 2 reserved entries on top of however
    // many real receivers are active. A user could "Add Receiver" up to
    // the board's full advertised DDC count (e.g. 7) and PS enabled
    // would then request 9 DDCs from a 7-DDC board -- a real wire-level
    // over-request, not just a theoretical one. `.max(1)` after the
    // subtraction matches P1's own equivalent cap (`ps_feedback_config`'s
    // `max_real_receivers`), which also never allows zero real
    // receivers even on boards where PS's fixed reservation would
    // otherwise imply it.
    //
    // BUG FIX (round 2): this used to also gate on `settings.
    // puresignal_enabled`, reserving DDC0/DDC1 only for sessions that
    // started with PS already on -- see start_protocol1's ps_config doc
    // comment for why that's exactly what made a live toggle impossible.
    // `ps_supported` is board support only now, independent of PS's
    // initial (or current) on/off state.
    //
    // `settings.puresignal_reserve` off skips the reservation: no DDC0/
    // DDC1 entries, real receivers start at DDC0 (`ps_supported` is
    // passed to both loops as `ps_reserved`).
    let ps_supported = settings.puresignal_reserve && ps_feedback_config(2, device.board, device.supported_receivers).is_some();
    let mut real_receivers = if ps_supported {
        settings.receivers.max(1).saturating_sub(2).max(1)
    } else {
        settings.receivers.max(1)
    };
    // Diversity: forces at least 2 wire slots -- see start_protocol1's
    // identical handling for the full explanation.
    if settings.diversity_enabled {
        real_receivers = real_receivers.max(2);
    }

    // Confirmed against a working reference (rustyHPSDR): it explicitly
    // sets SO_REUSEADDR and (on Unix) SO_REUSEPORT before binding, via
    // socket2, rather than a plain UdpSocket::bind. Matching that here
    // for correctness/robustness (e.g. faster reconnects after a crash
    // without waiting out TIME_WAIT) -- though these are host-side
    // kernel socket options with no effect on what the radio actually
    // receives, so this isn't expected to explain the state-transition
    // problem specifically.
    let socket_addr: std::net::SocketAddr = "0.0.0.0:0".parse().expect("invalid address");
    let setup_socket = socket2::Socket::new(
        socket2::Domain::for_address(socket_addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    setup_socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        setup_socket.set_reuse_port(true)?;
    }
    setup_socket.bind(&socket_addr.into())?;
    let socket: UdpSocket = setup_socket.into();
    enlarge_receive_buffer(&socket);
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    // Deliberately not calling connect(): we need to both send to four
    // different destination ports on the radio and receive from several
    // different source ports (1025 status, 1035+ IQ, etc.) on the radio.
    let radio_ip = device.address.ip();
    // See RadioSession::stop_socket's doc comment (P1's own copy has the
    // full story) -- cloned now, before `socket` gets consumed by the
    // sender/receiver threads below.
    let stop_socket = socket.try_clone()?;
    // An ANAN G2 from its own Pi: the same packets go to its FPGA through
    // XDMA instead (see P2Socket). The UDP socket above then carries
    // nothing.
    let saturn = if device.is_saturn_xdma() { Some(crate::saturn::SaturnLink::open()?) } else { None };
    let socket = match &saturn {
        Some(link) => P2Socket::Saturn(Arc::clone(link)),
        None => P2Socket::Udp(socket),
    };
    // See RadioSession::disable_pa's doc comment.
    let disable_pa = Arc::new(AtomicBool::new(false));
    let tune_active = Arc::new(AtomicBool::new(false));
    // See RadioSession::oc_rx/oc_tx's doc comments.
    let oc_rx = Arc::new(AtomicU8::new(0));
    let oc_tx = Arc::new(AtomicU8::new(0));
    // See RadioSession::rit_enabled/xit_enabled's doc comments -- seeded
    // from `settings`, see start_protocol1's identical treatment.
    let rit_enabled = Arc::new(AtomicBool::new(settings.rit_enabled));
    let rit_offset_hz = Arc::new(AtomicI32::new(settings.rit_offset_hz));
    let xit_enabled = Arc::new(AtomicBool::new(settings.xit_enabled));
    let xit_offset_hz = Arc::new(AtomicI32::new(settings.xit_offset_hz));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let iq_buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>> = (0..real_receivers)
        .map(|_| Arc::new(Mutex::new(VecDeque::with_capacity(IQ_BUFFER_CAPACITY))))
        .collect();

    // Extra receivers beyond the first, pre-sized to whatever was
    // requested (the caller sets settings.receivers from the board's
    // reported capability for P2, reduced above by PS's 2 reserved DDCs
    // when active). None are active until add_receiver() is called --
    // active_receiver_count starts at 1.
    let extra_count = real_receivers.saturating_sub(1) as usize;
    let extra_frequencies_hz: Vec<Arc<AtomicU32>> = (0..extra_count)
        .map(|_| Arc::new(AtomicU32::new(settings.frequency_hz)))
        .collect();
    let extra_sample_rates_hz: Vec<Arc<AtomicU32>> = (0..extra_count)
        .map(|_| Arc::new(AtomicU32::new(settings.sample_rate)))
        .collect();
    let extra_adcs: Vec<Arc<AtomicU32>> = (0..extra_count).map(|_| Arc::new(AtomicU32::new(0))).collect();
    // Diversity reserves wire 1 out of "Add Receiver"'s reach -- see
    // start_protocol1's identical handling for the full explanation.
    let active_receiver_count =
        Arc::new(AtomicU32::new(if settings.diversity_enabled { 2 } else { 1 }));
    // Shared between the sender and receiver threads: set by
    // p2_receiver_loop when the radio's own high-priority status
    // packet arrives, consumed by p2_sender_loop to send an immediate
    // response rather than waiting for content to change or the next
    // keepalive tick.
    let hp_request = Arc::new(AtomicBool::new(false));

    let sender_socket = socket.try_clone()?;
    let sender_stop = Arc::clone(&stop_flag);
    let sender_frequency = Arc::clone(&frequency_hz);
    let sender_tx_frequency = Arc::clone(&tx_frequency_hz);
    let sender_sample_rate = Arc::clone(&sample_rate);
    let sender_adc = Arc::clone(&adc);
    let sender_rx_antenna = Arc::clone(&rx_antenna);
    let sender_tx_antenna = Arc::clone(&tx_antenna);
    let sender_new_pa_board = Arc::clone(&new_pa_board);
    let sender_disable_pa = Arc::clone(&disable_pa);
    let sender_oc_rx = Arc::clone(&oc_rx);
    let sender_oc_tx = Arc::clone(&oc_tx);
    let sender_extra_frequencies = extra_frequencies_hz.clone();
    let sender_extra_sample_rates = extra_sample_rates_hz.clone();
    let sender_extra_adcs = extra_adcs.clone();
    let sender_active_count = Arc::clone(&active_receiver_count);
    // See TxEnd -- shared by p2_sender_loop, p2_tx_iq_loop and the session.
    let tx_end = TxEnd::default();
    let sender_tx_end = tx_end.clone();
    let sender_mox = Arc::clone(&mox);
    let sender_tx_power_watts = Arc::clone(&tx_power_watts);
    let sender_cw_keyer = Arc::clone(&cw_keyer);
    let sender_cw_mode_active = Arc::clone(&cw_mode_active);
    let sender_pa_gain_db = Arc::clone(&pa_gain_db);
    let sender_hp_request = Arc::clone(&hp_request);
    let sender_ps_tx_attenuation = Arc::clone(&ps_tx_attenuation);
    let sender_rx_attenuation = Arc::clone(&rx_attenuation);
    let sender_mic_ptt_enabled = Arc::clone(&mic_ptt_enabled);
    let sender_mic_bias_enabled = Arc::clone(&mic_bias_enabled);
    let sender_mic_ptt_on_tip = Arc::clone(&mic_ptt_on_tip);
    let sender_filter_board = Arc::clone(&filter_board);
    let num_adcs = device.adcs;
    let is_orion2 = device.board == Boards::Orion2;
    // Live -- see RadioSession::diversity_enabled's doc comment.
    let sender_diversity_enabled = Arc::clone(&diversity_enabled);
    // Live -- see RadioSession::puresignal_enabled's doc comment.
    let sender_puresignal_enabled = Arc::clone(&puresignal_enabled);
    // See RadioSession::powered.
    let powered = Arc::new(AtomicBool::new(settings.powered));
    let sender_powered = Arc::clone(&powered);
    // Counted by p2_receiver_loop; p2_sender_loop logs when it stops.
    let received_packets = Arc::new(AtomicU64::new(0));
    let sender_received_packets = Arc::clone(&received_packets);
    let sender_thread = thread::spawn(move || {
        p2_sender_loop(
            sender_socket,
            radio_ip,
            num_adcs,
            is_orion2,
            sender_frequency,
            sender_tx_frequency,
            sender_sample_rate,
            sender_adc,
            sender_rx_antenna,
            sender_tx_antenna,
            sender_new_pa_board,
            sender_disable_pa,
            sender_oc_rx,
            sender_oc_tx,
            sender_extra_frequencies,
            sender_extra_sample_rates,
            sender_extra_adcs,
            sender_active_count,
            sender_mox,
            sender_tx_end,
            sender_tx_power_watts,
            sender_cw_keyer,
            sender_cw_mode_active,
            sender_pa_gain_db,
            sender_hp_request,
            ps_supported,
            sender_puresignal_enabled,
            sender_ps_tx_attenuation,
            sender_rx_attenuation,
            sender_mic_ptt_enabled,
            sender_mic_bias_enabled,
            sender_mic_ptt_on_tip,
            sender_filter_board,
            sender_diversity_enabled,
            sender_powered,
            sender_received_packets,
            sender_stop,
        );
    });

    let tx_iq_socket = socket.try_clone()?;
    let tx_iq_stop = Arc::clone(&stop_flag);
    let tx_iq_mox = Arc::clone(&mox);
    let tx_iq_buffer = Arc::clone(&tx_iq);
    let tx_iq_end = tx_end.clone();
    let tx_iq_cw = Arc::clone(&cw_mode_active);
    let tx_iq_thread = thread::spawn(move || {
        p2_tx_iq_loop(tx_iq_socket, radio_ip, tx_iq_mox, tx_iq_end, tx_iq_cw, tx_iq_buffer, tx_iq_stop);
    });

    let rx_audio_socket = socket.try_clone()?;
    let rx_audio_stop = Arc::clone(&stop_flag);
    let rx_audio_mox = Arc::clone(&mox);
    let rx_audio_send_flag = Arc::clone(&send_rx_audio_to_radio);
    let rx_audio_buffer = Arc::clone(&rx_audio_to_radio);
    let rx_audio_cw_mode_active = Arc::clone(&cw_mode_active);
    let rx_audio_powered = Arc::clone(&powered);
    let rx_audio_thread = thread::spawn(move || {
        p2_rx_audio_loop(
            rx_audio_socket,
            radio_ip,
            rx_audio_mox,
            rx_audio_send_flag,
            rx_audio_buffer,
            rx_audio_cw_mode_active,
            rx_audio_powered,
            rx_audio_stop,
        );
    });

    let receiver_socket = socket.try_clone()?;
    let receiver_stop = Arc::clone(&stop_flag);
    let receiver_buffers = iq_buffers.clone();
    let receiver_sample_rate = Arc::clone(&sample_rate);
    let receiver_hp_request = Arc::clone(&hp_request);
    let receiver_tx_forward_power = Arc::clone(&tx_forward_power);
    let receiver_tx_reverse_power = Arc::clone(&tx_reverse_power);
    let receiver_adc0_overload = Arc::clone(&adc0_overload);
    let receiver_adc1_overload = Arc::clone(&adc1_overload);
    let receiver_cw_ptt_active = Arc::clone(&cw_ptt_active);
    let receiver_cw_paddle_contacts = Arc::clone(&cw_paddle_contacts);
    let receiver_tx_fifo_underrun = Arc::clone(&tx_fifo_underrun);
    let receiver_tx_fifo_overrun = Arc::clone(&tx_fifo_overrun);
    let receiver_ps_rx_feedback_iq = Arc::clone(&ps_rx_feedback_iq);
    let receiver_ps_tx_feedback_iq = Arc::clone(&ps_tx_feedback_iq);
    let receiver_radio_mic_audio = Arc::clone(&radio_mic_audio);
    // Live -- see RadioSession::diversity_enabled's doc comment.
    let receiver_diversity_enabled = Arc::clone(&diversity_enabled);
    let receiver_diversity_main_raw_iq = Arc::clone(&diversity_main_raw_iq);
    // Live -- see RadioSession::puresignal_enabled's doc comment.
    let receiver_puresignal_enabled = Arc::clone(&puresignal_enabled);
    let lost_packets = Arc::new(AtomicU64::new(0));
    let receiver_lost_packets = Arc::clone(&lost_packets);
    let receiver_received_packets = Arc::clone(&received_packets);
    let receiver_thread = thread::spawn(move || {
        p2_receiver_loop(
            receiver_socket,
            receiver_buffers,
            receiver_sample_rate,
            receiver_hp_request,
            receiver_tx_forward_power,
            receiver_tx_reverse_power,
            receiver_adc0_overload,
            receiver_cw_ptt_active,
            receiver_cw_paddle_contacts,
            receiver_adc1_overload,
            receiver_tx_fifo_underrun,
            receiver_tx_fifo_overrun,
            ps_supported,
            receiver_puresignal_enabled,
            receiver_ps_rx_feedback_iq,
            receiver_ps_tx_feedback_iq,
            receiver_radio_mic_audio,
            receiver_diversity_enabled,
            receiver_diversity_main_raw_iq,
            receiver_lost_packets,
            receiver_received_packets,
            receiver_stop,
        );
    });

    // See RadioSession::mute_local_audio_for_tci's doc comment -- only
    // ever read/written from main.rs's UI thread and spectrum.rs's
    // background loop, no sender/receiver thread here needs it.
    let mute_local_audio_for_tci = Arc::new(AtomicBool::new(false));

    Ok(RadioSession {
        iq_buffers,
        frequency_hz,
        tx_frequency_hz,
        rx_frequency_hz,
        rx_rf_offset_hz: Arc::default(),
        vfo_b: Arc::default(),
        hl2_io_board: Arc::default(),
        requested_frequency_hz,
        sample_rate,
        adc,
        rx_antenna,
        tx_antenna,
        disable_pa,
        tune_active,
        oc_rx,
        oc_tx,
        rx_attenuation,
        ps_tx_attenuation,
        extra_frequencies_hz,
        extra_sample_rates_hz,
        extra_adcs,
        active_receiver_count,
        ps_rx_feedback_iq,
        ps_tx_feedback_iq,
        mox,
        tx_end,
        tx_tail_delay_ms,
        mox_tail_generation,
        mute_local_audio_for_tci,
        rit_enabled,
        rit_offset_hz,
        xit_enabled,
        xit_offset_hz,
        tx_iq,
        tci_tx_audio,
        tci_tx_gain,
        rx_audio_to_radio,
        send_rx_audio_to_radio,
        radio_audio_mix: Arc::default(),
        hl2_ak4951_codec,
        new_pa_board,
        filter_board,
        charly25_preamp1,
        charly25_preamp2,
        radio_mic_audio,
        tx_audio_source,
        tci_wants_mic,
        mic_ptt_enabled,
        mic_bias_enabled,
        mic_ptt_on_tip,
        diversity_enabled,
        diversity_gain_db,
        diversity_phase_deg,
        diversity_main_raw_iq,
        puresignal_enabled,
        tx_power_watts,
        cw_keyer,
        cw_mode_active,
        pa_gain_db,
        tx_forward_power,
        tx_reverse_power,
        adc0_overload,
        adc1_overload,
        cw_ptt_active,
        cw_paddle_contacts,
        tx_fifo_underrun,
        tx_fifo_overrun,
        lost_packets,
        received_packets,
        stop_flag,
        sender_thread: Some(sender_thread),
        receiver_thread: Some(receiver_thread),
        tx_iq_thread: Some(tx_iq_thread),
        rx_audio_thread: Some(rx_audio_thread),
        diversity_combiner_thread: None, // set by RadioSession::start right after this returns, if diversity_enabled
        diversity_combiner_stop: None,
        protocol: 2,
        radio_ip,
        stop_socket,
        is_ozy: false,
        saturn,
        powered,
        ozy_versions: None,
        ozy_atlas: None,
        ozy_i2c_thread: None,
        is_rx888: false,
        usb_control_thread: None,
        rtlsdr_mac: None,
        rtlsdr_controls: None,
        mirisdr_mac: None,
        pluto_addr: None,
        pluto_scan: None,
        pluto_tx_stop: None,
        dongle_rate: None,
    })
}

// Confirmed against the protocol spec (fields only defined through
// byte 59) and the very first reference capture (General packet
// captured at exactly 60 bytes): unlike DDC-specific/High-Priority,
// which really are P2_PACKET_SIZE (1444) uniformly, the General
// packet is only 60 bytes. This was wrong for this entire project --
// sent as the full 1444 bytes -- until this fix. If the radio's
// firmware validates packet length against expected size per type
// (plausible for embedded/FPGA firmware), a wrong-sized General
// packet could be silently rejected or mishandled -- which would mean
// none of byte 58's PA-enable or byte 59's Alex-enable were ever
// actually being applied, regardless of how correct their bit values
// were, explaining "PA-enable and Alex-enable bits confirmed correct
// byte-for-byte, yet the radio never transitions" perfectly.
const P2_GENERAL_PACKET_SIZE: usize = 60;

fn p2_general_packet(seq: u32, num_adcs: u8, disable_pa: bool, filter_board: u8) -> [u8; P2_GENERAL_PACKET_SIZE] {
    let mut p = [0u8; P2_GENERAL_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());
    p[4] = 0x00; // General packet command
    // Bytes 5..33: DDC/DUC/high-priority/audio/IQ port overrides, left at
    // zero throughout so the radio uses its documented default ports.
    p[23] = 0x00; // wideband not enabled
    p[37] = 0x08; // bit 3: send DDC/DUC tuning as phase word (required by all current FPGA code)
    p[38] = 0x01; // bit 0: enable hardware watchdog timer (auto-standby on lost link)
    // Confirmed against a working reference (rustyHPSDR): this was
    // missing entirely before. Without the PA itself enabled here, the
    // radio may never actually transition into transmit regardless of
    // MOX/TR_RELAY/filter word all being correct -- a strong candidate
    // for the root cause of "no state transition at all".
    // See RadioSession::disable_pa's doc comment -- matches piHPSDR's own
    // `!pa_enabled || band->disablePA` check at this exact byte
    // (new_protocol.c), so a transverter's low-level IF input never sees
    // the internal PA turned on.
    p[58] = if disable_pa { 0x00 } else { 0x01 };
    // ROOT CAUSE FIX (2026-10-02): this was unconditional -- byte 59
    // (Alex0/Alex1 enable) was sent as if filter_board was ALWAYS ALEX,
    // regardless of what's actually fitted. Confirmed against piHPSDR's
    // new_protocol.c: this byte is explicitly 0 (the buffer's own
    // memset default) for every filter_board value except ALEX -- not
    // even APOLLO sets it, so this project's default (see
    // RadioSession::filter_board's doc comment) keeps every existing
    // Alex-equipped setup's exact prior wire behavior, while a plain
    // Hermes/Metis board with nothing fitted can now genuinely select
    // None and stop sending it.
    if filter_board == FILTER_BOARD_ALEX {
        p[59] = if num_adcs == 2 { 0x03 } else { 0x01 }; // enable Alex0 (+ Alex1 if this board has 2 ADCs)
    }
    // Apollo's PA/tuner-enable bit -- ORed onto the SAME byte as the PA-
    // enable bit above (0x01), confirmed against piHPSDR's
    // new_protocol.c (`general_buffer[58]|=0x02`), unconditional once
    // selected (not gated on mox/tune, unlike P1's equivalent bits).
    if filter_board == FILTER_BOARD_APOLLO {
        p[58] |= 0x02;
    }
    p
}

/// `ps_mox_gate`: `Some(should_stream)` whenever the caller has
/// prepended 2 entries to sample_rates_hz/adcs for DDC0 (RX-feedback)/
/// DDC1 (TX-feedback) ahead of any real receivers -- on P2 this is
/// unconditional (see start_protocol2's ps_supported doc comment: wire
/// capacity is always reserved), so in practice `p2_sender_loop` always
/// passes `Some`, with `should_stream` itself carrying PureSignal's live
/// on/off flag ANDed with MOX (`None` is only reachable if some future
/// change reintroduces a genuinely-no-capacity-reserved case). Confirmed
/// against piHPSDR's new_protocol.c PS-specific branch: those two DDCs'
/// enable bits are gated on MOX (only stream feedback while
/// transmitting, unlike real receivers which stay enabled regardless),
/// and a "sync DDC1 to DDC0" flag at byte 1363 is required since DDC1
/// has no independent enable bit of its own -- it only streams by
/// riding DDC0's.
fn p2_ddc_specific_packet(
    seq: u32,
    sample_rates_hz: &[u32],
    adcs: &[u32],
    num_adcs: u8,
    ps_mox_gate: Option<bool>,
) -> [u8; P2_PACKET_SIZE] {
    let mut p = [0u8; P2_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());
    p[4] = num_adcs.max(1); // number of ADCs the board actually has

    // Dither/random: confirmed 0 (both off) against a working reference
    // capture -- corrects an earlier unconfirmed assumption here that
    // these should be all-1s ("off produces worse ADC noise"). Left at
    // 0 to match what's actually been observed working.
    p[5] = 0;
    p[6] = 0;

    // Enable bits for DDC0..DDCn-1 (byte 7 covers DDC0-7; we don't
    // support boards with more than 8 DDCs in this pass).
    let n = sample_rates_hz.len().min(8);
    p[7] = match ps_mox_gate {
        Some(mox_on) => {
            // BUG FIX: bit 0 (DDC0) only, gated on MOX; bits 2.. (real
            // receivers) always enabled, same as the non-PS formula
            // below just shifted up by the 2 reserved slots. Previously
            // set BOTH bits 0 AND 1 (0x03) -- confirmed wrong against
            // piHPSDR's new_protocol.c, which sets ONLY
            // `receive_specific_buffer[7] |= 1` (bit 0) for every
            // PureSignal-while-transmitting case, relying entirely on
            // the "sync DDC1 to DDC0" byte below to have the radio's
            // firmware embed DDC1's (ADC1/TX-feedback loopback) samples
            // into DDC0's own packet stream, hardware-synchronized --
            // DDC1 is never independently enabled (`rxcase[1]` stays
            // `RXACTION_SKIP` in every PS case in
            // update_action_table()). Explicitly enabling DDC1's own
            // bit here, on top of the sync byte, produced two
            // independently-timed streams instead of one truly
            // hardware-synced one -- confirmed via real hardware A/B
            // against piHPSDR on the same radio/antenna port/drive
            // level (piHPSDR: Feedback Level 158 at 75W; hpsdr-rs stuck
            // at 37-63 with this bug). See p2_parse_ps_feedback_packet's
            // doc comment for the matching receive-side fix.
            let real_n = n.saturating_sub(2).min(6);
            let real_bits: u8 = if real_n > 0 { (((1u16 << real_n) - 1) << 2) as u8 } else { 0 };
            let fb_bits: u8 = if mox_on { 0x01 } else { 0x00 };
            real_bits | fb_bits
        }
        None => {
            if n >= 8 {
                0xFF
            } else {
                ((1u16 << n) - 1) as u8
            }
        }
    };

    // Each DDC's config is a 6-byte entry starting at byte 17: ADC(1),
    // rate(2, ksps big-endian), CIC1(1), CIC2(1), sample size(1).
    for (i, &rate) in sample_rates_hz.iter().enumerate() {
        let base = 17 + i * 6;
        if base + 6 > P2_PACKET_SIZE {
            break; // more receivers than fit in the packet -- shouldn't happen in practice
        }
        let adc = adcs.get(i).copied().unwrap_or(0);
        p[base] = adc as u8;
        let rate_ksps = (rate / 1000) as u16;
        p[base + 1..base + 3].copy_from_slice(&rate_ksps.to_be_bytes());
        // BUG FIX: DDC1's "sample size" byte goes at base+3, NOT base+5
        // like every other DDC's entry (including DDC0's, right next to
        // it), when it's the PS-reserved TX-feedback slot (i==1 while
        // ps_mox_gate is active). Confirmed via a real packet capture
        // A/B against piHPSDR on the same radio: piHPSDR's own
        // new_protocol.c writes `receive_specific_buffer[26]=24` for
        // this entry (base+3, base=23), leaving base+5 (byte 28) at 0 --
        // NOT the `[28]=24` the general per-DDC pattern (and every other
        // DDC's own entry, confirmed byte-identical in both captures)
        // would suggest. Whether that's an intentional protocol quirk
        // for the synced/virtual DDC1 slot or a piHPSDR-side oddity
        // doesn't matter -- it's what the confirmed-working reference
        // actually sends, byte-for-byte, and hpsdr-rs's own PS
        // calibration reliably failed (WDSP's rxscheck rejecting every
        // fit attempt) sending the "logically consistent" but different
        // base+5 position instead.
        if ps_mox_gate.is_some() && i == 1 {
            p[base + 3] = 24;
        } else {
            p[base + 5] = 24; // sample size, bits
        }
    }

    if ps_mox_gate.is_some() {
        p[1363] = 0x02; // sync DDC1 to DDC0 -- DDC1 has no enable bit of its own
    }

    p
}

// Confirmed by the user: unlike the other three C&C packet types
// (General/DDC-specific/High-Priority), which really are P2_PACKET_SIZE
// (1444) uniformly, the TX-specific packet is only 60 bytes. An earlier
// version of this file sent it at the full 1444 bytes, which was wrong
// -- see p2_tx_specific_packet.
const P2_TX_SPECIFIC_PACKET_SIZE: usize = 60;

#[allow(clippy::too_many_arguments)]
fn p2_tx_specific_packet(
    seq: u32,
    mic_ptt_enabled: bool,
    mic_bias_enabled: bool,
    mic_ptt_on_tip: bool,
    mic_boost: bool,
    // See MIC_XLR.
    mic_xlr: bool,
    mox_on: bool,
    ps_tx_attenuation: u8,
    // See RadioSession::cw_keyer/cw_mode_active's doc comments.
    cw_keyer: CwKeyerValues,
    cw_mode_active: bool,
) -> [u8; P2_TX_SPECIFIC_PACKET_SIZE] {
    let mut p = [0u8; P2_TX_SPECIFIC_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());
    // Number of DACs -- confirmed by the user: always 1, not gated on
    // mox_on. Correcting an earlier assumption here (this used to
    // toggle 0/1 with mox_on on the theory that 0 "disables the DUC
    // output path" when not transmitting) -- actual key/unkey is
    // handled entirely by the High Priority packet's MOX bit and
    // Alex's TR_RELAY flag, not by this count.
    p[4] = 1;
    // Confirmed against a working reference (rustyHPSDR) that this
    // packet does NOT carry a DUC rate/sample-size field at bytes
    // 14..17 -- an earlier version of this file invented one there,
    // which was wrong; removed.
    //
    // Byte 5 -- CW sidetone/keyer-mode/breakin flags; bytes 6-12 --
    // sidetone volume/frequency, keyer speed/weight, hang time. This
    // project's own earlier real working-session capture confirmed
    // these bytes non-zero (byte 5=0x11, byte 6=0x14, bytes 7-8=0x028a
    // (650Hz), byte 9=0x0c (12wpm), byte 10=0x1e, bytes 11-12=0x012c
    // (300ms)) -- cross-validated byte-for-byte against piHPSDR's
    // new_protocol.c (its own CW-config block for this exact packet),
    // which is what the bit layout below is built from. Sent
    // unconditionally like every other byte in this packet; byte 5's
    // own 0x02 bit (and everything else in it) only actually takes
    // effect while cw_mode_active is true, same "always sent, only
    // meaningful while active" convention as tx_power_watts.
    let mut b5 = 0u8;
    if cw_mode_active {
        b5 |= 0x02; // CW enable
        if cw_keyer.sidetone_volume != 0 {
            b5 |= 0x10; // sidetone on
        }
        b5 |= 0x80; // breakin/hang -- see CwKeyerAtomics's doc comment
                    // for why this is always set once CW-enabled rather
                    // than a separate on/off control: hang_time itself
                    // (bytes 11-12 below) is the adjustable "how long".
        b5 |= match cw_keyer.mode {
            CW_KEYER_MODE_IAMBIC_A => 0x08,
            CW_KEYER_MODE_IAMBIC_B => 0x28,
            _ => 0x00, // CW_KEYER_MODE_STRAIGHT (referenced in main.rs's mode selector)
        };
    }
    p[5] = b5;
    // 0-127, same range as P1's C2 -- an earlier version of this
    // comment claimed P2 gets the "full 0-255 byte", but deskHPSDR
    // (see CwKeyerValues::ptt_delay_byte's doc comment for why that
    // reference is trusted here) caps this at 127 in its own CW menu
    // UI unconditionally (both protocols) and masks with `& 0x7F` when
    // building this exact byte regardless of what's configured --
    // matched here as a precaution even though this project's own
    // default (50) was never near the old 255 ceiling.
    p[6] = cw_keyer.sidetone_volume.min(127) as u8;
    let sidetone_freq = cw_keyer.sidetone_freq_hz.min(u16::MAX as u32) as u16;
    p[7..9].copy_from_slice(&sidetone_freq.to_be_bytes());
    p[9] = cw_keyer.speed_wpm.min(255) as u8;
    p[10] = cw_keyer.weight.min(255) as u8;
    let hang_time = cw_keyer.hang_time_ms.min(u16::MAX as u32) as u16;
    p[11..13].copy_from_slice(&hang_time.to_be_bytes());
    // Byte 13 -- see CwKeyerValues::ptt_delay_byte's doc comment
    // (deskHPSDR's FPGA-iambic-keyer-bug workaround). Previously left
    // at 0 (this byte's initial value from `[0u8; ...]`, matching
    // piHPSDR mainline's own hardcoded 0) -- a real report (Iambic A/B
    // producing no audible individual sidetone elements at any speed,
    // while straight key -- which never engages the FPGA's iambic
    // engine -- worked correctly) matches this exact known bug.
    p[13] = cw_keyer.ptt_delay_byte();

    // Byte 50 -- mic/line routing flags: bit 0x01 (mic_linein) still
    // left at 0/unimplemented (not requested). Bit 0x02: see MIC_BOOST.
    // Bit 0x20: see MIC_XLR.
    // Bits 0x04/0x08/0x10 confirmed against piHPSDR's new_protocol.c --
    // see RadioSession::mic_ptt_enabled/mic_bias_enabled/
    // mic_ptt_on_tip's doc comments for what each means.
    let mut b50 = 0u8;
    if mic_boost {
        b50 |= 0x02;
    }
    if !mic_ptt_enabled {
        b50 |= 0x04;
    }
    if mic_ptt_on_tip {
        b50 |= 0x08;
    }
    if mic_bias_enabled {
        b50 |= 0x10;
    }
    if mic_xlr {
        b50 |= 0x20;
    }
    p[50] = b50;
    P2_MIC_BITS_SENT.store(b50 as u32, Ordering::Relaxed);

    // BUG FIX: the ADC0/ADC1 step attenuators (bytes 59/58) were never
    // written here at all, staying 0 -- meaning PureSignal's "Feedback
    // Attenuation" setting (already correctly written into the High
    // Priority packet's byte 1443, see p2_high_priority_packet) never
    // actually reached the radio on modern firmware. Confirmed by
    // diffing dl1ycf's more recent piHPSDR fork (~/github/dl1ycf/pihpsdr,
    // src/new_protocol.c) against the original piHPSDR reference used
    // earlier in this project: the newer fork's own comment states
    // outright that the High Priority packet's 1442/1443 attenuator
    // bytes have "no effect according to the latest protocol
    // definition" and are only kept for old firmware -- bytes 58/59
    // here are what current firmware actually uses. This was confirmed
    // as the real gap via real-hardware evidence: raising Feedback
    // Attenuation from 0 to 31dB produced zero measurable change in the
    // RX-feedback envelope actually received (0.40271 vs 0.40270), i.e.
    // the setting was never reaching the hardware at all.
    p[59] = if mox_on { ps_tx_attenuation } else { 0 };
    p[58] = if mox_on { 31 } else { 0 };

    p
}

fn p2_high_priority_packet(
    seq: u32,
    frequencies_hz: &[u32],
    // See alex0_word's identical rx_antenna/tx_antenna doc comment.
    rx_antenna: u32,
    tx_antenna: u32,
    // See RadioSession::new_pa_board's doc comment -- ignored when
    // is_orion2 is true.
    is_orion2: bool,
    new_pa_board: bool,
    mox_on: bool,
    // See RadioSession::disable_pa's doc comment -- passed through to
    // alex0_word so the T/R relay doesn't switch to the internal PA's TX
    // path while a transverter should be driven at low level instead.
    disable_pa: bool,
    // See RadioSession::oc_rx/oc_tx's doc comments -- resolved masks
    // (bits 0-6 = OC1-OC7). oc_tx already has any active Tune mask
    // ORed in by main.rs's per-frame resolution.
    oc_rx: u8,
    oc_tx: u8,
    tx_freq_hz: u32,
    tx_drive: u8,
    ps_tx_attenuation: u8,
    // See RadioSession::rx_attenuation's doc comment -- the plain 0-31
    // dB value, already masked by the caller (p2_sender_loop).
    rx_attenuation: u8,
    // RX2/Alex1 bandpass-filter selection (bytes 1430-1431) -- Some(freq)
    // on Orion2-class boards (see p2_sender_loop's is_orion2/rx2_freq_hz
    // doc comments), None elsewhere (byte pair left at 0, this board
    // family's own default/no-op state). Confirmed against piHPSDR's
    // new_protocol.c: without this, ADC1/RX2 has no bandpass filter path
    // selected at all -- signal-blocking, not just a nicety -- verified
    // by the user on a real ANAN-8000DLE (Orion2 family): correct
    // wiring + correct ADC assignment still produced nothing on RX2
    // until this was identified as the missing piece.
    alex1_rx2_freq_hz: Option<u32>,
    // See RadioSession::puresignal_enabled's doc comment -- live value,
    // read fresh each cycle. Drives ALEX_PS_BIT on both alex0 and alex1
    // (see alex0_word's and this function's own alex1 upper-word doc
    // comments) -- confirmed against deskHPSDR's new_protocol.c
    // (2026-09-08, see memory/wdsp_210_port.md): this bit was completely
    // missing from this project until now, on any board, in any state.
    puresignal_enabled: bool,
) -> [u8; P2_PACKET_SIZE] {
    let mut p = [0u8; P2_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());
    // bit 0: run (unchanged -- already confirmed working for RX).
    //
    // MOX/PTT bit position is NOT confirmed against your reference.
    // Deliberately placed at bit 1 rather than reusing/overloading bit
    // 0: if this guess is wrong, the fail mode is "PTT silently
    // doesn't key the radio" (bit 1 turns out to mean something else,
    // or MOX is actually elsewhere), never "the radio transmits when
    // it shouldn't" -- getting this bit wrong must fail closed, not
    // open. Verify against new_protocol.c / the official Ethernet
    // protocol v4.3 spec before relying on this to actually key.
    let mox_bit: u8 = if mox_on { 0x02 } else { 0x00 };
    p[4] = 0x01 | mox_bit;

    // Each DDC's frequency/phase word is a 4-byte big-endian entry
    // starting at byte 9 (DDC0 = 9..13, DDC1 = 13..17, ...).
    for (i, &freq) in frequencies_hz.iter().enumerate() {
        let base = 9 + i * 4;
        if base + 4 > P2_PACKET_SIZE {
            break;
        }
        let phase = phase_word(freq);
        p[base..base + 4].copy_from_slice(&phase.to_be_bytes());
    }

    // TX frequency (bytes 329..333) and TX drive/power level (byte
    // 345, 0-255). The caller gives 0 for drive while receiving, unless
    // the radio's own CW keyer may key the transmitter (see
    // KEYER_DRIVE_ALLOWED): then the drive has to be there before the
    // key goes down, as deskHPSDR sends it.
    p[329..333].copy_from_slice(&phase_word(tx_freq_hz).to_be_bytes());
    p[345] = tx_drive;

    // Open Collector outputs -- high-priority byte 1401. BUG FIX:
    // never written at all before this, staying at the zero-
    // initialized default. Confirmed against piHPSDR's new_protocol.c:
    // `high_priority_buffer_to_radio[1401] = (rxband|txband)->OCrx/
    // OCtx << 1` (bit 0 unused, OC1-OC7 in bits 1-7).
    p[1401] = (if mox_on { oc_tx } else { oc_rx }) << 1;

    // Orion2-family boards (ANAN-7000/8000/DLE): when the RX antenna
    // preference is XVTR, also route TX output back out through the same
    // XVTR jack (for an actual transverter IF loop-through -- receiving
    // AND transmitting on the transverter's IF port) -- confirmed
    // against piHPSDR's new_protocol.c: "route TXout to XvtrOut out when
    // using XVTR input... the firmware does a logical AND with the T/R
    // bit such that upon RX, Xvtr port is input, and on TX, Xvrt port is
    // output." Gated on the RX antenna preference alone (not mox_on),
    // same reasoning as p1_build_packet's XVTR-enable bit. A no-op on
    // non-Orion2 boards (this bit has no meaning there) and for anyone
    // not using XVTR as their RX antenna.
    if is_orion2 && rx_antenna == 5 {
        p[1400] |= 0x01;
    }

    // BUG FIX: bytes 1442/1443 (ADC1/ADC0 step attenuators) were never
    // written at all while receiving, staying at the zero-initialized
    // default (0dB, no attenuation, same front-end-overload risk as the
    // P1 gap this mirrors -- see RadioSession::rx_attenuation's doc
    // comment) -- a real report (no RX Attenuation control visible at
    // all for a Protocol 2 connection). Confirmed against piHPSDR's
    // new_protocol.c: "Upon transmitting, set the attenuator of ADC0 to
    // the 'transmitter attenuation' (used in PURESIGNAL signal strength
    // adjustment) and the attenuator of ADC1 to the maximum value (to
    // protect RX2 in DIVERSITY setups)," and while receiving, both ADCs
    // just get the plain user-configured RX attenuation value (ADC1
    // mirrors ADC0 -- this project has no separate per-ADC attenuation
    // setting, same simplification already used elsewhere).
    p[1443] = if mox_on { ps_tx_attenuation } else { rx_attenuation };
    p[1442] = if mox_on { 31 } else { rx_attenuation };

    // Antenna/filter selection is driven by receiver 0's frequency --
    // there's only one Alex front end, shared across all DDCs.
    let primary_freq = frequencies_hz.first().copied().unwrap_or(7_100_000);
    p[1432..1436]
        .copy_from_slice(
            &alex0_word(
                primary_freq,
                rx_antenna,
                tx_antenna,
                mox_on,
                disable_pa,
                puresignal_enabled,
                is_orion2,
                new_pa_board,
            )
            .to_be_bytes(),
        );

    // RX2/Alex1 bandpass filter (bytes 1430-1431) -- see this param's own
    // doc comment. BUG FIX: previously never written at all (stayed
    // 0x0000), leaving RX2's filter bank in whatever state it powered up
    // in -- plausibly no signal path selected, matching a real report of
    // "correct wiring, correct ADC assignment, still nothing on RX2".
    if let Some(rx2_freq) = alex1_rx2_freq_hz {
        p[1430..1432].copy_from_slice(&alex1_word(rx2_freq, mox_on).to_be_bytes());
    }

    // Bytes 1428-1429: alex1's UPPER 16 bits. A previous version of this
    // comment said the v4.3 spec's "Alex0 TX relay pre-stage" field here
    // was left unwritten because piHPSDR/linHPSDR/rustyHPSDR don't set
    // it -- true for that specific TX-antenna-prestage interpretation,
    // but WRONG as a blanket claim about these two bytes: confirmed
    // against deskHPSDR's new_protocol.c (2026-09-08, see
    // memory/wdsp_210_port.md) that this board family's real firmware
    // DOES read meaningful bits here. Per its own comment ("the upper 16
    // bits of alex0 reflect the upper 16 bits of alex1 for the TX case,
    // so if receiving, these bits have the state they would have during
    // transmit"), TR_RELAY and PS_BIT are both set on alex1 UNCONDITIONALLY
    // (not gated on mox_on, unlike their alex0 counterparts) -- alex1 is
    // always a preview of "what alex0 would be if transmitting right
    // now". This was the most likely reason PureSignal's calibration fit
    // stayed broken (CONDNUM/OUTLIERS) on real hardware across every
    // software-side (WDSP-side) change attempted all session: if the
    // radio's own feedback-coupler relay is gated on this bit and it was
    // never being set, the ADC0/ADC1 "feedback" samples calcc.c was
    // fitting curves to were never actually the clean internal
    // PA-coupled signal PureSignal needs, no matter how the DSP side is
    // tuned.
    // REAL REPORT (2026-12-10, G2 Ultra, a Winkeyer into the radio's CW
    // jack): the first element of every over was clipped -- "TI5" copied
    // as "EI5". Only TR_RELAY and PS_BIT were here, not the TX antenna
    // and low-pass filter bits deskHPSDR also puts in ("the state they
    // would have during transmit"). With no TX antenna bit set, the
    // firmware (p2app; see saturn::xdma's high_priority) ignores these
    // bytes and enables the PA from 1432's word, whose T/R bit is set
    // only once MOX arrives from here -- so when the radio's own keyer
    // went to TX first, the PA stayed off until this app mirrored the
    // key into MOX. Now the whole upper half of alex0 as if transmitting.
    let alex1_upper = (alex0_word(
        primary_freq,
        rx_antenna,
        tx_antenna,
        true,
        disable_pa,
        puresignal_enabled,
        is_orion2,
        new_pa_board,
    ) >> 16) as u16;
    p[1428..1430].copy_from_slice(&alex1_upper.to_be_bytes());

    p
}

/// Alex "filter1" register: HPF/preamp selection, LPF selection,
/// antenna, and T/R relay, per the Orion Mk II / ANAN-7000DLE/8000DLE
/// bit table (matches this board -- board type "Orion2"). Other board
/// families use different bit maps entirely (see the Alex appendix),
/// so this specific mapping is board-specific, not a general-protocol
/// constant.
///
/// Bit values and both filter ladders below are a direct, confirmed
/// port of the user's own reference implementation (not a guess) --
/// including the fact that HPF and LPF selection are both set on
/// *every* packet regardless of RX/TX state, with TR_RELAY (bit 27)
/// separately controlling which physical signal path (RX front-end
/// through the HPF bank, or TX output through the LPF bank) is
/// actually connected. Only the antenna/TR_RELAY handling was written
/// by me; the two threshold ladders and every constant value came
/// directly from the user.
#[allow(clippy::too_many_arguments)]
fn alex0_word(
    freq_hz: u32,
    // Raw RX/TX antenna port selections (0=ANT1, 1=ANT2, 2=ANT3, 3=EXT1,
    // 4=EXT2, 5=XVTR) -- see p1_build_packet's identical rx_antenna_val/
    // tx_antenna_val doc comment for why both are needed simultaneously
    // rather than a single mox-resolved value, and AntennaMask's doc
    // comment in main.rs for the value encoding.
    rx_antenna: u32,
    tx_antenna: u32,
    mox_on: bool,
    disable_pa: bool,
    puresignal_enabled: bool,
    // See RadioSession::new_pa_board's doc comment -- ignored when
    // is_orion2 is true.
    is_orion2: bool,
    new_pa_board: bool,
) -> u32 {
    const HPF_13MHZ: u32 = 0x00000002;
    const HPF_20MHZ: u32 = 0x00000004;
    const PREAMP_6M: u32 = 0x00000008;
    const HPF_9_5MHZ: u32 = 0x00000010;
    const HPF_6_5MHZ: u32 = 0x00000020;
    const HPF_1_5MHZ: u32 = 0x00000040;
    const HPF_BYPASS: u32 = 0x00001000;
    const LPF_30_20: u32 = 0x00100000;
    const LPF_60_40: u32 = 0x00200000;
    const LPF_80: u32 = 0x00400000;
    const LPF_160: u32 = 0x00800000;
    const ANT_1: u32 = 0x01000000;
    const ANT_2: u32 = 0x02000000;
    const ANT_3: u32 = 0x04000000;
    const TR_RELAY: u32 = 0x08000000;
    // Bit 18 -- set on alex0 while actually keyed AND PureSignal is
    // enabled, matching deskHPSDR's `if (transmitter->puresignal) { if
    // (xmit) {alex0 |= ALEX_PS_BIT;} ... }` (new_protocol.c, confirmed
    // 2026-09-08 -- see p2_high_priority_packet's alex1-upper-word doc
    // comment for the full rationale and this bit's likely significance:
    // it plausibly gates the board's internal PA-feedback-coupler relay,
    // not just an informational flag).
    const PS_BIT: u32 = 0x00040000;
    const LPF_BYPASS: u32 = 0x20000000;
    const LPF_12_10: u32 = 0x40000000;
    const LPF_17_15: u32 = 0x80000000;

    let f = freq_hz as f64;

    // HPF/preamp ladder ("set BPF" in the reference).
    let hpf = if f < 1_500_000.0 {
        HPF_BYPASS
    } else if f < 2_100_000.0 {
        HPF_1_5MHZ
    } else if f < 5_500_000.0 {
        HPF_6_5MHZ
    } else if f < 11_000_000.0 {
        HPF_9_5MHZ
    } else if f < 22_000_000.0 {
        HPF_13MHZ
    } else if f < 35_000_000.0 {
        HPF_20MHZ
    } else {
        PREAMP_6M
    };

    // LPF ladder -- previously entirely missing in this project (only
    // HPF was ever set), which is the most likely reason TX produced
    // no RF output even after TR_RELAY started being set correctly:
    // with no LPF bits set, the TX output path had no filter selected
    // at all.
    let lpf = if f > 32_000_000.0 {
        LPF_BYPASS
    } else if f > 22_000_000.0 {
        LPF_12_10
    } else if f > 15_000_000.0 {
        LPF_17_15
    } else if f > 8_000_000.0 {
        LPF_30_20
    } else if f > 4_500_000.0 {
        LPF_60_40
    } else if f > 2_400_000.0 {
        LPF_80
    } else if f > 1_500_000.0 {
        LPF_160
    } else {
        LPF_BYPASS
    };

    // Ext1/Ext2/XVTR-in routing (RX-only -- TX always uses a plain
    // ANT1/2/3 relay position, matching this project's own Settings ->
    // Antenna UI, which only ever offers TX EXT/XVTR, so tx_antenna is
    // always 0-2 here) plus the ANT1/2/3 relay-position bits themselves.
    // Both confirmed against piHPSDR's new_protocol.c -- see
    // p1_build_packet's identical (and more heavily commented) P1
    // equivalent for the full per-board-family reasoning; only the bit
    // VALUES differ here, not the resolution logic.
    const ALEX_RX_ANTENNA_XVTR: u32 = 0x00000100;
    const ALEX_RX_ANTENNA_EXT1: u32 = 0x00000200;
    const ALEX_RX_ANTENNA_EXT2: u32 = 0x00000400;
    const ALEX_RX_ANTENNA_BYPASS: u32 = 0x00000800;
    const ANAN7000_RX_SELECT: u32 = 0x00004000;
    let ext_xvtr_selector = if mox_on { tx_antenna } else { rx_antenna };
    let ext = match ext_xvtr_selector {
        // EXT2 on an Orion2-family board (ANAN-7000/8000/DLE) is
        // physically aliased to the SAME jack/bit as EXT1 -- confirmed
        // against piHPSDR's new_protocol.c ("EXT2 with ANAN-7000: does
        // not exist, use EXT1"), not a bug here.
        3 | 4 if is_orion2 => ALEX_RX_ANTENNA_EXT1 | ANAN7000_RX_SELECT,
        3 if new_pa_board => ALEX_RX_ANTENNA_EXT1,
        4 if new_pa_board => ALEX_RX_ANTENNA_EXT2,
        3 => ALEX_RX_ANTENNA_EXT1 | ALEX_RX_ANTENNA_BYPASS,
        4 => ALEX_RX_ANTENNA_EXT2 | ALEX_RX_ANTENNA_BYPASS,
        5 if is_orion2 => ALEX_RX_ANTENNA_XVTR | ANAN7000_RX_SELECT,
        5 if new_pa_board => ALEX_RX_ANTENNA_XVTR,
        5 => ALEX_RX_ANTENNA_XVTR | ALEX_RX_ANTENNA_BYPASS,
        _ => 0,
    };
    let ant = if ext_xvtr_selector > 2 {
        // Using Ext1/Ext2/XVTR for RX: the ANT1/2/3 relay position is
        // either left on the TX antenna's own choice (harmless on most
        // boards) or explicitly left disconnected (no ANT_1/2/3 bit set
        // at all) on a "new PA board" unit, whose physical relay wiring
        // does conflict -- see piHPSDR's own "this happens only with the
        // new pa board... here we have to disconnect ANT1,2,3" comment.
        // P2's alex0 has no explicit "disconnect" bit the way P1's C4
        // does -- leaving all three ANT_x bits unset achieves the same
        // physical effect.
        if new_pa_board {
            0
        } else {
            match tx_antenna.min(2) {
                1 => ANT_2,
                2 => ANT_3,
                _ => ANT_1,
            }
        }
    } else {
        match ext_xvtr_selector {
            1 => ANT_2,
            2 => ANT_3,
            _ => ANT_1,
        }
    };

    // See RadioSession::disable_pa's doc comment -- matches piHPSDR's own
    // `!txband->disablePA && pa_enabled` check before setting this bit
    // (new_protocol.c: "Do not switch TR relay to 'TX' if PA is
    // disabled"), so the antenna relay stays on the RX path instead of
    // routing through the internal PA while a transverter should be
    // driven at low level instead.
    let tr = if mox_on && !disable_pa { TR_RELAY } else { 0 };
    let ps = if mox_on && puresignal_enabled { PS_BIT } else { 0 };

    hpf | lpf | ant | ext | tr | ps
}

/// Alex1 "RX2" bandpass filter register, ANAN-7000/8000DLE (Orion2)
/// only -- direct port of piHPSDR's new_protocol.c ORION2-specific
/// block (`alex1|=ALEX_ANAN7000_RX_*`), bit values from its alex.h.
/// Only the low 16 bits are ever used (written to bytes 1430-1431 of
/// the High Priority packet, big-endian) -- unlike alex0_word, RX2 has
/// no separate TX/LPF path of its own to select (its whole purpose is
/// RX, primarily diversity/second-receiver use), just one BPF ladder
/// plus a TX-time ground-protection bit.
fn alex1_word(freq_hz: u32, mox_on: bool) -> u16 {
    const RX_20_15_BPF: u16 = 0x0002;
    const RX_12_10_BPF: u16 = 0x0004;
    const RX_6_PRE_BPF: u16 = 0x0008;
    const RX_40_30_BPF: u16 = 0x0010;
    const RX_80_60_BPF: u16 = 0x0020;
    const RX_160_BPF: u16 = 0x0040;
    const RX_BYPASS_BPF: u16 = 0x1000;
    const RX_GND_ON_TX: u16 = 0x0100;

    let f = freq_hz as f64;
    let bpf = if f < 1_500_000.0 {
        RX_BYPASS_BPF
    } else if f < 2_100_000.0 {
        RX_160_BPF
    } else if f < 5_500_000.0 {
        RX_80_60_BPF
    } else if f < 11_000_000.0 {
        RX_40_30_BPF
    } else if f < 22_000_000.0 {
        RX_20_15_BPF
    } else if f < 35_000_000.0 {
        RX_12_10_BPF
    } else {
        RX_6_PRE_BPF
    };

    // "The main purpose of RX2 is DIVERSITY. Therefore, ground RX2 upon
    // TX *always*" -- piHPSDR's own comment, matched verbatim: protects
    // RX2's front end from the transmitter's RF regardless of whether
    // diversity or an independent second receiver is what's actually
    // using ADC1 right now.
    let gnd = if mox_on { RX_GND_ON_TX } else { 0 };

    bpf | gnd
}

fn p2_sender_loop(
    socket: P2Socket,
    radio_ip: std::net::IpAddr,
    num_adcs: u8,
    // RX2/Alex1 bandpass-filter word (High Priority packet bytes
    // 1430-1431) -- Orion2-class boards only (confirmed against
    // piHPSDR's new_protocol.c: `if (device == NEW_DEVICE_ORION2)`).
    // See p2_high_priority_packet's alex1_rx2_freq_hz doc comment for
    // why this is a real, previously-missing gap: without it, ADC1/RX2
    // has no bandpass filter path selected at all, so nothing gets
    // through regardless of correct wiring/ADC assignment -- confirmed
    // by the user on a real ANAN-8000DLE (an Orion2-family board).
    is_orion2: bool,
    frequency_hz: Arc<AtomicU32>,
    // See RadioSession::tx_frequency_hz's doc comment -- what actually
    // feeds p2_high_priority_packet's tx_freq_hz below, distinct from
    // `frequency_hz` (RX0/dial) so CTUN can be honored for TX.
    tx_frequency_hz: Arc<AtomicU32>,
    sample_rate: Arc<AtomicU32>,
    adc: Arc<AtomicU32>,
    rx_antenna: Arc<AtomicU32>,
    tx_antenna: Arc<AtomicU32>,
    // See RadioSession::new_pa_board's doc comment -- ignored when
    // is_orion2 is true.
    new_pa_board: Arc<AtomicBool>,
    disable_pa: Arc<AtomicBool>,
    // See RadioSession::oc_rx/oc_tx's doc comments.
    oc_rx: Arc<AtomicU8>,
    oc_tx: Arc<AtomicU8>,
    extra_frequencies_hz: Vec<Arc<AtomicU32>>,
    extra_sample_rates_hz: Vec<Arc<AtomicU32>>,
    extra_adcs: Vec<Arc<AtomicU32>>,
    active_receiver_count: Arc<AtomicU32>,
    mox: Arc<AtomicBool>,
    // See TxEnd: the MOX bit stays set while the end of the over goes out.
    tx_end: TxEnd,
    tx_power_watts: Arc<AtomicU32>,
    cw_keyer: Arc<CwKeyerAtomics>,
    cw_mode_active: Arc<AtomicBool>,
    pa_gain_db: Arc<AtomicU32>,
    hp_request: Arc<AtomicBool>,
    // PureSignal -- see ps_feedback_config's doc comment. DDC0/DDC1's
    // config-table entries (frequency/rate/adc) are now sent
    // UNCONDITIONALLY on any board that supports PS (confirmed universal
    // on P2 regardless of board, unlike P1's board-dependent table) --
    // wire capacity for them is reserved for the whole session, see
    // start_protocol2's ps_supported doc comment. This flag's LIVE value
    // (read fresh each cycle, same treatment as diversity_enabled just
    // below) only controls DDC0/DDC1's *enable bits* -- whether they're
    // actually streaming right now -- via ps_mox_gate below.
    //
    // `ps_reserved` false (Settings -> PureSignal -> "Reserve receivers
    // for PureSignal" off at connect): no DDC0/DDC1 entries at all, real
    // receivers start at DDC0 and ps_mox_gate is None.
    ps_reserved: bool,
    puresignal_enabled: Arc<AtomicBool>,
    // See RadioSession::ps_tx_attenuation's doc comment.
    ps_tx_attenuation: Arc<AtomicU32>,
    // See RadioSession::rx_attenuation's doc comment. Unlike P1, this is
    // ALWAYS the plain 0-31 dB meaning here, even on a HermesLite2 --
    // confirmed against piHPSDR's new_protocol.c, which has no
    // have_rx_gain-style special case for this byte at all (that's a P1/
    // command-4 wire-sharing quirk with no equivalent in P2's much less
    // cramped packet layout). Masked to 5 bits below purely as a
    // defensive guard against a stray >31 value left over from a prior
    // P1-HermesLite session on the same radio (config is per-MAC, and
    // that field's OTHER valid range there is 0-60).
    rx_attenuation: Arc<AtomicU32>,
    // See RadioSession::mic_ptt_enabled/mic_bias_enabled/mic_ptt_on_tip's
    // doc comments.
    mic_ptt_enabled: Arc<AtomicBool>,
    mic_bias_enabled: Arc<AtomicBool>,
    mic_ptt_on_tip: Arc<AtomicBool>,
    // See RadioSession::filter_board's doc comment -- consulted by
    // p2_general_packet for Alex0/Alex1's own enable bit (byte 59,
    // ONLY sent when this is ALEX -- see that function's doc comment:
    // confirmed via direct source inspection that piHPSDR leaves this
    // byte at 0 for every other filter_board value, including APOLLO)
    // and Apollo's tuner-enable bit (byte 58). No Charly25 case here --
    // confirmed no P2-specific Charly25 behavior exists in the
    // reference at all.
    filter_board: Arc<AtomicU8>,
    // Diversity -- see RadioSession::diversity_enabled's doc comment.
    // Mutually exclusive with puresignal_enabled (enforced in main.rs's
    // Settings UI), so no interaction with that reserved-DDC scheme
    // above to worry about here. Live -- read fresh each cycle, same as
    // active_receiver_count just above: unlike P1, P2 has no discrete
    // preconfig/Start handshake to replay at all, it just continuously
    // sends updated DDC-specific/High-Priority packets on a timer, so a
    // live toggle needs nothing extra beyond reading this fresh --
    // RadioSession::set_diversity_enabled (bump active_receiver_count,
    // spawn/stop the combiner) already covers the rest.
    diversity_enabled: Arc<AtomicBool>,
    // See RadioSession::powered. Off: one High Priority packet with the
    // run bit clear (as RadioSession::send_stop_command), then nothing;
    // on: the normal packets, whose run bit starts the radio again.
    powered: Arc<AtomicBool>,
    // p2_receiver_loop's packet count: only logged when it stops. Nothing
    // else is needed to start the radio again: as Power on, the packets
    // this loop keeps sending have the run bit set.
    received_packets: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut send_log = NetErrorLog::new("P2: sending to the radio");
    let mut stall = StallWatch::new(received_packets.load(Ordering::Relaxed), Instant::now());
    let mut stall_logged = false;
    let mut general_seq: u32 = 0;
    let mut ddc_seq: u32 = 0;
    let mut tx_seq: u32 = 0;
    let mut hp_seq: u32 = 0;

    // Earlier versions of this loop tried "send only on change" for
    // TX-specific and High-Priority, based on a description of the
    // reference's behavior -- but a closer look at the actual
    // reference (rustyHPSDR) shows all four C&C packets share ONE
    // send trigger on its slow path (`if keepalive || updated { send
    // all four }`), which is what the unconditional periodic send
    // below (every P2_KEEPALIVE_INTERVAL) still mirrors.
    //
    // On top of that slow path, the reference also has a SECOND, much
    // faster path -- confirmed by reading its actual source (rustyHPSDR's
    // protocol2/mod.rs), not inferred: every single incoming
    // High-Priority status packet from the radio (port 1025, arriving
    // roughly every ~1ms while running, confirmed via a real packet
    // capture) immediately triggers an outgoing High-Priority reply,
    // keeping the drive/power byte continuously fresh rather than
    // stale for up to a full P2_KEEPALIVE_INTERVAL. hp_request (set by
    // p2_receiver_loop on every incoming status packet) now actually
    // gates this fast reactive resend below, instead of being
    // tracked-but-unused as before.
    //
    // NOTE on why this exists despite NOT being the fix for the bug
    // that prompted it: this was originally added chasing a report of
    // TX output power bouncing between the expected level and 0W on a
    // steady carrier, on the theory that a stale drive command was the
    // cause. An A/B test (this reactive send on vs. off, same board,
    // same test) showed an identical bounce pattern either way, ruling
    // that out -- the real cause turned out to be a raw single-packet
    // ADC ripple that's apparently normal for this board, made highly
    // visible only because the UI redrew it unsmoothed every frame (see
    // main.rs's smoothed_fwd_power/smoothed_rev_power, which is the
    // actual fix). This reactive send is kept anyway because it's still
    // a real, confirmed improvement over a 250ms-stale drive command
    // matching the reference's own behavior -- just not the fix for
    // that specific bug.
    let mut next_keepalive = Instant::now();
    // Diagnostic only -- edge-triggered (not every send) log of how many
    // DDCs this client is actually asking the radio to enable. Added
    // alongside p2_receiver_loop's "first IQ packet per DDC" log: if
    // `active` reaches 7 here but no IQ ever arrives on DDC4-6's ports,
    // that rules out a client-side bug in *requesting* the extra DDCs
    // and points at the radio itself (hardware/firmware not actually
    // streaming that many concurrent DDCs despite advertising support
    // for them in its discovery reply).
    let mut last_logged_active: Option<usize> = None;
    // Powered off from the start (Discover's "Start powered off"): the
    // radio was never started, so there's nothing to stop.
    let mut last_powered = powered.load(Ordering::Relaxed);

    while !stop.load(Ordering::Relaxed) {
        let now_powered = powered.load(Ordering::Relaxed);
        if now_powered != last_powered {
            if !now_powered {
                let pkt = [0u8; P2_PACKET_SIZE]; // seq 0, run bit clear
                let _ = socket.send_to(&pkt, (radio_ip, P2_HIGH_PRIORITY_PORT));
            }
            // On: send everything at once, rather than at the next
            // keepalive.
            next_keepalive = Instant::now();
            stall.reset(next_keepalive);
            last_powered = now_powered;
        }
        if !now_powered {
            hp_request.store(false, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        let count = received_packets.load(Ordering::Relaxed);
        let now = Instant::now();
        if stall.check(count, now) {
            if !stall_logged {
                eprintln!(
                    "radio: P2: no data from the radio for {:.0} s; still sending, so it starts again when it can",
                    stall.stalled_for(now).as_secs_f64()
                );
                stall_logged = true;
            }
        } else if stall_logged && stall.stalled_for(now) < RX_DATA_STALL_AFTER {
            eprintln!("radio: P2: data from the radio again");
            stall_logged = false;
        }
        let due_for_keepalive = Instant::now() >= next_keepalive;
        let reactive_hp = hp_request.swap(false, Ordering::Relaxed);
        if !due_for_keepalive && !reactive_hp {
            thread::sleep(Duration::from_millis(1));
            continue;
        }

        let active = (active_receiver_count.load(Ordering::Relaxed) as usize).max(1);
        if last_logged_active != Some(active) {
            eprintln!("radio: requesting {active} active DDC(s) from the radio");
            last_logged_active = Some(active);
        }
        // Live -- see this function's diversity_enabled doc comment.
        let now_diversity_enabled = diversity_enabled.load(Ordering::Relaxed);
        let mox_on = tx_end.transmitting(&mox);
        // Still no independent split-VFO control (no way to set a TX
        // frequency other than by CTUN-ing) -- but see
        // RadioSession::tx_frequency_hz's doc comment: this tracks the
        // CTUN frequency while CTUN is on, rather than always mirroring
        // the primary receiver's parked dial frequency. Computed up
        // front (not derived from freqs[0] further down) since
        // PureSignal's reserved DDC0/DDC1 entries need this same value
        // prepended ahead of the real receiver frequencies below.
        let tx_freq_hz = tx_frequency_hz.load(Ordering::Relaxed);

        let mut freqs = Vec::with_capacity(active + 2);
        let mut rates = Vec::with_capacity(active + 2);
        let mut adcs = Vec::with_capacity(active + 2);
        // PureSignal: DDC0 (RX-feedback, ADC0) and DDC1 (TX-feedback,
        // the virtual loopback ADC past this board's real ones) always
        // tuned to the TX frequency and running at a fixed 192ksps --
        // confirmed against piHPSDR's new_protocol.c PS-specific
        // branch. Prepended ahead of any real receivers, which get
        // pushed to DDC2+ as a result -- see p2_ddc_specific_packet's
        // ps_mox_gate param for how their enable bits get gated on MOX
        // separately from these two.
        //
        // BUG FIX: this used to be gated on `puresignal_enabled`
        // (skipped entirely while off), matching the old "wire capacity
        // only reserved when PS starts enabled" scheme -- see
        // start_protocol2's ps_supported doc comment for why that broke
        // a live toggle. Sent unconditionally now (P2's ps_feedback_config
        // has no board exclusion at all, unlike P1's), same as how DDC1's
        // config-table entry is already sent unconditionally for
        // Diversity regardless of whether diversity_enabled is currently
        // true -- only the ENABLE bits (ps_mox_gate below) depend on the
        // live flag.
        if ps_reserved {
            freqs.push(tx_freq_hz);
            rates.push(192_000);
            adcs.push(0);
            freqs.push(tx_freq_hz);
            rates.push(192_000);
            adcs.push(num_adcs as u32);
        }
        let main_freq = frequency_hz.load(Ordering::Relaxed);
        let main_adc = adc.load(Ordering::Relaxed);
        // RX2/Alex1 bandpass filter frequency -- see p2_sender_loop's
        // is_orion2 doc comment. Confirmed against piHPSDR: while
        // diversity is enabled, RX2's filter must track the MAIN
        // receiver's frequency (the two ADCs need to be looking at the
        // same passband to combine meaningfully). BUG FIX: previously
        // this only ever considered wire 1 (an added second receiver)
        // for the non-diversity case, silently ignoring the case where
        // the MAIN receiver's own ADC dropdown is set to 1 -- a real,
        // independently-selectable configuration this project already
        // supports (Settings -> RX -> ADC), and the exact one the user
        // confirmed exhibits this: 40m->20m produces a relay click when
        // the MAIN receiver is on ADC1 (proving that click was actually
        // Alex0 reacting to a frequency change on a receiver whose real
        // analog front end is Alex1, not evidence Alex1 itself was
        // tracking correctly). Priority: main receiver on ADC1 wins
        // (there's only one physical Alex1 board -- if wire 0 itself is
        // using it, that's what matters); otherwise falls back to wire
        // 1's own independent frequency (extra_frequencies_hz[0]), same
        // as an ordinary "Add Receiver" tuned to ADC1. Sent
        // unconditionally whenever this is an Orion2 board, regardless
        // of whether ADC1 is currently in use by anything, matching the
        // reference's own always-on behavior (harmless otherwise).
        let rx2_freq_hz = if now_diversity_enabled || main_adc == 1 {
            main_freq
        } else {
            extra_frequencies_hz.first().map(|f| f.load(Ordering::Relaxed)).unwrap_or(main_freq)
        };
        freqs.push(main_freq);
        rates.push(sample_rate.load(Ordering::Relaxed));
        adcs.push(main_adc);
        for i in 0..active.saturating_sub(1) {
            // Diversity: wire 1 (i==0 here) is the reserved ADC1 aux
            // feed -- never independently tunable, and always ADC1
            // regardless of extra_adcs[0]. See RadioSession::
            // diversity_enabled's doc comment.
            if now_diversity_enabled && i == 0 {
                freqs.push(main_freq);
                rates.push(sample_rate.load(Ordering::Relaxed));
                adcs.push(1);
                continue;
            }
            if let Some(f) = extra_frequencies_hz.get(i) {
                freqs.push(f.load(Ordering::Relaxed));
            }
            if let Some(r) = extra_sample_rates_hz.get(i) {
                rates.push(r.load(Ordering::Relaxed));
            }
            if let Some(a) = extra_adcs.get(i) {
                adcs.push(a.load(Ordering::Relaxed));
            }
        }

        let rx_antenna_now = rx_antenna.load(Ordering::Relaxed);
        let tx_antenna_now = tx_antenna.load(Ordering::Relaxed);
        let new_pa_board_now = new_pa_board.load(Ordering::Relaxed);
        let drive = if mox_on || KEYER_DRIVE_ALLOWED.load(Ordering::Relaxed) {
            drive_byte_for_watts(
                tx_power_watts.load(Ordering::Relaxed) as f32,
                f32::from_bits(pa_gain_db.load(Ordering::Relaxed)),
            )
        } else {
            0
        };
        // BUG FIX: this used to be `puresignal_enabled.then_some(mox_on)`
        // with `puresignal_enabled` meaning "wire capacity reserved at
        // all" (only true for sessions that started with PS on) -- so
        // `None` meant DDC0/DDC1 genuinely weren't in `rates`/`adcs` and
        // p2_ddc_specific_packet's None branch (enable ALL n DDCs) was
        // correct. Now that DDC0/DDC1's config-table entries are always
        // present when wire capacity is reserved (P2 always reserves it,
        // see start_protocol2's ps_supported doc comment), `Some(...)`
        // must stay the live-reserved indicator regardless of PS's
        // current on/off state -- otherwise p2_ddc_specific_packet's
        // None branch would incorrectly enable DDC0/DDC1's bits too
        // (they're now 2 of the `n` entries it counts) whenever PS is
        // simply toggled off. The inner bool -- whether DDC0's enable
        // bit/sync byte should actually be active right now -- is what
        // carries the live on/off + MOX state instead.
        let ps_mox_gate = ps_reserved.then(|| puresignal_enabled.load(Ordering::Relaxed) && mox_on);
        let ps_tx_atten = ps_tx_attenuation.load(Ordering::Relaxed) as u8;
        let rx_atten = (rx_attenuation.load(Ordering::Relaxed) as u8) & 0x1F;

        if due_for_keepalive {
            let general = p2_general_packet(
                general_seq,
                num_adcs,
                disable_pa.load(Ordering::Relaxed),
                filter_board.load(Ordering::Relaxed),
            );
            let ddc = p2_ddc_specific_packet(ddc_seq, &rates, &adcs, num_adcs, ps_mox_gate);
            let tx = p2_tx_specific_packet(
                tx_seq,
                mic_ptt_enabled.load(Ordering::Relaxed),
                mic_bias_enabled.load(Ordering::Relaxed),
                mic_ptt_on_tip.load(Ordering::Relaxed),
                MIC_BOOST.load(Ordering::Relaxed),
                MIC_XLR.load(Ordering::Relaxed),
                mox_on,
                ps_tx_atten,
                CwKeyerValues::load(&cw_keyer),
                cw_mode_active.load(Ordering::Relaxed),
            );
            let hp =
                p2_high_priority_packet(
                    hp_seq,
                    &freqs,
                    rx_antenna_now,
                    tx_antenna_now,
                    is_orion2,
                    new_pa_board_now,
                    mox_on,
                    disable_pa.load(Ordering::Relaxed),
                    oc_rx.load(Ordering::Relaxed),
                    oc_tx.load(Ordering::Relaxed),
                    tx_freq_hz,
                    drive,
                    ps_tx_atten,
                    rx_atten,
                    is_orion2.then_some(rx2_freq_hz),
                    puresignal_enabled.load(Ordering::Relaxed),
                );

            let sends: [(&[u8], u16); 5] = [
                (&general[..], P2_GENERAL_PORT),
                (&ddc[..], P2_DDC_SPECIFIC_PORT),
                // Confirmed against a real working capture: DDC-specific
                // goes out twice per cycle, back-to-back, byte-identical
                // -- not a bug in the reference, an actual quirk of how
                // it talks to the radio.
                (&ddc[..], P2_DDC_SPECIFIC_PORT),
                (&tx[..], P2_TX_SPECIFIC_PORT),
                (&hp[..], P2_HIGH_PRIORITY_PORT),
            ];

            // A failed send (e.g. the network is gone) is logged and the
            // loop carries on: see NetErrorLog. Used to end this thread.
            for (packet, port) in sends {
                if !send_log.check(socket.send_to(packet, (radio_ip, port))) {
                    break;
                }
            }

            general_seq = general_seq.wrapping_add(1);
            ddc_seq = ddc_seq.wrapping_add(1);
            tx_seq = tx_seq.wrapping_add(1);
            hp_seq = hp_seq.wrapping_add(1);
            next_keepalive = Instant::now() + P2_KEEPALIVE_INTERVAL;
        } else {
            // Reactive path -- HP only, matching the reference's own
            // send_high_priority-on-every-status-packet behavior. Kept
            // deliberately minimal (not resending all four) to match
            // what was actually confirmed in the reference source
            // rather than guessing it should be more than that.
            let hp =
                p2_high_priority_packet(
                    hp_seq,
                    &freqs,
                    rx_antenna_now,
                    tx_antenna_now,
                    is_orion2,
                    new_pa_board_now,
                    mox_on,
                    disable_pa.load(Ordering::Relaxed),
                    oc_rx.load(Ordering::Relaxed),
                    oc_tx.load(Ordering::Relaxed),
                    tx_freq_hz,
                    drive,
                    ps_tx_atten,
                    rx_atten,
                    is_orion2.then_some(rx2_freq_hz),
                    puresignal_enabled.load(Ordering::Relaxed),
                );
            send_log.check(socket.send_to(&hp, (radio_ip, P2_HIGH_PRIORITY_PORT)));
            hp_seq = hp_seq.wrapping_add(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn p2_receiver_loop(
    socket: P2Socket,
    buffers: Vec<Arc<Mutex<VecDeque<IqSample>>>>,
    sample_rate: Arc<AtomicU32>,
    hp_request: Arc<AtomicBool>,
    tx_forward_power: Arc<AtomicU32>,
    tx_reverse_power: Arc<AtomicU32>,
    adc0_overload: Arc<AtomicBool>,
    cw_ptt_active: Arc<AtomicBool>,
    cw_paddle_contacts: Arc<AtomicU8>,
    adc1_overload: Arc<AtomicBool>,
    tx_fifo_underrun: Arc<AtomicBool>,
    tx_fifo_overrun: Arc<AtomicBool>,
    // PureSignal -- see p2_sender_loop's matching doc comment. DDC0/
    // DDC1's wire positions are permanently reserved on P2 (ddc_reserved
    // below is unconditionally 2), so this live flag no longer affects
    // the port-to-buffer-index mapping at all -- only whether DDC0's IQ
    // actually gets diverted into the feedback queues (see
    // p2_parse_ps_feedback_packet's doc comment -- DDC0 alone carries
    // both feedback streams interleaved; DDC1 is never independently
    // enabled) versus just being dropped (harmless: nothing else is
    // indexed at DDC0/DDC1 while they're reserved).
    //
    // `ps_reserved` false: nothing is reserved, real receivers start at
    // DDC0 -- see p2_sender_loop's matching param.
    ps_reserved: bool,
    puresignal_enabled: Arc<AtomicBool>,
    ps_rx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    ps_tx_feedback_iq: Arc<Mutex<VecDeque<IqSample>>>,
    radio_mic_audio: Arc<Mutex<VecDeque<f32>>>,
    // Diversity -- see RadioSession::diversity_main_raw_iq's doc comment
    // and parse_iq_stream's identical P1-side handling. Live -- read
    // fresh each packet, same as p2_sender_loop's own live read.
    diversity_enabled: Arc<AtomicBool>,
    diversity_main_raw_iq: Arc<Mutex<VecDeque<IqSample>>>,
    lost_packets: Arc<AtomicU64>,
    received_packets: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = [0u8; P2_PACKET_SIZE + 64];
    // Diagnostic only -- added while chasing a report that extra
    // receivers beyond the 4th show no spectrum/waterfall at all.
    // Logs once, the first time any IQ packet actually arrives from a
    // given DDC's source port, so it's possible to tell "the radio
    // never sends this DDC's IQ at all" (a hardware/firmware/bandwidth
    // limit outside this codebase) apart from "IQ arrives fine but WDSP
    // isn't turning it into spectrum/waterfall pixels" (a WDSP-side
    // issue -- see SpectrumAnalyzer::open's XCreateAnalyzer success
    // check and demod()'s fexchange0 error check).
    // See start_protocol2's ps_supported doc comment: when reserved,
    // DDC0/DDC1's wire positions are held regardless of PureSignal's
    // live on/off state, so real receivers start at DDC2.
    let ddc_reserved: usize = if ps_reserved { 2 } else { 0 };
    let mut ddc_seen = vec![false; buffers.len() + ddc_reserved];
    // Each DDC numbers its own packets (see RadioSession::lost_packets).
    let mut ddc_sequence = vec![SequenceGaps::default(); buffers.len() + ddc_reserved];
    // BUG FIX: forward/reverse power used to be stored as the single
    // latest raw per-packet ADC reading, with only a UI-frame-rate
    // exponential filter downstream of that. Confirmed against
    // piHPSDR's new_protocol.c, which reads the exact same bytes but
    // immediately folds each one into its own 16-sample moving average
    // right here at the packet layer (`fwd_acc = (15*fwd_acc+val)/16`),
    // with an explicit comment that the raw per-packet reading needs
    // this. Real-hardware report: hpsdr-rs's own on-screen TX power
    // cycling 35-55W (roughly matching a smoothed 0W/100W average)
    // while an external wattmeter showed a steady 100W -- diagnostic
    // logging of the raw atomic confirmed it was genuinely alternating
    // between near-zero and full-scale on almost every consecutive
    // packet, with every other real pipeline (TCI audio queue, DUC IQ
    // queue, radio's own TX FIFO) confirmed healthy, i.e. this really
    // is just the expected raw ADC noise piHPSDR's own comment warns
    // about, sampled far too sparsely (once per UI frame, not once per
    // packet) to average out properly. Averaging every packet here
    // instead fixes it at the source rather than papering over it with
    // even heavier UI-side smoothing.
    let mut fwd_acc: u32 = 0;
    let mut rev_acc: u32 = 0;
    // HPSDR_P2_DEBUG set: log the first packet from each of the radio's
    // ports. REAL REPORT (2026-11-04, ANAN-8000DLE, bad network
    // connection): status (1025) and mic (1026) packets arrived but no IQ
    // (1035+) -- which this showed at once.
    let mut ports_seen: Option<Vec<u16>> = std::env::var_os("HPSDR_P2_DEBUG").map(|_| Vec::new());
    // No receive data 3 s after Start: say so in the log, with the ports
    // that did send something. REAL REPORT (2026-12-08, ANAN-8000DLE,
    // Windows 11, Thetis fine on the same PC): discovered, started, and
    // then nothing in the log at all. Windows Firewall lets in replies
    // from the ports we send to (1024-1029, so status on 1025 and mic on
    // 1026) but drops the receive data from 1035 up unless hpsdr-rs is
    // allowed through it; this tells that apart from nothing arriving.
    let started = Instant::now();
    let mut no_iq_reported = false;
    let mut ports_heard: Vec<u16> = Vec::new();
    let mut recv_log = NetErrorLog::new("P2: receiving from the radio");
    while !stop.load(Ordering::Relaxed) {
        if !no_iq_reported && started.elapsed() >= NO_RX_DATA_AFTER && !ddc_seen.contains(&true) {
            no_iq_reported = true;
            log_no_iq(&socket, &ports_heard);
        }
        match recv_log.pass(socket.recv_from(&mut buf)) {
            Ok((n, src)) => {
                let port = src.port();
                if ports_heard.len() < 16 && !ports_heard.contains(&port) {
                    ports_heard.push(port);
                }
                if let Some(seen) = &mut ports_seen {
                    if !seen.contains(&port) {
                        seen.push(port);
                        eprintln!("P2 debug: first packet from {src}, {n} bytes");
                    }
                }
                if port >= P2_DDC0_IQ_PORT
                    && ((port - P2_DDC0_IQ_PORT) as usize) < buffers.len() + ddc_reserved
                {
                    let ddc = (port - P2_DDC0_IQ_PORT) as usize;
                    if !ddc_seen[ddc] {
                        ddc_seen[ddc] = true;
                        eprintln!("radio: first IQ packet received for DDC{ddc} (port {port})");
                    }
                    if n == P2_PACKET_SIZE {
                        received_packets.fetch_add(1, Ordering::Relaxed);
                        let seq = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                        let lost = ddc_sequence[ddc].lost_before(seq);
                        if lost > 0 {
                            lost_packets.fetch_add(lost as u64, Ordering::Relaxed);
                        }
                        let capacity = iq_buffer_capacity_for_rate(sample_rate.load(Ordering::Relaxed));
                        if ps_reserved && puresignal_enabled.load(Ordering::Relaxed) && ddc == 0 {
                            // See p2_parse_ps_feedback_packet's doc comment --
                            // DDC0 alone carries both feedback streams,
                            // interleaved. DDC1 (ddc == 1) is never
                            // independently enabled (see
                            // p2_ddc_specific_packet's fb_bits fix), so no
                            // separate branch for it here.
                            p2_parse_ps_feedback_packet(
                                &buf[..n],
                                &ps_rx_feedback_iq,
                                &ps_tx_feedback_iq,
                                PS_FEEDBACK_BUFFER_CAPACITY,
                            );
                        } else if ddc < ddc_reserved {
                            // ROOT CAUSE FIX for a real crash (GitHub #1,
                            // confirmed on an ANAN-G2, 2 ADCs, PureSignal
                            // off, 1 DDC requested): DDC0/DDC1's wire
                            // positions are ALWAYS reserved (see
                            // ddc_reserved above) regardless of whether
                            // PureSignal actually claims them -- this
                            // radio sends a full-size packet on DDC1's
                            // port even with PureSignal off and only 1
                            // DDC requested. Falling through to the
                            // `buffers[ddc - ddc_reserved]` indexing below
                            // with ddc==1 underflows (1usize - 2usize),
                            // which a release build silently wraps to
                            // usize::MAX rather than panicking on, so it
                            // proceeded straight to an out-of-bounds
                            // index and panicked there instead (`index
                            // out of bounds: the len is 5 but the index
                            // is 18446744073709551615`). Nothing to parse
                            // for an unclaimed reserved position -- drop it.
                        } else if diversity_enabled.load(Ordering::Relaxed) && ddc == ddc_reserved {
                            // Wire 0's raw ADC0 samples go to the
                            // combiner's input queue instead of
                            // buffers[0] -- wire 1 (the ADC1 aux feed)
                            // needs no special case, it already lands in
                            // buffers[1] untouched. Written as `ddc ==
                            // ddc_reserved` rather than the previous `ddc
                            // - ddc_reserved == 0` -- equivalent when
                            // reached, but doesn't rely on
                            // short-circuit evaluation order to avoid the
                            // same underflow the branch above now guards
                            // against explicitly.
                            p2_parse_ddc_iq_packet(&buf[..n], &diversity_main_raw_iq, capacity);
                        } else {
                            p2_parse_ddc_iq_packet(&buf[..n], &buffers[ddc - ddc_reserved], capacity);
                        }
                    } else if ddc == 0 {
                        // Packet arrived the wrong size (rare -- e.g. a
                        // truncated/corrupt UDP datagram); nothing to
                        // parse, drop it. DDC0's wire position is always
                        // reserved now (see ddc_reserved above), so this
                        // no longer needs to also check the live flag --
                        // it's a no-op either way.
                    }
                } else if port == P2_HP_STATUS_SOURCE_PORT {
                    // Confirmed by the user: the radio's own
                    // high-priority status packets should prompt an
                    // immediate response, not just the change-detected/
                    // keepalive send p2_sender_loop otherwise does.
                    //
                    // Forward power (bytes 14-15) and reverse power
                    // (bytes 22-23) confirmed against the official
                    // protocol spec ("Bytes 14 & 15... forward power
                    // from the exciter Power Amplifier... Bytes 22 &
                    // 23... reverse power from the exciter Power
                    // Amplifier"). See RadioSession::tx_forward_power's
                    // doc comment on why this isn't converted to real
                    // watts here.
                    if n >= 24 {
                        let forward = u16::from_be_bytes([buf[14], buf[15]]) as u32;
                        fwd_acc = (15 * fwd_acc + forward) / 16;
                        tx_forward_power.store(fwd_acc, Ordering::Relaxed);
                        let reverse = u16::from_be_bytes([buf[22], buf[23]]) as u32;
                        rev_acc = (15 * rev_acc + reverse) / 16;
                        tx_reverse_power.store(rev_acc, Ordering::Relaxed);
                    }
                    // ADC0/ADC1 front-end overload -- see
                    // RadioSession::adc0_overload's doc comment. Byte 5,
                    // bits 0/1, confirmed against piHPSDR's
                    // new_protocol.c.
                    if n >= 6 {
                        adc0_overload.store(buf[5] & 0x01 != 0, Ordering::Relaxed);
                        adc1_overload.store(buf[5] & 0x02 != 0, Ordering::Relaxed);
                    }
                    // TX FIFO overrun/underrun -- see
                    // RadioSession::tx_fifo_underrun's doc comment.
                    // Byte 4, bits 0x40/0x20, confirmed against
                    // piHPSDR's new_protocol.c.
                    if n >= 5 {
                        tx_fifo_overrun.store(buf[4] & 0x40 != 0, Ordering::Relaxed);
                        tx_fifo_underrun.store(buf[4] & 0x20 != 0, Ordering::Relaxed);
                        P2_STATUS_PACKETS.fetch_add(1, Ordering::Relaxed);
                        if buf[4] & 0x20 != 0 {
                            P2_TX_FIFO_UNDERRUNS.fetch_add(1, Ordering::Relaxed);
                        }
                        if buf[4] & 0x40 != 0 {
                            P2_TX_FIFO_OVERRUNS.fetch_add(1, Ordering::Relaxed);
                        }
                        // Radio's own real-time keyed/PTT status -- see
                        // RadioSession::cw_ptt_active's doc comment. Byte
                        // 4 bit 0x01 ("local_ptt" in piHPSDR), NOT the
                        // dot/dash contact bits (0x02/0x04).
                        cw_ptt_active.store(buf[4] & 0x01 != 0, Ordering::Relaxed);
                        // See RadioSession::cw_paddle_contacts's doc
                        // comment -- P2's raw bit positions (bit 1 =
                        // dot, bit 2 = dash) already match the
                        // normalized bit 0 = dot, bit 1 = dash layout,
                        // unlike P1.
                        let dot = (buf[4] >> 1) & 0x01;
                        let dash = (buf[4] >> 2) & 0x01;
                        cw_paddle_contacts.store(dot | (dash << 1), Ordering::Relaxed);
                    }
                    hp_request.store(true, Ordering::Relaxed);
                } else if port == P2_TX_SPECIFIC_PORT {
                    // Radio's own mic ADC samples -- confirmed against
                    // piHPSDR's new_protocol.c (process_mic_data): this
                    // SOURCE port (distinct from this same port number's
                    // OUTGOING use for TX-specific config, same "reused
                    // number, different direction" convention as
                    // P2_HP_STATUS_SOURCE_PORT above). See
                    // RadioSession::radio_mic_audio's doc comment.
                    p2_parse_mic_packet(&buf[..n], &radio_mic_audio);
                }
                // wideband (1027), command replies (1024): still not
                // consumed.
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue
            }
            // Anything else (e.g. the network gone, or an ICMP error from
            // the radio's address) used to end this thread: logged, and
            // tried again shortly -- see NetErrorLog.
            Err(e) => {
                recv_log.error(&e);
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// How long after Start with no receive data before it's reported
/// (p2_receiver_loop's log, and the warning below the S-meter).
pub const NO_RX_DATA_AFTER: Duration = Duration::from_secs(3);

/// Errors on one of a network radio's streams, logged without flooding:
/// the first, then at most every NET_ERROR_LOG_EVERY with a count, and
/// once when it works again. The stream's thread carries on through
/// them. REAL REPORT (2027-01, v0.19.0, a Pi with its cable out and
/// Wi-Fi off for a minute): every sender thread ended on its first
/// failed send ("network unreachable"), some without a word, the radio's
/// watchdog stopped it, and nothing started it again when the network
/// came back.
pub(crate) struct NetErrorLog {
    what: &'static str,
    errors: u64,
    last_logged: Option<Instant>,
}

const NET_ERROR_LOG_EVERY: Duration = Duration::from_secs(10);

impl NetErrorLog {
    /// `what`: the stream and direction, e.g. "P1: sending to the radio".
    pub(crate) fn new(what: &'static str) -> Self {
        NetErrorLog { what, errors: 0, last_logged: None }
    }

    pub(crate) fn error(&mut self, e: &io::Error) {
        self.errors += 1;
        if self.last_logged.is_none_or(|t| t.elapsed() >= NET_ERROR_LOG_EVERY) {
            eprintln!("radio: {} failed ({e}), {} time(s); still trying", self.what, self.errors);
            self.last_logged = Some(Instant::now());
        }
    }

    pub(crate) fn ok(&mut self) {
        if self.errors > 0 {
            eprintln!("radio: {} working again, after {} failure(s)", self.what, self.errors);
            self.errors = 0;
            self.last_logged = None;
        }
    }

    /// For a receive loop, which handles its own errors (a timeout isn't
    /// one): `result` as it is, noting when it's Ok (see `ok`).
    pub(crate) fn pass<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if result.is_ok() {
            self.ok();
        }
        result
    }

    /// `result`'s error, if any, logged; true if it was Ok.
    pub(crate) fn check<T>(&mut self, result: io::Result<T>) -> bool {
        match result {
            Ok(_) => {
                self.ok();
                true
            }
            Err(e) => {
                self.error(&e);
                false
            }
        }
    }
}

/// How long receive data may stop, once it has been coming, before the
/// stream is taken to have stopped (see StallWatch).
pub const RX_DATA_STALL_AFTER: Duration = Duration::from_secs(3);

/// Watches a receive-packet count for data that has stopped: after it
/// has changed at least once, `check` is true when it then stays the
/// same for RX_DATA_STALL_AFTER, and again every RX_DATA_STALL_AFTER
/// while it still does -- for Protocol 1's sender to start the radio
/// again (Stop, then the preconfig+Start burst), as a radio's watchdog
/// stops it when our packets stop reaching it (see NetErrorLog).
pub(crate) struct StallWatch {
    count: u64,
    changed: Instant,
    seen_data: bool,
    last_fired: Option<Instant>,
}

impl StallWatch {
    pub(crate) fn new(count: u64, now: Instant) -> Self {
        StallWatch { count, changed: now, seen_data: false, last_fired: None }
    }

    /// Forget any stall so far: e.g. powered on again, or just restarted
    /// on purpose (diversity, PureSignal), where a gap is expected.
    pub(crate) fn reset(&mut self, now: Instant) {
        self.changed = now;
        self.last_fired = None;
    }

    pub(crate) fn check(&mut self, count: u64, now: Instant) -> bool {
        if count != self.count {
            self.count = count;
            self.changed = now;
            self.seen_data = true;
            self.last_fired = None;
            return false;
        }
        if !self.seen_data || now.duration_since(self.changed) < RX_DATA_STALL_AFTER {
            return false;
        }
        if self.last_fired.is_some_and(|t| now.duration_since(t) < RX_DATA_STALL_AFTER) {
            return false;
        }
        self.last_fired = Some(now);
        true
    }

    /// How long the count has stayed the same.
    pub(crate) fn stalled_for(&self, now: Instant) -> Duration {
        now.duration_since(self.changed)
    }
}

/// p2_receiver_loop: no receive data yet. See its `started` comment.
fn log_no_iq(socket: &P2Socket, ports_heard: &[u16]) {
    let now = crate::iq_recorder::iso8601_now();
    if matches!(socket, P2Socket::Saturn(_)) {
        eprintln!("{now} radio: no receive data from the radio over XDMA after {} s", NO_RX_DATA_AFTER.as_secs());
    } else if ports_heard.is_empty() {
        eprintln!(
            "{now} radio: nothing at all from the radio after {} s: check the network (a second network \
             connection such as Wi-Fi on the same network, a VPN) and the firewall",
            NO_RX_DATA_AFTER.as_secs()
        );
    } else {
        let ports: Vec<String> = ports_heard.iter().map(u16::to_string).collect();
        eprintln!(
            "{now} radio: no receive data after {} s, though the radio is answering (from port(s) {}): \
             the receive data (from port {P2_DDC0_IQ_PORT} up) is probably being blocked by a firewall; \
             on Windows, allow hpsdr-rs through Windows Firewall for both Private and Public networks",
            NO_RX_DATA_AFTER.as_secs(),
            ports.join(", ")
        );
    }
}

/// The receive buffer asked for on a radio's data socket: about 1 MB,
/// Thetis's figure (ChannelMaster/network.c, "changed from 0x10000").
/// The system default -- 64 KB on Windows, about 208 KB on Linux -- holds
/// only a few milliseconds of IQ at high sample rates with several
/// receivers (every P2 DDC arrives on this one socket), so the receive
/// thread being held up for longer than that, by a busy system, loses
/// packets: gaps in the audio and jumps in the spectrum at once. REAL
/// REPORTS (2026-11-11): stuttering audio and spectrum on some Windows
/// and Raspberry Pi 5 systems, not on others.
const RECEIVE_BUFFER_BYTES: usize = 1 << 20;

/// Asks for RECEIVE_BUFFER_BYTES on `socket` and logs what it got: Linux
/// caps it at net.core.rmem_max (about 208 KB unless raised, e.g. `sudo
/// sysctl -w net.core.rmem_max=1048576`) and reports twice what it keeps.
fn enlarge_receive_buffer(socket: &UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    if let Err(e) = sock.set_recv_buffer_size(RECEIVE_BUFFER_BYTES) {
        eprintln!("{} radio: couldn't enlarge the receive buffer: {e}", crate::iq_recorder::iso8601_now());
    }
    match sock.recv_buffer_size() {
        Ok(n) => eprintln!(
            "{} radio: receive buffer {} KB (asked for {} KB)",
            crate::iq_recorder::iso8601_now(),
            n / 1024,
            RECEIVE_BUFFER_BYTES / 1024
        ),
        Err(e) => eprintln!("{} radio: couldn't read the receive buffer size: {e}", crate::iq_recorder::iso8601_now()),
    }
}

/// Counts packets missing from a numbered stream (see
/// RadioSession::lost_packets): a sequence number more than one past the
/// last means the ones between were lost. One going backwards, or
/// jumping implausibly far (the radio restarting the stream), starts
/// counting again rather than being taken for a loss.
#[derive(Clone, Copy, Default)]
struct SequenceGaps {
    last: Option<u32>,
}

impl SequenceGaps {
    /// More than this many missing at once is a restart, not a loss: a
    /// second of P2 DDC packets at 1536 kHz is about 6500.
    const MAX_GAP: u32 = 10_000;

    /// How many packets were lost just before the one numbered `seq`.
    fn lost_before(&mut self, seq: u32) -> u32 {
        let lost = match self.last {
            Some(last) => {
                let gap = seq.wrapping_sub(last).wrapping_sub(1);
                if gap <= Self::MAX_GAP { gap } else { 0 }
            }
            None => 0,
        };
        self.last = Some(seq);
        lost
    }
}

/// DDC I&Q packet: 4-byte seq, 8-byte timestamp, 2-byte bits-per-sample
/// (always 24), 2-byte samples-per-frame (always 238), then interleaved
/// 3-byte I / 3-byte Q samples.
fn p2_parse_ddc_iq_packet(packet: &[u8], buffer: &Arc<Mutex<VecDeque<IqSample>>>, capacity: usize) {
    if packet.len() < 16 {
        return;
    }
    let samples_per_frame = u16::from_be_bytes([packet[14], packet[15]]) as usize;
    let mut b = 16;
    for _ in 0..samples_per_frame {
        if b + 6 > packet.len() {
            break;
        }
        let i = sign_extend_24(packet[b], packet[b + 1], packet[b + 2]);
        let q = sign_extend_24(packet[b + 3], packet[b + 4], packet[b + 5]);
        b += 6;
        push_sample(buffer, IqSample { i, q }, capacity);
    }
}

/// PureSignal (Protocol 2 only): DDC0's packets carry BOTH RX-feedback
/// and TX-feedback (loopback) samples interleaved, hardware-
/// synchronized -- see p2_ddc_specific_packet's fb_bits doc comment for
/// the matching send-side fix (only DDC0's enable bit is set; DDC1's
/// samples arrive embedded here instead of on its own port). Confirmed
/// against piHPSDR's process_ps_iq_data: each step of the packet's own
/// declared samples_per_frame contributes TWO back-to-back IQ pairs --
/// first RX-feedback (this board's real ADC0), then TX-feedback (the
/// virtual DUC-loopback ADC) -- not one, unlike every other DDC's
/// packets (see p2_parse_ddc_iq_packet just above). Since both feedback
/// streams come from the SAME packet, they're guaranteed sample-for-
/// sample aligned -- exactly what makes tx.rs's drain_ps_feedback's
/// simple positional 1:1 pairing correct.
fn p2_parse_ps_feedback_packet(
    packet: &[u8],
    rx_feedback: &Arc<Mutex<VecDeque<IqSample>>>,
    tx_feedback: &Arc<Mutex<VecDeque<IqSample>>>,
    capacity: usize,
) {
    if packet.len() < 16 {
        return;
    }
    let samples_per_frame = u16::from_be_bytes([packet[14], packet[15]]) as usize;
    let mut b = 16;
    let mut i = 0;
    while i + 1 < samples_per_frame {
        if b + 12 > packet.len() {
            break;
        }
        let rx = IqSample {
            i: sign_extend_24(packet[b], packet[b + 1], packet[b + 2]),
            q: sign_extend_24(packet[b + 3], packet[b + 4], packet[b + 5]),
        };
        let tx = IqSample {
            i: sign_extend_24(packet[b + 6], packet[b + 7], packet[b + 8]),
            q: sign_extend_24(packet[b + 9], packet[b + 10], packet[b + 11]),
        };
        b += 12;
        i += 2;
        push_sample(rx_feedback, rx, capacity);
        push_sample(tx_feedback, tx, capacity);
    }
}

/// Radio's own mic ADC packet: 4-byte seq, then P2_MIC_SAMPLES_PER_FRAME
/// interleaved signed 16-bit big-endian samples -- confirmed against
/// piHPSDR's new_protocol.c (process_mic_data/MIC_SAMPLES=64, matching
/// this project's own 4+64*2=132-byte expectation).
const P2_MIC_SAMPLES_PER_FRAME: usize = 64;

/// The TX monitor fed from the radio's own mic as each P2 mic packet
/// arrives (64 samples, 1.3 ms), as piHPSDR does per mic sample -- not a
/// whole TX block later, from tx.rs. REAL REPORT (G2, Radio Mic): the
/// monitor in the radio's headphones lagged the voice enough to be
/// distracting. main.rs's update_radio_monitor sets it each frame: Some
/// only with Monitor TX Audio, Send RX audio to radio and the Radio Mic
/// source all on.
pub struct RadioMicMonitor {
    /// RadioSession::rx_audio_to_radio.
    pub queue: crate::spectrum::RadioAudioQueue,
    /// RadioSession::mox: monitored only while transmitting.
    pub mox: Arc<AtomicBool>,
    /// Monitor TX Audio's volume, linear.
    pub gain: f32,
}

static RADIO_MIC_MONITOR: Mutex<Option<RadioMicMonitor>> = Mutex::new(None);

/// See RadioMicMonitor.
pub fn set_radio_mic_monitor(monitor: Option<RadioMicMonitor>) {
    *RADIO_MIC_MONITOR.lock().unwrap() = monitor;
}

/// Whether the monitor comes from the radio's mic packets (RadioMicMonitor)
/// -- tx.rs then leaves it alone.
pub fn radio_mic_monitor_active() -> bool {
    RADIO_MIC_MONITOR.lock().unwrap().is_some()
}

fn p2_parse_mic_packet(packet: &[u8], radio_mic_audio: &Arc<Mutex<VecDeque<f32>>>) {
    if packet.len() < 4 + P2_MIC_SAMPLES_PER_FRAME * 2 {
        return;
    }
    let mut samples = [0.0f32; P2_MIC_SAMPLES_PER_FRAME];
    let mut b = 4;
    for s in samples.iter_mut() {
        let sample = i16::from_be_bytes([packet[b], packet[b + 1]]);
        b += 2;
        *s = sample as f32 / 32767.0;
        push_audio_sample(radio_mic_audio, *s, RADIO_MIC_AUDIO_CAPACITY);
    }
    // RADIO_MIC_MONITOR is let go before the queue is locked, so no
    // thread ever holds both (tx.rs asks radio_mic_monitor_active, and the
    // UI sets it every frame).
    let target = RADIO_MIC_MONITOR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|m| m.mox.load(Ordering::Relaxed))
        .map(|m| (Arc::clone(&m.queue), m.gain));
    if let Some((queue, gain)) = target {
        let mut q = queue.lock().unwrap();
        for s in samples {
            if q.len() >= RX_AUDIO_TO_RADIO_CAPACITY {
                q.pop_front();
            }
            q.push_back((s * gain, s * gain));
        }
    }
}

// ---------------------------------------------------------------------
// Protocol 2 TX (DUC) IQ streaming
//
// Confirmed against a working reference (rustyHPSDR's Protocol2::
// send_iq_buffer): destination port P2_TX_IQ_PORT (1029), and the
// packet layout is NOT the same shape as the confirmed incoming DDC IQ
// packet the way an earlier version of this file assumed by symmetry
// -- there's no timestamp/bits-per-sample/samples-per-frame header at
// all here, just a 4-byte sequence number followed immediately by 240
// interleaved 24-bit I/Q samples (4 + 240*6 = 1444 bytes, filling
// P2_PACKET_SIZE exactly with no padding).
// ---------------------------------------------------------------------

const P2_DUC_SAMPLES_PER_FRAME: usize = 240; // confirmed (rustyHPSDR's IQ_BUFFER_SIZE)
const P2_DUC_RATE_HZ: f64 = 192_000.0; // matches p2_high_priority_packet's TX phase word clock assumption

/// How many IQ pairs p2_tx_iq_loop lets tx_iq accumulate before it
/// starts actually draining it, each time MOX goes active. One full
/// production cycle from tx.rs's TxProcessor (512 mic samples *
/// duc_ratio 4 at 192ksps/48kHz = 2048 pairs) arrives in one lump every
/// ~10.7ms, while this loop drains it steadily at 240 pairs/1.25ms in
/// between. A one-lump cushion (2048) got real, continuous underruns
/// (~1-2% of packets throughout a whole transmission) down to a single
/// occasional packet right at the key-down transition itself -- the
/// narrow race between finishing that first cushion and tx.rs's *next*
/// lump landing. Two full lumps' worth of margin instead of one, for
/// that last transition-edge case: at the cost of one more ~10.7ms of
/// one-time TX audio latency per PTT (now ~21ms total), still
/// essentially imperceptible for voice.
const TX_PREBUFFER_PAIRS: usize = 4096;

/// Returns (packet, starved) -- `starved` is true if tx_iq had fewer
/// than P2_DUC_SAMPLES_PER_FRAME I/Q pairs already buffered at the
/// start of this call, meaning at least part of this packet's payload
/// is unwrap_or(0.0) silence rather than real TXA output. See
/// p2_tx_iq_loop's aggregate diagnostic -- added to check for
/// production/consumption starvation at THIS stage (radio.rs's own
/// queue drain) specifically, as distinct from tx.rs's separate
/// mic-capture-buffer diagnostic, while chasing a reported wideband/
/// dirty TX spectrum: a starved chunk here means real, audible/
/// visible gaps get spliced into an otherwise-continuous carrier,
/// which is a textbook cause of broadband splatter (a gated/chopped
/// tone has sidebands a smooth one doesn't).
fn p2_duc_packet(seq: u32, tx_iq: &Mutex<VecDeque<f32>>) -> ([u8; P2_PACKET_SIZE], bool) {
    let mut p = [0u8; P2_PACKET_SIZE];
    p[0..4].copy_from_slice(&seq.to_be_bytes());

    let mut buf = tx_iq.lock().unwrap();
    let starved = buf.len() < P2_DUC_SAMPLES_PER_FRAME * 2;
    let mut b = 4;
    for _ in 0..P2_DUC_SAMPLES_PER_FRAME {
        let i = buf.pop_front().unwrap_or(0.0);
        let q = buf.pop_front().unwrap_or(0.0);
        p[b..b + 3].copy_from_slice(&pack_24(i));
        p[b + 3..b + 6].copy_from_slice(&pack_24(q));
        b += 6;
    }
    (p, starved)
}

/// Streams DUC IQ to the radio while (and only while) MOX is asserted.
/// Separate from p2_sender_loop's slow ~250ms C&C cadence -- this needs
/// to run continuously at close to real time (~1.25ms/packet at
/// 192ksps with 240 samples/packet) whenever transmitting, the same
/// way p2_receiver_loop's RX IQ ingestion is a separate fast path from
/// the C&C keepalive.
fn p2_tx_iq_loop(
    socket: P2Socket,
    radio_ip: std::net::IpAddr,
    mox: Arc<AtomicBool>,
    // See TxEnd: streams on after MOX drops until the end of the over is
    // sent. `cw_mode_active`: not in CW (TxDrain::keyed).
    tx_end: TxEnd,
    cw_mode_active: Arc<AtomicBool>,
    tx_iq: Arc<Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
) {
    let mut send_log = NetErrorLog::new("P2: sending TX IQ to the radio");
    let mut tx_drain = TxDrain::new(tx_end);
    let mut seq: u32 = 0;
    let interval = Duration::from_secs_f64(P2_DUC_SAMPLES_PER_FRAME as f64 / P2_DUC_RATE_HZ);

    // Diagnostic only -- see p2_duc_packet's doc comment. Aggregated
    // per second (not per packet, which would be ~800/s) so it's cheap
    // to leave in.
    let mut starve_window_start = Instant::now();
    let mut starved_packets_this_window: u32 = 0;
    let mut packets_this_window: u32 = 0;
    // For the "tx timing" line: packets whose send was more than one
    // packet late, how many of those were past TX_PACING_MAX_LAG (so the
    // schedule started again), and the worst lag.
    let mut late_this_window: u32 = 0;
    let mut restarts_this_window: u32 = 0;
    let mut worst_lag = Duration::ZERO;

    // Absolute-deadline pacing, not `thread::sleep(interval)` after
    // every send (an earlier version of this loop did that). The
    // difference matters here specifically: this was confirmed by
    // measuring an actual reported wideband/dirty TX spectrum -- a
    // regular comb of spurs at ~755Hz spacing (pixel-measured from a
    // screenshot against the display's own gridline spacing for
    // calibration) -- against this loop's own packet rate: 240 samples
    // @ 192ksps = exactly 800Hz, an unmistakable match within
    // measurement precision. `thread::sleep(interval)` re-measured
    // fresh each iteration lets whatever scheduling jitter occurred on
    // one send (OS wake-up latency, contention with this process's
    // several other real-time-ish threads -- p2_sender_loop's C&C
    // polling, tx.rs's own TXA loop, MicInput's audio callback, etc.)
    // get permanently baked into that packet's send time rather than
    // corrected on the next one, producing exactly the periodic
    // jitter-at-the-packet-rate signature a comb like that implies.
    // Scheduling against a fixed, monotonically-advancing `next_send`
    // instead means jitter on one packet doesn't compound into the
    // next -- each send is timed relative to the ORIGINAL schedule,
    // not relative to whenever the previous send actually happened.
    let mut next_send = Instant::now();
    // See TX_PREBUFFER_PAIRS's doc comment. Reset false whenever MOX
    // drops so the next key-down re-fills its own cushion from scratch
    // rather than trusting whatever's left over from a previous, now
    // long-idle transmission.
    let mut warmed_up = false;

    while !stop.load(Ordering::Relaxed) {
        let mox_now = mox.load(Ordering::Relaxed);
        let keyed = tx_drain.keyed(
            mox_now,
            cw_mode_active.load(Ordering::Relaxed),
            &tx_iq,
            P2_DUC_SAMPLES_PER_FRAME * 2,
        );
        if !keyed {
            // Not transmitting -- nothing to stream. Check back soon
            // so the first DUC packet goes out promptly after PTT.
            thread::sleep(Duration::from_millis(20));
            // Resync so the first packet after PTT goes out immediately
            // against a fresh schedule, not delayed by however long MOX
            // was off (which would otherwise leave `next_send` far in
            // the past, though the `else` branch below would also
            // eventually recover from that -- resetting here is just
            // more direct).
            next_send = Instant::now();
            warmed_up = false;
            // Each over's timing lines start with it.
            starve_window_start = Instant::now();
            starved_packets_this_window = 0;
            packets_this_window = 0;
            late_this_window = 0;
            restarts_this_window = 0;
            worst_lag = Duration::ZERO;
            P2_STATUS_PACKETS.store(0, Ordering::Relaxed);
            P2_TX_FIFO_UNDERRUNS.store(0, Ordering::Relaxed);
            P2_TX_FIFO_OVERRUNS.store(0, Ordering::Relaxed);
            continue;
        }

        // *2: tx_iq stores interleaved I/Q floats, not pairs -- same
        // convention as p2_duc_packet's own starved check just below.
        // The end of an over (MOX off) goes out at once, cushion or not.
        if !warmed_up && (!mox_now || tx_iq.lock().unwrap().len() >= TX_PREBUFFER_PAIRS * 2) {
            warmed_up = true;
        }

        let (packet, starved) = if warmed_up {
            p2_duc_packet(seq, &tx_iq)
        } else {
            // Still building the initial cushion -- send silence
            // without touching the queue, so it actually accumulates
            // instead of being drained back down as fast as it fills.
            // Not counted as starved: this is an intentional, one-time
            // ramp-up, not a real underrun.
            let mut p = [0u8; P2_PACKET_SIZE];
            p[0..4].copy_from_slice(&seq.to_be_bytes());
            (p, false)
        };
        // A failed send (a full OS send buffer, a network blip, the
        // network gone) is logged and the loop carries on. It used to end
        // this thread, stopping all TX IQ for the rest of the session:
        // see NetErrorLog.
        send_log.check(socket.send_to(&packet, (radio_ip, P2_TX_IQ_PORT)));
        // The end of an over (MOX off) is padded with silence by design.
        if starved && mox_now {
            starved_packets_this_window += 1;
        }
        packets_this_window += 1;
        if starve_window_start.elapsed() >= Duration::from_secs(1) {
            if starved_packets_this_window > 0 {
                eprintln!(
                    "tx: DUC IQ queue underrun on {starved_packets_this_window}/{packets_this_window} \
                     packets in the last second -- silence spliced into the TX IQ stream during those"
                );
            }
            // See P2_STATUS_PACKETS.
            let status = P2_STATUS_PACKETS.swap(0, Ordering::Relaxed);
            let under = P2_TX_FIFO_UNDERRUNS.swap(0, Ordering::Relaxed);
            let over = P2_TX_FIFO_OVERRUNS.swap(0, Ordering::Relaxed);
            let line = format!(
                "tx timing: {packets_this_window} IQ packets in {:.3} s ({} queued), {late_this_window} sent late \
                 (worst {:.1} ms, {restarts_this_window} past {} ms); radio: TX FIFO underrun in {under}, \
                 overrun in {over} of {status} status packets",
                starve_window_start.elapsed().as_secs_f64(),
                tx_iq.lock().unwrap().len() / 2,
                worst_lag.as_secs_f64() * 1000.0,
                TX_PACING_MAX_LAG.as_millis(),
            );
            // Only when something went wrong (the radio ran short or
            // over, or a send was too late to catch up), so the log file
            // isn't filled a line a second on every transmission; every
            // second with HPSDR_TXEND_TRACE.
            if under > 0 || over > 0 || restarts_this_window > 0 {
                eprintln!("{line}");
            } else {
                tx_end_trace(|| line);
            }
            starve_window_start = Instant::now();
            starved_packets_this_window = 0;
            packets_this_window = 0;
            late_this_window = 0;
            restarts_this_window = 0;
            worst_lag = Duration::ZERO;
        }
        seq = seq.wrapping_add(1);

        let lag = pace_tx(&mut next_send, interval);
        if lag > interval {
            late_this_window += 1;
        }
        if lag > TX_PACING_MAX_LAG {
            restarts_this_window += 1;
        }
        worst_lag = worst_lag.max(lag);
    }
}

/// How far behind a TX pacing loop may fall and still catch up; further
/// behind, it starts again from now.
pub(crate) const TX_PACING_MAX_LAG: Duration = Duration::from_millis(50);

/// The pacing step of the transmit IQ loops (p2_tx_iq_loop, and tx.rs's
/// TXA producer): sleep until the next block is due, or, already late,
/// carry straight on, so a late wake-up is made up by the next few
/// blocks going sooner.
///
/// REAL REPORT (2026-12-11, ThetisLink tester, Pi 5, Protocol 2): TX
/// audio stuttered, judged by ear. These loops used to start their
/// schedule again from now whenever they woke late enough to miss a
/// block, so each late wake-up's time was lost for good: on a busy Pi
/// they ran a little slower than the radio, which takes TX IQ at exactly
/// its own clock's rate, and a queue ran dry now and then. Catching up
/// lags under TX_PACING_MAX_LAG removed the stutter in the tester's
/// build. Sending a few blocks close together is harmless -- piHPSDR and
/// Thetis send TX IQ as it's made, not on a timer. A longer stall (the
/// machine suspended, a debugger) still starts again from now, rather
/// than bursting a long backlog.
///
/// Returns how late the block was (zero if it slept), for
/// p2_tx_iq_loop's timing lines.
pub(crate) fn pace_tx(next: &mut Instant, interval: Duration) -> Duration {
    *next += interval;
    let now = Instant::now();
    if *next > now {
        thread::sleep(*next - now);
        Duration::ZERO
    } else {
        let lag = now - *next;
        if lag > TX_PACING_MAX_LAG {
            *next = now;
        }
        lag
    }
}

/// The radio's Protocol 2 status packets while transmitting, and how
/// many reported its TX FIFO running dry (underrun) or overflowing
/// (overrun) -- counted by the status reader, logged and cleared once a
/// second by p2_tx_iq_loop. REAL REPORT (2026-12-11, 8000DLE driven from
/// an RPi 5): Tune received on an HL2 dropped out ~20 times a second
/// with a phase jump each time, the receiving side clean; the main
/// window only flashes these flags, so a log had no record of them.
static P2_STATUS_PACKETS: AtomicU32 = AtomicU32::new(0);
static P2_TX_FIFO_UNDERRUNS: AtomicU32 = AtomicU32::new(0);
static P2_TX_FIFO_OVERRUNS: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
mod tests {
    /// Stalls only count once data has come; fire every
    /// RX_DATA_STALL_AFTER while it stays stopped; new data clears it.
    #[test]
    fn stall_watch() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let s = |secs: f64| t0 + Duration::from_secs_f64(secs);
        let mut w = super::StallWatch::new(0, t0);
        // Never any data (e.g. radio not there): not a stall.
        assert!(!w.check(0, s(10.0)));
        assert!(!w.check(5, s(10.0)));
        assert!(!w.check(5, s(12.9)));
        assert!(w.check(5, s(13.0)));
        assert!(!w.check(5, s(14.0)));
        assert!(w.check(5, s(16.0)));
        assert!((w.stalled_for(s(16.0)).as_secs_f64() - 6.0).abs() < 1e-9);
        // Data again.
        assert!(!w.check(6, s(17.0)));
        assert!(!w.check(6, s(19.9)));
        assert!(w.check(6, s(20.0)));
        // Reset (powered on, a deliberate restart): the wait starts again.
        w.reset(s(21.0));
        assert!(!w.check(6, s(23.9)));
        assert!(w.check(6, s(24.0)));
    }

    use super::*;

    /// pace_tx: a block due in the past is sent at once, keeping the
    /// schedule, so a short lag is made up; a long one starts again from
    /// now.
    #[test]
    fn tx_pacing_catches_up() {
        let interval = Duration::from_micros(1250);
        // 10 ms behind: no sleep, the schedule is kept.
        let start = Instant::now() - Duration::from_millis(10);
        let mut next = start;
        let before = Instant::now();
        pace_tx(&mut next, interval);
        assert_eq!(next, start + interval);
        assert!(before.elapsed() < Duration::from_millis(1));
        // 7 more steps (8.75 ms) still leave it behind, none sleeping.
        for _ in 0..7 {
            pace_tx(&mut next, interval);
        }
        assert_eq!(next, start + interval * 8);
        assert!(before.elapsed() < Duration::from_millis(1));
        // Past TX_PACING_MAX_LAG: starts again from now.
        let mut next = Instant::now() - Duration::from_millis(200);
        pace_tx(&mut next, interval);
        assert!(next.elapsed() < Duration::from_millis(5));
        // On time: sleeps until due.
        let mut next = Instant::now();
        let before = Instant::now();
        pace_tx(&mut next, interval);
        assert!(before.elapsed() >= interval);
    }

    /// TxDrain (see TxEnd): keyed while MOX; after it drops, keyed until
    /// tx_iq is sent once the tail is queued; not at all in CW or after
    /// force_mox_off; never past TX_DRAIN_MAX.
    #[test]
    fn tx_drain_sends_the_end_of_the_over() {
        let end = TxEnd::default();
        let tx_iq = Mutex::new(VecDeque::new());
        let mut d = TxDrain::new(end.clone());
        assert!(!d.keyed(false, false, &tx_iq, 4));
        assert!(d.keyed(true, false, &tx_iq, 4));
        assert!(end.radio_keyed.load(Ordering::Relaxed));

        // MOX off with 6 floats queued, tail not yet queued: keyed.
        tx_iq.lock().unwrap().extend([0.1f32; 6]);
        assert!(d.keyed(false, false, &tx_iq, 4));
        tx_iq.lock().unwrap().drain(..4);
        // 2 left (< one packet), tail not queued: waits for it.
        assert!(d.keyed(false, false, &tx_iq, 4));
        // Tail queued: the 2 left still go out, padded.
        end.tail_queued.store(true, Ordering::Relaxed);
        assert!(d.keyed(false, false, &tx_iq, 4));
        tx_iq.lock().unwrap().clear();
        // Empty and tail queued: unkeyed, once.
        assert!(!d.keyed(false, false, &tx_iq, 4));
        assert!(!end.radio_keyed.load(Ordering::Relaxed));
        assert!(!d.keyed(false, false, &tx_iq, 4));

        // CW: unkeyed at once, the queue dropped.
        assert!(d.keyed(true, true, &tx_iq, 4));
        tx_iq.lock().unwrap().extend([0.1f32; 40]);
        assert!(!d.keyed(false, true, &tx_iq, 4));
        assert!(tx_iq.lock().unwrap().is_empty());

        // force_mox_off: the same; cleared again at the next key-down.
        end.tail_queued.store(false, Ordering::Relaxed);
        assert!(d.keyed(true, false, &tx_iq, 4));
        tx_iq.lock().unwrap().extend([0.1f32; 40]);
        end.unkey_now.store(true, Ordering::Relaxed);
        assert!(!d.keyed(false, false, &tx_iq, 4));
        assert!(d.keyed(true, false, &tx_iq, 4));
        assert!(!end.unkey_now.load(Ordering::Relaxed));

        // Tail never queued, queue empty: unkeyed after TX_DRAIN_TAIL_WAIT.
        let start = Instant::now();
        while d.keyed(false, false, &tx_iq, 4) {
            thread::sleep(Duration::from_millis(5));
        }
        let waited = start.elapsed();
        assert!(waited >= TX_DRAIN_TAIL_WAIT && waited < TX_DRAIN_MAX, "{waited:?}");

        // Something keeps refilling the queue: unkeyed at TX_DRAIN_MAX.
        assert!(d.keyed(true, false, &tx_iq, 4));
        let start = Instant::now();
        loop {
            tx_iq.lock().unwrap().extend([0.1f32; 8]);
            if !d.keyed(false, false, &tx_iq, 4) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let waited = start.elapsed();
        assert!(waited >= TX_DRAIN_MAX && waited < TX_DRAIN_MAX + Duration::from_millis(100), "{waited:?}");
    }

    /// The 100D report: an Angelia's 5 reserved P1 receivers don't fit at
    /// 384K, but do at 192K; a lone receiver (the HL2 case) fits at 384K.
    #[test]
    fn p1_puresignal_reservation_respects_ethernet() {
        assert!(!puresignal_reservable(1, Boards::Angelia, 5, 384_000));
        assert!(puresignal_reservable(1, Boards::Angelia, 5, 192_000));
        assert!(p1_stream_fits(1, 384_000));
        assert!(p1_stream_fits(2, 384_000));
        assert!(!p1_stream_fits(5, 384_000));
        // P2 has its own packets per DDC, and no such limit here.
        assert!(puresignal_reservable(2, Boards::Angelia, 5, 1_536_000));
        assert!(!puresignal_reservable(1, Boards::Metis, 2, 48_000));
    }

    /// What main.rs's connect decides for this Pluto: whether its FPGA
    /// rate conversion works (pluto::fpga_rate_conversion_ok).
    fn pluto_test_direct(addr: std::net::SocketAddr) -> bool {
        let direct = !pluto::fpga_rate_conversion_ok(addr).unwrap();
        println!("Pluto stream: {}", if direct { "direct (FPGA rate conversion off)" } else { "through the FPGA" });
        direct
    }

    /// The transponder view on a real Pluto at pluto::test_ip(), through the
    /// session's own threads: the receiver gets samples, then the view a
    /// spectrum (and the receiver nothing), then the receiver again.
    /// `HPSDR_SCAN_IF`: the IF to centre the view on (default 745.25 MHz,
    /// QO-100's wideband transponder through a 9750 MHz LNB).
    #[test]
    #[ignore]
    fn pluto_transponder_view_comes_and_goes() {
        let info = pluto::probe(pluto::test_ip()).expect("no Pluto there");
        let device = crate::discovery::pluto_device(&info);
        let settings =
            RadioSettings { frequency_hz: 741_500_000, sample_rate: 48_000, mirisdr_wide: true, ..Default::default() };
        let mut session = RadioSession::start(&device, settings).unwrap();
        let scan = session.pluto_scan.clone().unwrap();
        // Over 150 ms -- several of the stream's ~57 ms buffers, and at 48k
        // still inside IQ_BUFFER_CAPACITY.
        let receiver_samples = |session: &RadioSession| {
            session.iq_buffers[0].lock().unwrap().clear();
            thread::sleep(Duration::from_millis(150));
            session.iq_buffers[0].lock().unwrap().len()
        };

        thread::sleep(Duration::from_secs(1));
        let before = receiver_samples(&session);
        let if_hz = std::env::var("HPSDR_SCAN_IF").map_or(745_250_000, |v| v.parse().unwrap());
        scan.request(if_hz);
        let start = Instant::now();
        let spectrum = loop {
            if let Some(s) = scan.current() {
                break s;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no spectrum");
            thread::sleep(Duration::from_millis(50));
        };
        let during = receiver_samples(&session);
        let mut db = spectrum.db.clone();
        db.sort_by(f32::total_cmp);
        println!(
            "receiver {before} samples/150 ms; view up after {:.2} s, {} bins, {:.1}..{:.1} dB; receiver {during} samples/150 ms",
            start.elapsed().as_secs_f64(),
            db.len(),
            db[db.len() / 10],
            db[db.len() - 1]
        );
        scan.stop();
        thread::sleep(Duration::from_secs(1));
        let after = receiver_samples(&session);
        println!("view down: receiver {after} samples/150 ms");
        session.stop();
        // 48k for 150 ms is 7200; samples arrive a buffer at a time.
        assert!(before > 4_000 && after > 4_000, "{before} {after}");
        assert!(during == 0, "{during}");
        assert_eq!(spectrum.db.len(), transponder::FFT_SIZE);
    }

    /// A Pluto at 768 kHz delivers every sample to a reader draining the
    /// queue the way spectrum.rs does (BUFFER_SIZE blocks, 5 ms naps when
    /// short). REAL REPORT: before its queue was sized for whole-buffer
    /// bursts, about a quarter of each one was dropped ("under water"
    /// audio). Needs a Pluto at pluto::test_ip() with hpsdr-rs
    /// disconnected.
    #[test]
    #[ignore]
    fn pluto_receiver_delivers_every_sample() {
        let info = pluto::probe(pluto::test_ip()).expect("no Pluto there");
        let device = crate::discovery::pluto_device(&info);
        let rate_hz = 768_000;
        let settings = RadioSettings {
            frequency_hz: 741_500_000,
            sample_rate: rate_hz,
            pluto_direct: pluto_test_direct(device.address),
            ..Default::default()
        };
        let mut session = RadioSession::start(&device, settings).unwrap();
        let buffer = Arc::clone(&session.iq_buffers[0]);
        let drain_for = |seconds: f64| {
            let start = Instant::now();
            let mut got = 0usize;
            while start.elapsed().as_secs_f64() < seconds {
                let mut b = buffer.lock().unwrap();
                if b.len() >= crate::spectrum::BUFFER_SIZE {
                    b.drain(..crate::spectrum::BUFFER_SIZE);
                    got += crate::spectrum::BUFFER_SIZE;
                } else {
                    drop(b);
                    thread::sleep(Duration::from_millis(5));
                }
            }
            got as f64 / start.elapsed().as_secs_f64()
        };
        drain_for(1.0); // start-up
        let delivered = drain_for(3.0);
        session.stop();
        println!("{delivered:.0} samples/s delivered at {rate_hz} Hz");
        assert!(delivered > 0.99 * rate_hz as f64, "{delivered}");
    }

    /// Receive only (never MOX): starts a session on the P2 radio at
    /// HPSDR_P2_IP the way the app does and counts what reaches the first
    /// receiver, with the DDC count the radio reports and, if
    /// HPSDR_P2_RECEIVERS is set, with that instead.
    /// Lost packets are the gaps in the sequence numbers; a restart or a
    /// packet out of order isn't a loss.
    #[test]
    fn sequence_gaps_count_lost_packets() {
        let mut g = SequenceGaps::default();
        assert_eq!(g.lost_before(100), 0);
        assert_eq!(g.lost_before(101), 0);
        assert_eq!(g.lost_before(105), 3);
        assert_eq!(g.lost_before(104), 0); // late, out of order
        assert_eq!(g.lost_before(105), 0);
        assert_eq!(g.lost_before(0), 0); // the radio restarted the stream
        assert_eq!(g.lost_before(1), 0);
        let mut g = SequenceGaps { last: Some(u32::MAX - 1) };
        assert_eq!(g.lost_before(1), 2); // through the wrap
    }

    #[test]
    #[ignore]
    fn p2_receiver_gets_iq() {
        let ip: std::net::IpAddr = std::env::var("HPSDR_P2_IP").expect("HPSDR_P2_IP").parse().unwrap();
        let devices = Arc::new(Mutex::new(Vec::new()));
        crate::discovery::discover(Arc::clone(&devices), Arc::new(Mutex::new(Default::default())));
        let mut device =
            devices.lock().unwrap().iter().find(|d| d.address.ip() == ip).cloned().expect("radio not discovered");
        if let Some(n) = std::env::var("HPSDR_P2_RECEIVERS").ok().and_then(|v| v.parse().ok()) {
            device.supported_receivers = n;
        }
        println!("{:?}, {} receivers", device.board, device.supported_receivers);
        let settings = RadioSettings {
            frequency_hz: 14_200_000,
            sample_rate: 192_000,
            receivers: device.supported_receivers,
            // HPSDR_P2_NO_RESERVE: receivers from DDC0, not DDC2.
            puresignal_reserve: std::env::var_os("HPSDR_P2_NO_RESERVE").is_none(),
            ..Default::default()
        };
        let mut session = RadioSession::start(&device, settings).unwrap();
        thread::sleep(Duration::from_secs(3));
        let got = session.iq_buffers[0].lock().unwrap().len();
        session.stop();
        println!("{} iq buffers, {got} samples waiting in the first", session.iq_buffers.len());
        assert!(got > 0, "no IQ");
    }

    /// For checking the receiver's reconnect by hand: prints the samples
    /// arriving each second for `HPSDR_PLUTO_SECONDS` (default 45) while
    /// you unplug and replug the Pluto's network or USB link.
    #[test]
    #[ignore]
    fn pluto_receiver_through_a_dropout() {
        let info = pluto::probe(pluto::test_ip()).expect("no Pluto there");
        let device = crate::discovery::pluto_device(&info);
        let settings = RadioSettings {
            frequency_hz: 741_500_000,
            sample_rate: 48_000,
            pluto_direct: pluto_test_direct(device.address),
            ..Default::default()
        };
        let mut session = RadioSession::start(&device, settings).unwrap();
        let buffer = Arc::clone(&session.iq_buffers[0]);
        let seconds: u64 = std::env::var("HPSDR_PLUTO_SECONDS").map_or(45, |v| v.parse().unwrap());
        let mut alive_at_end = false;
        for s in 0..seconds {
            let start = Instant::now();
            let mut got = 0usize;
            while start.elapsed() < Duration::from_secs(1) {
                let n = { let mut b = buffer.lock().unwrap(); let n = b.len(); b.clear(); n };
                got += n;
                thread::sleep(Duration::from_millis(5));
            }
            println!("{s:3} s: {got} samples");
            alive_at_end = got > 40_000;
        }
        session.stop();
        assert!(alive_at_end, "not receiving at the end");
    }

    /// The Pluto's TX chain end to end, without RF: tx.rs-convention I/Q
    /// for an upper-sideband tone (+10 kHz) goes through pluto_tx_loop,
    /// the AD9363's digital loopback hands it to the receiver, and it
    /// must arrive at +10 kHz (not mirrored to -10 kHz) at the expected
    /// level. Drive at its minimum, and the TX LO is powered down again
    /// as soon as the stream is running -- the loopback is digital, so
    /// it doesn't need it. Needs a Pluto at pluto::test_ip() with hpsdr-rs
    /// disconnected.
    #[test]
    #[ignore]
    fn pluto_tx_loopback_is_upper_sideband() {
        struct Restore(pluto::PlutoDevice);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = self.0.set_tx_powerdown(true);
                let _ = self.0.set_loopback(false);
            }
        }
        let info = pluto::probe(pluto::test_ip()).expect("no Pluto there");
        let device = crate::discovery::pluto_device(&info);
        let settings = RadioSettings {
            frequency_hz: 432_000_000,
            sample_rate: 192_000,
            pluto_direct: pluto_test_direct(device.address),
            ..Default::default()
        };
        let mut session = RadioSession::start(&device, settings).unwrap();
        session.tx_power_watts.store(0, Ordering::Relaxed); // MIN_TX_DRIVE_DB
        session.tx_frequency_hz.store(2_400_100_000, Ordering::Relaxed);
        let mut guard = Restore(pluto::PlutoDevice::connect(device.address).unwrap());
        guard.0.set_loopback(true).unwrap();
        let wide = session.wideband_tap().unwrap().attach();

        // +10 kHz, amplitude 0.5: analytic pair[1] + j*pair[0] = 0.5 e^{jwt}.
        let tone = 10_000.0;
        let feeding = Arc::new(AtomicBool::new(true));
        let feeder = {
            let (tx_iq, feeding) = (Arc::clone(&session.tx_iq), Arc::clone(&feeding));
            thread::spawn(move || {
                let mut n = 0u64;
                while feeding.load(Ordering::Relaxed) {
                    let mut q = tx_iq.lock().unwrap();
                    while q.len() < 8192 {
                        let ph = 2.0 * std::f64::consts::PI * tone * n as f64 / pluto::TX_INPUT_RATE_HZ as f64;
                        q.push_back((0.5 * ph.sin()) as f32);
                        q.push_back((0.5 * ph.cos()) as f32);
                        n += 1;
                    }
                    drop(q);
                    thread::sleep(Duration::from_millis(10));
                }
            })
        };
        session.mox.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(250));
        guard.0.set_tx_powerdown(true).unwrap();
        thread::sleep(Duration::from_millis(500));

        // Half a second of the raw receive stream (standard I/Q).
        while wide.try_recv().is_ok() {}
        let mut samples = Vec::new();
        let stream_rate = session.dongle_input_rate_hz().unwrap();
        while samples.len() < stream_rate as usize / 2 {
            samples.extend(wide.recv_timeout(Duration::from_secs(2)).unwrap().samples);
        }
        session.mox.store(false, Ordering::Relaxed);
        feeding.store(false, Ordering::Relaxed);
        feeder.join().unwrap();
        thread::sleep(Duration::from_millis(100));
        drop(guard);
        session.stop();

        let fs = stream_rate as f64;
        let level = |f: f64| {
            let (mut re, mut im) = (0.0, 0.0);
            for (n, s) in samples.iter().enumerate() {
                let (i, q) = (s[0] as f64 / 32768.0, s[1] as f64 / 32768.0);
                let ph = -2.0 * std::f64::consts::PI * f * n as f64 / fs;
                re += i * ph.cos() - q * ph.sin();
                im += i * ph.sin() + q * ph.cos();
            }
            (re * re + im * im).sqrt() / samples.len() as f64
        };
        // Exact zeros: the DAC had nothing to send. FIRST RUN (before the
        // TX side's FPGA interpolation was set): 75% zeros, and the tone
        // at 80 kHz -- the DAC running 8x too fast.
        let zeros = samples.iter().filter(|s| s[0] == 0 && s[1] == 0).count();
        let (upper, lower) = (level(tone), level(-tone));
        println!(
            "+10 kHz: {:.1} dBFS, -10 kHz {:.1} dB below it; {zeros} zero samples",
            20.0 * upper.log10(),
            20.0 * (upper / lower.max(1e-12)).log10()
        );
        // Measured: -18.1 dBFS for the 0.5 amplitude sent (the loopback
        // path's own scaling), and no image at all.
        assert!(upper > 0.05, "no tone came back: {upper}");
        assert!(upper > 30.0 * lower, "wrong sideband or image: +{upper} -{lower}");
        assert!(zeros < samples.len() / 1000, "the DAC ran dry: {zeros} zero samples");
    }

    #[test]
    fn ozy_atlas_config_matches_pihpsdr_defaults() {
        // piHPSDR, all atlas_* settings at their defaults:
        // CONFIG_MERCURY | CONFIG_PENELOPE (Penny supplies 122.88 MHz).
        assert_eq!(ozy_atlas_config(true, OZY_122_88_PENELOPE, OZY_10MHZ_ATLAS), 0x60);
        // No Penny (the automatic choice): Mercury supplies 122.88 MHz.
        assert_eq!(ozy_atlas_config(false, OZY_122_88_MERCURY, OZY_10MHZ_ATLAS), 0x50);
        // Mercury for both clocks, Penny present for TX.
        assert_eq!(ozy_atlas_config(true, OZY_122_88_MERCURY, OZY_10MHZ_MERCURY), 0x78);
        // Penny as a clock source marks it present even if undetected.
        assert_eq!(ozy_atlas_config(false, OZY_122_88_MERCURY, OZY_10MHZ_PENELOPE), 0x74);
    }

    /// Issue #13: an uncalibrated Hermes-Lite must reach full drive at
    /// its 5 W maximum, not the ~59/255 the 100 W default gave.
    #[test]
    fn uncalibrated_hermes_lite_reaches_full_drive() {
        let level = drive_byte_for_watts(5.0, default_pa_gain_db(Boards::HermesLite2));
        assert!(level >= 250, "level {level}");
        assert_eq!(hl2_drive_level_and_scale(level).0, 240);
        assert_eq!(default_pa_gain_db(Boards::Orion2), DEFAULT_PA_GAIN_DB);
        // G2: 8 W was drive 74 at 38.8 dB (over 100 W on a real G2
        // Ultra); at 53 dB it's about a fifth of that voltage.
        assert_eq!(drive_byte_for_watts(8.0, DEFAULT_PA_GAIN_DB), 74);
        assert_eq!(drive_byte_for_watts(8.0, default_pa_gain_db(Boards::Saturn)), 14);
    }

    /// P1's radio mic: one sample kept per sample rate / 48000.
    #[test]
    fn p1_mic_divisor_reduces_to_48k() {
        assert_eq!(p1_mic_divisor(48_000), 1);
        assert_eq!(p1_mic_divisor(192_000), 4);
        assert_eq!(p1_mic_divisor(384_000), 8);
        assert_eq!(p1_mic_divisor(0), 1);
    }

    /// The G2's XLR mic input is byte 50 bit 0x20, as deskHPSDR and
    /// Thetis; the other byte 50 bits are left alone.
    #[test]
    fn p2_mic_xlr_sets_byte_50_bit_5() {
        let keyer = CwKeyerValues { mode: 0, speed_wpm: 0, weight: 0, sidetone_volume: 0, sidetone_freq_hz: 0, hang_time_ms: 0 };
        let packet = |xlr| p2_tx_specific_packet(0, true, false, false, false, xlr, false, 0, keyer, false)[50];
        assert_eq!(packet(false), 0x00);
        assert_eq!(packet(true), 0x20);
    }

    /// Every write of a clock sequence, as (register, value).
    fn hl2_clock_writes(clock: &mut Hl2Clock, cl1: bool, cl2_khz: u32) -> Vec<(u8, u8)> {
        let mut writes = Vec::new();
        while let Some((c0, c1, c2, reg, val)) = clock.next_cc(cl1, cl2_khz) {
            assert_eq!((c0, c1, c2), (0x78, 0x06, 0xea), "I2C bus 1 write to the VersaClock, as deskHPSDR");
            writes.push((reg, val));
        }
        writes
    }

    /// CL1 as a 10 MHz reference with CL2 at 10 MHz is exactly
    /// deskHPSDR's HL2CL1on sequence (which always pairs them); CL2's
    /// divider for 61.44 MHz from the crystal is hermeslite.py's
    /// enable_cl2_61p44 (21.25: 0x015, fraction 0x400000).
    #[test]
    fn hl2_clock_writes_match_the_references() {
        let deskhpsdr_cl1_on: [u8; 48] = [
            0x10, 0xc0, 0x13, 0x03, 0x10, 0x40, 0x2d, 0x01, 0x2e, 0x20, 0x22, 0x03, 0x23, 0x00, 0x24, 0x00, 0x25,
            0x00, 0x19, 0x00, 0x1A, 0x00, 0x1B, 0x00, 0x18, 0x00, 0x17, 0x12, 0x62, 0x3b, 0x2c, 0x00, 0x31, 0x81,
            0x3d, 0x09, 0x3e, 0x00, 0x32, 0x00, 0x33, 0x00, 0x34, 0x00, 0x35, 0x00, 0x63, 0x01,
        ];
        let mut clock = Hl2Clock::default();
        let writes: Vec<u8> = hl2_clock_writes(&mut clock, true, 10_000).into_iter().flat_map(|(r, v)| [r, v]).collect();
        assert_eq!(writes, deskhpsdr_cl1_on);

        let cl2 = hl2_cl2_on(61_440, false);
        assert_eq!(&cl2[3..9], &[(0x3d, 0x01), (0x3e, 0x50), (0x32, 0x01), (0x33, 0x00), (0x34, 0x00), (0x35, 0x00)]);
    }

    /// Nothing is sent with both off (the HL2's power-on state); a change
    /// sends only what it needs, once; CL1 changing sets CL2 again, as
    /// its divider depends on the VCO.
    #[test]
    fn hl2_clock_sends_only_changes() {
        let mut clock = Hl2Clock::default();
        assert!(hl2_clock_writes(&mut clock, false, 0).is_empty(), "defaults: nothing");
        let on = hl2_clock_writes(&mut clock, false, 116_000);
        assert_eq!(on.len(), 10, "CL2 only");
        assert!(hl2_clock_writes(&mut clock, false, 116_000).is_empty(), "not repeated");
        let cl1 = hl2_clock_writes(&mut clock, true, 116_000);
        assert_eq!(cl1.len(), 24, "CL1, then CL2 for the new VCO");
        assert_ne!(cl1[14..], on[..], "a different divider from 1440 MHz");
        let off = hl2_clock_writes(&mut clock, true, 0);
        assert_eq!(off, HL2_CL2_OFF.to_vec());
        assert_eq!(hl2_clock_writes(&mut clock, false, 0), HL2_CL1_10MHZ_OFF.to_vec());
    }

    /// Values from the IO board's own frequency-code table
    /// (james.ahlstrom.name/frequencycodes.html, hertz2fcode).
    #[test]
    fn hl2_iob_fcode_matches_board() {
        assert_eq!(hl2_iob_fcode(0), 0);
        assert_eq!(hl2_iob_fcode(7_100_000), 92);
        assert_eq!(hl2_iob_fcode(144_200_000), 138);
    }

    #[test]
    fn hl2_iob_probes_until_detected_then_writes_registers() {
        let mut iob = Hl2IoBoard::default();
        // Probe first, then quiet for HL2_IOB_PROBE_EVERY slots.
        assert_eq!(iob.next_cc(false, 0, 0, 0), Some((0xFA, 0x07, 0x80 | 0x41, 0, 0)));
        for _ in 0..HL2_IOB_PROBE_EVERY {
            assert_eq!(iob.next_cc(false, 0, 0, 0), None);
        }
        assert!(iob.next_cc(false, 0, 0, 0).is_some());

        let tx: u64 = 144_200_000;
        let w = |reg, val| Some((0x7A, 0x06, 0x80 | 0x1D, reg, val));
        assert_eq!(iob.next_cc(true, tx, tx, 1), w(5, 1)); // reset once
        assert_eq!(iob.next_cc(true, tx, tx, 1), None); // the normal 0x2E slot
        for reg in 0..5u8 {
            let byte = (tx >> (8 * (4 - reg as u32))) as u8;
            assert_eq!(iob.next_cc(true, tx, tx, 1), w(reg, byte));
        }
        assert_eq!(iob.next_cc(true, tx, tx, 1), w(11, 1));
        assert_eq!(iob.next_cc(true, tx, tx, 1), w(13, 138));
        assert_eq!(iob.next_cc(true, tx, tx, 1), None); // cycle repeats, no second reset
        assert_eq!(iob.next_cc(true, tx, tx, 1), w(0, 0));
    }

    #[test]
    fn hl2_iob_probe_answer_recognised() {
        assert!(hl2_iob_probe_answered(&[0xFA, 0xF1, 0xF1, 0xF1, 0xF1]));
        assert!(hl2_iob_probe_answered(&[0xFB, 0xF1, 0xF1, 0xF1, 0xF1])); // PTT bit set
        assert!(!hl2_iob_probe_answered(&[0x7A, 0xF1, 0xF1, 0xF1, 0xF1])); // not an ACK
        assert!(!hl2_iob_probe_answered(&[0xFE, 0xF1, 0xF1, 0xF1, 0xF1])); // address 0x3F: I2C failed
        assert!(!hl2_iob_probe_answered(&[0xFA, 0x00, 0x00, 0x00, 0x00]));
    }

    /// See RxAudioPacer's own doc comment for the full history this
    /// asserts against. Core property: with `last_tick` set to barely
    /// half a real sample-period in the past, `tick()`'s returned
    /// `per_slot_advance` can never accumulate to a whole sample across
    /// one frame's 63 slots, so with `prev == next` every slot must
    /// show that same flat value untouched -- no premature consumption.
    /// Deliberately NOT "zero elapsed" (which would be sensitive to how
    /// long the two Instant::now() calls involved actually take on the
    /// test machine) -- half a sample-period of comfortable margin
    /// makes this robust regardless.
    #[test]
    fn rx_audio_pacer_holds_flat_within_half_a_real_sample_period() {
        let queue = stereo_queue(vec![-1.0, 1.0, -1.0, 1.0]);
        let mut pacer = RxAudioPacer::new();
        pacer.prev = (0.25, 0.25);
        pacer.next = (0.25, 0.25);
        pacer.last_tick = Instant::now() - Duration::from_secs_f64(0.5 / 48_000.0);

        let per_slot_advance = pacer.tick();
        let mut frame = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame, &queue, &mut pacer, per_slot_advance, false);

        let mut b = HEADER_SIZE;
        while b + 8 <= USB_FRAME_SIZE {
            let s = i16::from_be_bytes([frame[b], frame[b + 1]]);
            let sample = s as f32 / i16::MAX as f32;
            assert!((sample - 0.25).abs() < 0.01, "expected flat 0.25, got {sample}");
            // No IQ goes out in this slot while receiving.
            assert_eq!(&frame[b + 4..b + 8], &[0, 0, 0, 0]);
            b += 8;
        }
        // Queue must be untouched -- nothing was due yet.
        assert_eq!(queue.lock().unwrap().len(), 4);
    }

    /// With `last_tick` set 1.5 real sample-periods in the past, ONE
    /// packet (both frames -- see tick()'s doc comment for why
    /// per_slot_advance is scaled for the whole 126-slot packet, not
    /// one frame's own 63) must consume exactly ONE real queued value
    /// (frac crosses 1.0 partway through, never reaches 2.0), and the
    /// output must have moved TOWARD that value (interpolating), not
    /// jumped straight to it or stayed at the starting 0.0.
    #[test]
    fn rx_audio_pacer_consumes_exactly_one_sample_after_one_real_interval() {
        let queue = stereo_queue(vec![0.5, -0.5]);
        let mut pacer = RxAudioPacer::new();
        pacer.last_tick = Instant::now() - Duration::from_secs_f64(1.5 / 48_000.0);

        let per_slot_advance = pacer.tick();
        let mut frame0 = [0u8; USB_FRAME_SIZE];
        let mut frame1 = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame0, &queue, &mut pacer, per_slot_advance, false);
        fill_rx_audio_payload(&mut frame1, &queue, &mut pacer, per_slot_advance, false);

        assert_eq!(queue.lock().unwrap().len(), 1, "exactly one sample should have been consumed");
        let last = HEADER_SIZE + 62 * 8;
        let s = i16::from_be_bytes([frame1[last], frame1[last + 1]]);
        let sample = s as f32 / i16::MAX as f32;
        assert!(sample > 0.0 && sample <= 0.5, "expected interpolation toward the queued 0.5, got {sample}");
    }

    /// A long stall (thread scheduling, sample-rate change, etc.)
    /// leaving `last_tick` far in the past must resync to real time
    /// rather than burst-draining the whole backlog to "catch up" --
    /// same "resync, don't chase" choice already made for sender_loop's
    /// own next_send and tci.rs's next_audio_send (see RxAudioPacer's
    /// doc comment): consumption this call is capped to PACKET_SLOT_COUNT
    /// (126 -- a full packet's worth), nowhere near the 48000 nominally
    /// "due" after a full second, and last_tick moves to ~now
    /// regardless so the rest of that backlog is simply dropped, not
    /// carried forward to burst through on a later call.
    #[test]
    fn rx_audio_pacer_resyncs_after_a_long_stall_without_bursting() {
        let queue = stereo_queue(vec![0.1; 400]);
        let mut pacer = RxAudioPacer::new();
        pacer.last_tick = Instant::now() - Duration::from_secs(1);

        let per_slot_advance = pacer.tick();
        let mut frame0 = [0u8; USB_FRAME_SIZE];
        let mut frame1 = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame0, &queue, &mut pacer, per_slot_advance, false);
        fill_rx_audio_payload(&mut frame1, &queue, &mut pacer, per_slot_advance, false);

        let remaining = queue.lock().unwrap().len();
        assert!(
            remaining >= 400 - PACKET_SLOT_COUNT as usize,
            "consumed more than the per-packet cap of {PACKET_SLOT_COUNT} allows: {remaining} left"
        );
        assert!(pacer.last_tick.elapsed() < Duration::from_millis(50), "last_tick should have resynced to ~now");
    }

    /// ROOT CAUSE regression test for a real report (ANAN-100D, Protocol
    /// 1, "Send RX audio to radio" -- immediately after RxAudioPacer
    /// first switched to real-time measurement): at 48kHz (the unity-
    /// ratio case, and the lower/more common ADC rate a standard board
    /// like a 100D actually runs at, unlike this pacer's original
    /// 192kHz-only verification), a full real second/48000 sample
    /// interval elapsed since the last tick should let one packet (both
    /// frames combined, 126 slots) consume up to a full 126 real
    /// samples -- confirmed here by calling tick() ONCE (as
    /// p1_build_packet's real call site now does) and filling BOTH
    /// frames from that single per_slot_advance: all 126 queued values
    /// must be consumed, not just 63 (which an earlier, buggy version
    /// -- measuring and capping separately inside each frame call --
    /// would have silently discarded).
    #[test]
    fn rx_audio_pacer_consumes_a_full_packet_across_both_frames_at_unity_ratio() {
        let queue = stereo_queue(vec![0.2; 200]);
        let mut pacer = RxAudioPacer::new();
        // A full packet's worth of real time at 48kHz (126 samples).
        pacer.last_tick = Instant::now() - Duration::from_secs_f64(126.0 / 48_000.0);

        let per_slot_advance = pacer.tick();
        assert!((per_slot_advance - 1.0).abs() < 0.001, "expected unity advance, got {per_slot_advance}");
        let mut frame0 = [0u8; USB_FRAME_SIZE];
        let mut frame1 = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame0, &queue, &mut pacer, per_slot_advance, false);
        fill_rx_audio_payload(&mut frame1, &queue, &mut pacer, per_slot_advance, false);

        let remaining = queue.lock().unwrap().len();
        assert_eq!(remaining, 200 - 126, "expected a full packet (126) consumed across both frames, got {remaining} left");
    }

    /// Direct smoothness check for the interpolation this pacer went
    /// back to (see RxAudioPacer's own doc comment for why): at a
    /// ~4-slots-per-real-sample ratio (matching 192kHz, where this was
    /// originally verified), consecutive slots must never jump by more
    /// than one interpolation step can produce, even when the queued
    /// samples swing across the whole -1.0..1.0 range every real
    /// sample -- a flat zero-order hold at this ratio would instead
    /// show a jump of nearly the full 2.0 swing every ~4 slots, which
    /// is the "raspy... changes when someone is talking" artifact a
    /// real report described.
    #[test]
    fn rx_audio_pacer_interpolates_without_staircase_steps() {
        let queue = stereo_queue(vec![-1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0]);
        let mut pacer = RxAudioPacer::new();
        // 31.5 real samples' worth of elapsed time over one packet's
        // 126 slots = per_slot_advance of 31.5/126 = 0.25, i.e. one
        // real sample consumed every 4 slots -- the same ratio 192kHz
        // works out to (this pacer's original verification case).
        pacer.last_tick = Instant::now() - Duration::from_secs_f64(31.5 / 48_000.0);
        let per_slot_advance = pacer.tick();
        assert!((per_slot_advance - 0.25).abs() < 0.001, "expected 0.25, got {per_slot_advance}");

        let mut frame0 = [0u8; USB_FRAME_SIZE];
        let mut frame1 = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame0, &queue, &mut pacer, per_slot_advance, false);
        fill_rx_audio_payload(&mut frame1, &queue, &mut pacer, per_slot_advance, false);

        let mut samples = Vec::new();
        for frame in [&frame0, &frame1] {
            let mut b = HEADER_SIZE;
            while b + 8 <= USB_FRAME_SIZE {
                let s = i16::from_be_bytes([frame[b], frame[b + 1]]);
                samples.push(s as f32 / i16::MAX as f32);
                b += 8;
            }
        }
        let max_reasonable_step = 2.0 * per_slot_advance as f32 + 0.05;
        for w in samples.windows(2) {
            let step = (w[1] - w[0]).abs();
            assert!(
                step <= max_reasonable_step,
                "jump of {step} between consecutive slots exceeds {max_reasonable_step} -- looks held, not interpolated"
            );
        }
    }
    /// A mono test signal as the stereo radio-audio queue.
    fn stereo_queue(samples: Vec<f32>) -> Mutex<VecDeque<(f32, f32)>> {
        Mutex::new(samples.into_iter().map(|v| (v, v)).collect())
    }

    /// Left and right reach the radio separately (Audio Pan, binaural):
    /// P1's slot is L, R, then TX I/Q; P2's audio packet is L, R pairs.
    #[test]
    fn radio_audio_keeps_left_and_right() {
        let queue: Mutex<VecDeque<(f32, f32)>> = Mutex::new(VecDeque::from(vec![(0.5, -0.25); 200]));
        let mut pacer = RxAudioPacer::new();
        pacer.prev = (0.5, -0.25);
        pacer.next = (0.5, -0.25);
        let mut frame = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame, &queue, &mut pacer, 1.0, false);
        let b = HEADER_SIZE;
        let left = i16::from_be_bytes([frame[b], frame[b + 1]]) as f32 / 32767.0;
        let right = i16::from_be_bytes([frame[b + 2], frame[b + 3]]) as f32 / 32767.0;
        assert!((left - 0.5).abs() < 0.01 && (right + 0.25).abs() < 0.01, "P1: {left} {right}");

        let packet = p2_audio_packet(0, &queue, false);
        let left = i16::from_be_bytes([packet[4], packet[5]]) as f32 / 32767.0;
        let right = i16::from_be_bytes([packet[6], packet[7]]) as f32 / 32767.0;
        assert!((left - 0.5).abs() < 0.01 && (right + 0.25).abs() < 0.01, "P2: {left} {right}");

        // Swapped (RADIO_AUDIO_SWAP): right first.
        let mut frame = [0u8; USB_FRAME_SIZE];
        fill_rx_audio_payload(&mut frame, &queue, &mut pacer, 1.0, true);
        let first = i16::from_be_bytes([frame[b], frame[b + 1]]) as f32 / 32767.0;
        assert!((first + 0.25).abs() < 0.01, "P1 swapped: {first}");
        let packet = p2_audio_packet(0, &queue, true);
        let first = i16::from_be_bytes([packet[4], packet[5]]) as f32 / 32767.0;
        assert!((first + 0.25).abs() < 0.01, "P2 swapped: {first}");
    }
}
