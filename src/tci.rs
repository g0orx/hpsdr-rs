/*
    Minimal implementation of the TCI (Transceiver Control Interface)
    protocol -- an open WebSocket-based control protocol originally from
    Expert Electronics (ExpertSDR2/3), also supported by Thetis/
    OpenHPSDR and digital-mode software like JTDX. Listens on
    0.0.0.0:50001 by default (Thetis's own default TCI port, and what
    real-world TCI Remote/TCI Remote Compactor setups were confirmed
    using via packet capture during this project's own interop
    debugging -- an earlier default of 40001 here, cited as "TCI's
    standard default port", didn't match that in practice; bound to
    all interfaces rather than just loopback) so a client on another
    machine on the network -- a remote-operating laptop, a tablet, a
    separate shack PC -- can connect too, not just software running on
    this same machine. This protocol has no authentication of its own,
    so anyone who can reach this port on the network can control the
    radio; only expose it on networks you trust.

    CONFIDENCE LEVEL, please read before trusting this blindly:
    - Command syntax (`name:arg1,arg2,...;`, reserved chars :,;) and the
      default port are confirmed from the official protocol README
      (github.com/ExpertSDR3/TCI), and since then directly against
      Expert Electronics' own "TCI Protocol Ver. 2.0" PDF (12 Jan 2024)
      -- the authoritative spec, not a third-party reconstruction.
    - The specific commands implemented here (vfo, modulation, trx,
      audio_start/stop, iq_start/stop, rit_offset, rit_enable,
      xit_offset, xit_enable) and their argument order are confirmed
      against BOTH that spec and JTDX's actual working TCI client
      implementation (TCITransceiver.cpp) -- except rit/xit, whose
      argument order (receiver,value/bool) is inferred from this
      project's own already-existing initial-state push for these same
      commands (see handle_client), not independently re-verified.
      rx_nb_enable/rx_nr_enable's plain (non-_ex) form and argument
      order (receiver,bool) are confirmed against a real captured
      Thetis<->SunSDR2PRO session (TCIServer.cs's reference dump);
      rx_nb2_enable and the _ex variants (which add a 1-indexed `stage`
      argument selecting which NB/NR stage) are confirmed against a
      real TCI Remote session log (tci_log.txt) exercising all of
      NB/NB2/NR/NR2/NR3/NR4 -- see rx_nb_enable_ex/rx_nr_enable_ex's own
      doc comments for the real bug this caught (stage was originally
      assumed 0-indexed and, for NR, ignored outright). rx_anf_enable/
      rx_bin_enable follow the exact same bare-query-or-set pattern
      (base command syntax already confirmed for rx_*_enable in
      general) but, unlike NB/NR, have NOT yet been exercised against a
      real client's own ANF/BIN buttons specifically -- flag any report
      of unexpected behavior from those two the same way NB/NR's own
      _ex indexing bug was found, rather than assuming this pattern
      definitely holds for them too.
    - The *initial handshake sequence* sent on connect now includes
      every Initialization command the spec defines (section 4.1):
      protocol, device, vfo_limits, trx_count, channels_count,
      receive_only, modulations_list, plus vfo/modulation/trx state and
      start;/ready; (semicolon-terminated, start before ready -- CONFIRMED
      against a real packet capture of actual Thetis wire traffic, see
      handle_client's own doc comment at the send site for the full story
      of why a written protocol reference claiming otherwise turned out
      to be wrong here), and if_limits (a fixed -96000..96000 Hz range --
      no real IF-shift-within-panorama concept implemented here to report
      an exact one for, but a static "wide enough" range is harmless and
      this field is documented as accepted-and-discarded by TCI Remote
      regardless).
    - TCI mode-string spellings (LSB/USB/CWL/CWU/etc.; CW is CWL/CWU
      as Thetis reports it, a plain CW from a client taken by frequency) match the spec's own
      MODULATIONS_LIST example and are cross-checked against JTDX/
      WSJT-X source for exact case-sensitivity behavior (see
      mode_to_tci's doc comment).
    - trx's optional 3rd argument (signal source: tci/mic1/mic2/micPC/
      ecoder2, spec section 4.2) is now parsed -- see tci_wants_mic's
      doc comment in radio.rs for what it does and, importantly, what
      it deliberately does NOT do (flip Auto's default when arg3 is
      absent, which would break TCI Remote's confirmed-working TX audio
      path -- that client never sends arg3 at all).
    - tungstenite's exact API surface (accept(), get_ref(), etc.) is
      from general knowledge of the crate, not verified against 0.29
      specifically -- same caveat as every other external-crate API in
      this project.
    - The binary streaming format (audio_start/audio_stop/iq_start/
      iq_stop, and the 64-byte header + LE f32 samples it triggers) is
      confirmed against rustyHPSDR's own TCI server
      (~/github/rustyHPSDR/src/tci/mod.rs) -- the strongest reference
      available here, since the user has it directly confirmed
      working against TCI Remote, the exact client this was written
      for. An earlier pass was based on github.com/ftl/tci (a clean
      independent Go client library) instead, which got several
      concrete details wrong once cross-checked against rustyHPSDR:
      Format=4 instead of the correct 3, no explicit `channels` field
      (rustyHPSDR always declares stereo, channels=2, as its own
      header field rather than folding it into reserved padding),
      9 reserved u32s instead of 8, `length` as total float count
      instead of frame-pair count, and I/Q samples in the naive I-then-Q
      order rather than rustyHPSDR's explicitly-swapped Q-then-I.
      rustyHPSDR also streams audio to any connected client
      unconditionally (no audio_start/audio_stop gate at all, only
      iq_start/iq_stop) -- matched here too (audio_streaming defaults
      to true), while still honoring audio_start/audio_stop if a
      client sends them, for compatibility with clients that expect
      that gate to exist. Thetis's own TCI server
      (TAPR/OpenHPSDR-Thetis/.../TCIServer.cs) turned out to have this
      as a literal `// todo !` stub, so wasn't usable as a reference at
      all.

    trx (PTT) flips RadioSession's mox flag -- same one the on-screen
    PTT button and rigctl's set_ptt use. See rigctl.rs's module note on
    the "armed but keyed with silence" gap if TX isn't enabled in
    Settings -> TX when a client sends trx:0,true;.

    Unlike rigctl.rs: TCI also streams RX audio (audio_start/stop) and
    raw wideband IQ (iq_start/stop, which is what lets a client render
    its own spectrum/waterfall -- TCI has no separate spectrum message
    type) to clients, as TCI Remote (an Android remote-listening app)
    needs both to be useful for anything beyond frequency/mode/PTT
    sync. See spectrum.rs's tci_audio_out/iq_out doc comments for
    where this data actually comes from -- dedicated taps, not shared
    with the existing local-playback/analyzer consumers of similar
    data, since a second reader of an already-consumed queue would
    steal samples from the first.

    TX audio (a client sending audio to the radio, e.g. for voice
    macros or a fully remote digital-mode setup) is implemented and
    confirmed working end-to-end against TCI Remote: PTT, TxChrono
    requests, and the TX_AUDIO_STREAM response are all exchanged
    correctly, and the received audio reaches WDSP's TXA chain at a
    proper level (verified via its own internal meters against a Tune
    baseline). One real-world quirk found along the way: TCI Remote's
    `length` header field does NOT follow the frame-pair convention
    this project's own outgoing messages use (see
    decode_binary_message's doc comment) -- incoming payload size is
    derived from the actual received byte count instead of trusting
    that field. Received TX audio lands in radio.rs's
    RadioSession::tci_tx_audio, which tx.rs's TXA loop prefers over the
    local mic_buffer on any chunk where it has data (see run()'s doc
    comment there) -- so local mic PTT keeps working completely
    unaffected whenever no TCI client is actively sending audio.
*/

use crate::debug_log::DebugLog;
use crate::spectrum::{Agc, DemodParams, Mode, NoiseBlanker, NoiseReduction};
use std::collections::{HashMap, VecDeque};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tungstenite::Message;

pub const DEFAULT_ADDR: &str = "0.0.0.0:50001";
/// PROTOCOL:program-name,protocol-version; -- confirmed against the
/// official TCI Protocol spec (v2.0, section 4.1): arg1 is the program
/// name, arg2 the TCI protocol version implemented.
///
/// BUG FIX: previously sent this project's own name ("protocol:
/// hpsdr-rs,1.9;"), on the reasonable-looking assumption that a
/// client wouldn't care what a server calls itself. Root-caused a
/// real report of WSJT-X-over-TCI TX audio being consistently
/// splattered/uncopyable regardless of any audio-content fix tried
/// (gain, clamping, interpolating around WSJT-X's own known ring-
/// buffer corruption -- all real, all necessary, none sufficient) via
/// a controlled A/B on completely different hardware/software (Thetis
/// on a separate laptop, same WSJT-X): Thetis's native "protocol:
/// Thetis,2.0;" greeting produces the exact same broken TX audio;
/// switching on Thetis's own "Emulate ExpertSDR3 protocol" option --
/// confirmed by reading Thetis's TCIServer.cs to change nothing but
/// this one greeting string, to "protocol:ExpertSDR3,2.0;" -- made TX
/// audio clean immediately, confirmed via PSKReporter spots and a
/// clean waterfall on a separate receiving radio. WSJT-X's TCI client
/// evidently gates its own TX-audio handling on recognizing
/// "ExpertSDR3" specifically as the declared server, not on anything
/// about the actual wire content. Mirrors Thetis's exact known-good
/// string (including its "2.0" version claim) rather than this
/// project's own real implemented-command-set version, since the
/// point is to be recognized as ExpertSDR3-compatible, not to
/// accurately self-describe.
const PROTOCOL_MESSAGE: &str = "protocol:ExpertSDR3,2.0;";

/// hpsdr-rs's own name and version, sent after PROTOCOL_MESSAGE.
const APP_MESSAGE: &str = concat!("app_ex:hpsdr-rs,", env!("CARGO_PKG_VERSION"), ";");

/// A swappable reference to "whichever DemodParams is current right
/// now" -- see TciServer::set_demod_params's doc comment (and
/// rigctl.rs's identical DemodParamsCell, which this mirrors) for why
/// this indirection exists.
type DemodParamsCell = Arc<Mutex<Arc<Mutex<DemodParams>>>>;

/// The main receiver's display (its spectrum row and S-meter), for the
/// remote extensions' spectrum stream (remote.rs) -- swapped like
/// DemodParamsCell when a sample-rate change rebuilds it (set_display).
/// None until main.rs sets it.
type DisplayCell = Arc<Mutex<Option<Arc<Mutex<crate::spectrum::SpectrumDisplay>>>>>;

/// The two dedicated streaming taps a SpectrumHandle exposes for TCI
/// specifically (spectrum.rs's tci_audio_out/iq_out -- NOT the same
/// queues local playback/other consumers use, see that module's doc
/// comments for why). Bundled together since they always come from
/// and get swapped together with the same SpectrumHandle.
#[derive(Clone)]
struct AudioIqTaps {
    audio: Arc<Mutex<VecDeque<(f32, f32)>>>,
    iq: Arc<Mutex<VecDeque<(f32, f32)>>>,
}

/// Swappable the same way DemodParamsCell is -- see
/// TciServer::set_audio_iq's doc comment.
type AudioIqCell = Arc<Mutex<AudioIqTaps>>;

/// One connected client's own private audio/IQ queue -- REPLACES the
/// earlier design where every client drained the SAME shared AudioIqCell
/// directly. ROOT CAUSE FIX for a real report ("intermittent/bouncing
/// audio" with 2 clients connected, and separately, a healthy/actively-
/// streaming client getting killed within milliseconds by a second
/// connection arriving -- confirmed via tci_log.txt timestamps, and by
/// the user's own observation that starting "TCI Remote Compactor"
/// opens two connections immediately): this project used to paper over
/// the queue-sharing problem with single-client "supersede" enforcement
/// (kill whichever client was already connected the instant a new TCP
/// connection arrived), which piHPSDR-style server behavior never
/// required and which an authoritative TCI Remote/Compactor protocol
/// reference the user found explicitly says is the wrong model ("the
/// server must broadcast state changes to all connected clients").
/// Worse, the supersede logic didn't even require the NEW connection to
/// finish its own WebSocket handshake first -- any raw TCP accept()
/// killed the previous (possibly perfectly healthy) client -- and
/// separately, `handle_client`'s own "clear stale queue on connect"
/// step cleared the SHARED queue out from under an already-connected
/// client too. Giving each client its own queue, fed by a single
/// dedicated broadcaster (spawn_audio_iq_broadcaster) that's the ONLY
/// reader of the real shared taps, removes the need for any of that:
/// clients can now come and go freely with no cross-talk.
struct ClientAudioIqSink {
    audio: Mutex<VecDeque<(f32, f32)>>,
    iq: Mutex<VecDeque<(f32, f32)>>,
    /// Receiver 1's audio and IQ (see Rx2Share), filled the same way.
    audio2: Mutex<VecDeque<(f32, f32)>>,
    iq2: Mutex<VecDeque<(f32, f32)>>,
}

/// TCI's receiver 1, as Thetis's RX2: hpsdr-rs's first extra receiver
/// (the lowest-numbered one open -- the "RX 2" window when it's there).
/// Thetis's TCI server has two receivers, and its clients expect that,
/// so this is too: trx_count is 2, and rx_enable:1 says whether there's
/// an extra receiver behind it now. Transmit stays with receiver 0.
///
/// Extra receivers keep their frequencies and RIT in main.rs's own
/// state, so main.rs publishes them here every frame (set_rx2) and
/// applies what clients ask for (take_rx2_requests), as it does the
/// band buttons; their DSP settings, audio and S-meter are shared
/// directly (Rx2Taps), as the main receiver's are.
#[derive(Default)]
pub struct Rx2Share {
    rx: Mutex<Option<(Rx2Taps, Rx2State)>>,
    requests: Mutex<Rx2Requests>,
}

#[derive(Clone)]
pub struct Rx2Taps {
    pub demod_params: Arc<Mutex<DemodParams>>,
    pub audio: Arc<Mutex<VecDeque<(f32, f32)>>>,
    pub iq: Arc<Mutex<VecDeque<(f32, f32)>>>,
    pub display: Arc<Mutex<crate::spectrum::SpectrumDisplay>>,
}

/// Receiver 1's frequencies: where it's listening, the centre of its
/// spectrum (its DDC), its VFO B, RIT and CTUN; and its IQ rate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rx2State {
    pub sample_rate_hz: u32,
    pub frequency_hz: u64,
    pub dds_hz: u64,
    pub vfo_b_hz: u64,
    pub rit_enabled: bool,
    pub rit_offset_hz: i32,
    pub ctun: bool,
}

/// What clients have asked of receiver 1 since main.rs last looked.
#[derive(Debug, Default, PartialEq)]
pub struct Rx2Requests {
    pub frequency_hz: Option<u64>,
    pub vfo_b_hz: Option<u64>,
    pub rit_enabled: Option<bool>,
    pub rit_offset_hz: Option<i32>,
    pub ctun: Option<bool>,
    /// rx_enable:1,<bool> -- open or close it.
    pub enable: Option<bool>,
}

impl Rx2Share {
    fn get(&self) -> Option<(Rx2Taps, Rx2State)> {
        self.rx.lock().unwrap().clone()
    }
}

/// Registry of currently-connected clients' own sinks, as Weak refs so a
/// client that disconnects (normally, or via an early return/panic on
/// any of handle_client's several exit paths) is automatically dropped
/// from the fan-out on the broadcaster's next tick, with no explicit
/// unregister bookkeeping needed at each exit point.
type ClientAudioIqRegistry = Arc<Mutex<Vec<Weak<ClientAudioIqSink>>>>;

/// Caps how much unconsumed audio/IQ a single client's own sink can
/// accumulate before the oldest data gets dropped -- protects memory if
/// one client's connection stalls (slow network, blocked send) while
/// others keep streaming normally. Matches the existing shared-tap
/// queues' own "drop oldest once full" behavior (see spectrum.rs's
/// tci_audio_out/iq_out doc comments), just enforced per-client now
/// that each client has its own queue instead of sharing one. ~1s of
/// audio at 48kHz; the IQ figure is generous headroom across every
/// sample rate this app supports (up to 1.536Msps -- see main.rs's rate
/// list -- would still buffer over 100ms before dropping).
const CLIENT_SINK_MAX_AUDIO_SAMPLES: usize = 48_000;
const CLIENT_SINK_MAX_IQ_PAIRS: usize = 200_000;

/// Max audio/IQ frame-pairs sent in a single WebSocket binary message.
/// A client's sink can legitimately accumulate a large backlog -- e.g.
/// it hasn't sent iq_start yet (the broadcaster fills every registered
/// sink regardless), or its socket briefly stalled -- and draining that
/// whole backlog into ONE message produces frames far bigger than
/// anything seen in normal steady-state streaming. Confirmed via a real
/// packet capture (tcpdump + a hand-rolled TCP/WS reassembly, tshark
/// unavailable) of a TCI Remote Compactor probe connection: the very
/// first IQ send after iq_start was a single 1,600,064-byte frame (the
/// full 200,000-pair backlog cap), which the client's own WebSocket
/// library closed the connection over with code 1009 "Message Too Big"
/// (its default max is 1MiB) -- and matches this file's own earlier
/// doc comment (see the IQ send site below) describing the Compactor
/// re-sending iq_start every few hundred ms and eventually giving up,
/// exactly the symptom an oversized first frame would cause against a
/// client enforcing a smaller limit.
///
/// SIZES CORRECTED after a real, successful Compactor connection still
/// showed ~1s of visibly wrong (compressed-looking) spectrum right
/// after connecting even with the backlog clear (see iq_start's own
/// doc comment) in place. A real packet capture of the *working*
/// Compactor session this time (not the earlier failing probe) showed
/// IQ chunks maxing out at 4096 pairs/message -- this constant's
/// previous value -- multiple times per handle_client read-loop tick
/// (its ~20ms read timeout naturally accumulates up to a whole 20ms's
/// worth of IQ each iteration, e.g. 4096 pairs at 192kHz), i.e. still
/// coarse, bursty batches rather than smooth real-time delivery. A
/// side-by-side capture of Thetis's own reference server doing the
/// same iq_start showed it uses much finer 256-pair (2112-byte) IQ
/// chunks throughout, and its audio chunks match the client's own
/// declared audio_stream_samples (2048) rather than this project's
/// previous 4096 cap. Matching those confirmed reference sizes here
/// keeps every individual message the size a real client's own
/// buffering/rendering is presumably already tuned for, instead of
/// occasionally handing it an unusually large one.
///
/// Now a default and upper limit rather than fixed: a client can ask for
/// smaller blocks with `audio_stream_samples` (AUDIO_STREAM_SAMPLES_MIN
/// up to this), as Thetis allows (TCIServer.cs handleAudioStreamSamples
/// -- e.g. 960 for 20 ms at 48 kHz). The size it asks for is used for
/// both its RX audio messages and the TX audio it's asked for
/// (TxChrono), as Thetis does.
const MAX_AUDIO_SAMPLES_PER_MESSAGE: usize = 2048;
const AUDIO_STREAM_SAMPLES_MIN: usize = 100;
const MAX_IQ_PAIRS_PER_MESSAGE: usize = 256;

/// The single reader of the real shared audio/IQ taps -- drains them
/// and fans a clone of each batch out to every currently-registered
/// client's own sink, at the same ~5ms cadence handle_client's own
/// read-timeout loop already used for streaming (so this doesn't change
/// end-to-end latency). See ClientAudioIqSink's own doc comment for why
/// this replaced N client threads each draining the shared taps
/// directly.
///
/// TICK LOWERED from 20ms to 5ms (along with handle_client's matching
/// read timeout below) after a real report: connecting straight to
/// this project's TCI port showed no issue, and connecting to Thetis
/// through "TCI Remote Compactor" (a bandwidth-compacting relay, not
/// TCI Remote itself) showed no issue either, but this project through
/// the Compactor specifically showed a visible burst/gap/burst right
/// after connecting -- narrowing it to this project's own delivery
/// smoothness, not the chunk sizes (already matched to Thetis's own,
/// see MAX_IQ_PAIRS_PER_MESSAGE) or the Compactor itself. At a 20ms
/// tick, a whole 20ms's worth of IQ can accumulate before a single
/// send (e.g. ~4096 pairs at 192kHz -- BUFFER_SIZE=1024 samples,
/// produced by spectrum.rs's own analyzer loop roughly every 5ms at
/// that rate, means ~4 of its blocks land in one batch); a real
/// capture of Thetis's reference server showed it delivering far more
/// often than that. 5ms keeps each batch close to a single DSP block
/// even at this project's highest supported IQ rate, rather than
/// several stacked together.
fn spawn_audio_iq_broadcaster(
    audio_iq: AudioIqCell,
    registry: ClientAudioIqRegistry,
    remote_share: Arc<crate::remote::RemoteShare>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(5));
            let taps = audio_iq.lock().unwrap().clone();
            let audio_batch: Vec<(f32, f32)> = {
                let mut q = taps.audio.lock().unwrap();
                q.drain(..).collect()
            };
            // Receiver 1's audio and IQ, when there is one (see Rx2Share).
            let (audio2_batch, iq2_batch): (Vec<(f32, f32)>, Vec<(f32, f32)>) = match remote_share.rx2.get() {
                Some((rx2, _)) => (
                    rx2.audio.lock().unwrap().drain(..).collect(),
                    rx2.iq.lock().unwrap().drain(..).collect(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            if !audio2_batch.is_empty() || !iq2_batch.is_empty() {
                let mut clients = registry.lock().unwrap();
                for sink in clients.iter().filter_map(|w| w.upgrade()) {
                    let mut q = sink.audio2.lock().unwrap();
                    q.extend(audio2_batch.iter().copied());
                    while q.len() > CLIENT_SINK_MAX_AUDIO_SAMPLES {
                        q.pop_front();
                    }
                    drop(q);
                    let mut q = sink.iq2.lock().unwrap();
                    q.extend(iq2_batch.iter().copied());
                    while q.len() > CLIENT_SINK_MAX_IQ_PAIRS {
                        q.pop_front();
                    }
                }
                clients.retain(|w| w.strong_count() > 0);
            }
            let iq_batch: Vec<(f32, f32)> = {
                let mut q = taps.iq.lock().unwrap();
                q.drain(..).collect()
            };
            if audio_batch.is_empty() && iq_batch.is_empty() {
                continue;
            }
            let mut clients = registry.lock().unwrap();
            clients.retain(|w| w.strong_count() > 0);
            for sink in clients.iter().filter_map(|w| w.upgrade()) {
                if !audio_batch.is_empty() {
                    let mut q = sink.audio.lock().unwrap();
                    q.extend(audio_batch.iter().copied());
                    while q.len() > CLIENT_SINK_MAX_AUDIO_SAMPLES {
                        q.pop_front();
                    }
                }
                if !iq_batch.is_empty() {
                    let mut q = sink.iq.lock().unwrap();
                    q.extend(iq_batch.iter().copied());
                    while q.len() > CLIENT_SINK_MAX_IQ_PAIRS {
                        q.pop_front();
                    }
                }
            }
        }
    })
}

pub struct TciServer {
    demod_params: DemodParamsCell,
    display: DisplayCell,
    /// See remote::RemoteShare.
    remote_share: Arc<crate::remote::RemoteShare>,
    audio_iq: AudioIqCell,
    stop: Arc<AtomicBool>,
    /// Count of currently-connected clients -- genuinely N now (see
    /// ClientAudioIqSink's doc comment: multiple simultaneous clients
    /// are fully supported, not just tolerated during a handoff
    /// window). Lets the UI show "listening, no client" vs. "client(s)
    /// connected" separately from "not running at all" (server is
    /// None).
    connected: Arc<AtomicU32>,
    /// Local (this machine's) address each currently-connected client's
    /// socket actually landed on -- distinct from `addr` this server was
    /// started with (typically "0.0.0.0:PORT", meaningless for "which
    /// interface is actually in use" once real clients are connected).
    /// A real report: the TCI status badge's hover text just showed the
    /// 0.0.0.0 bind address regardless, not which of this machine's own
    /// interfaces/IPs a connection actually came in on. One entry per
    /// connected client (same multi-client model as `connected` above);
    /// the UI collapses to the distinct set of IPs, since the port is
    /// always this server's own.
    local_addrs: Arc<Mutex<Vec<std::net::SocketAddr>>>,
    thread: Option<JoinHandle<()>>,
    /// See spawn_audio_iq_broadcaster's doc comment -- the single
    /// reader of the shared audio/IQ taps, fanning out to every
    /// connected client's own sink. Joined by stop() same as `thread`.
    broadcaster_thread: Option<JoinHandle<()>>,
    /// Per-client handler threads -- stop() joins these too, not just
    /// the accept thread. handle_client already polls `stop` via its
    /// own read timeout (so it was never leaked indefinitely the way
    /// rigctl.rs's equivalent was before a matching fix), but without
    /// this a caller that immediately rebinds the same address (e.g.
    /// the user stopping/restarting this from Settings -> Network)
    /// could still race a client thread that hasn't quite exited yet.
    /// A sample-rate change no longer tears this server down at all
    /// anymore -- see set_demod_params.
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TciServer {
    /// Starts listening in the background on `addr` (e.g.
    /// "0.0.0.0:50001", the default -- or "127.0.0.1:50001" to restrict
    /// to this machine only). Returns Err if the address is invalid or
    /// the port is already in use.
    pub fn start(
        addr: &str,
        // Where an incoming `vfo` (set) command writes its request --
        // NOT the raw hardware frequency. See RadioSession::
        // requested_frequency_hz's doc comment: main.rs's own per-frame
        // loop reconciles this (moving the CTUN target if CTUN is on,
        // retuning the real hardware otherwise), since CTUN state lives
        // in the UI layer, not anywhere reachable from this server
        // thread.
        requested_frequency_hz: Arc<AtomicU64>,
        // See RadioSession::rx_frequency_hz's doc comment -- used for the
        // vfo/heartbeat frequency reports so a CTUN'd listen frequency is
        // reported correctly, not the parked hardware LO.
        rx_frequency_hz: Arc<AtomicU64>,
        // RadioSession::frequency_hz -- the real, parked hardware LO that
        // this project's raw wideband IQ tap (spectrum.rs's iq_out, what
        // dds/if below describe) is actually centered on. BUG FIX: dds/
        // if used to be derived from rx_frequency_hz (the CTUN'd listen
        // frequency) instead, i.e. dds==vfo and if_offset==0 always --
        // harmless with CTUN off (the two are equal then), but a real
        // report of TCI Remote's spectrum/waterfall being visibly offset
        // from its own frequency markers while CTUN was on traced back
        // to exactly this: a client is expected to center its panorama
        // on `dds` and place the tuned marker at `dds + if_offset`
        // (== vfo), so reporting dds==vfo when the real IQ data is
        // actually centered on the parked LO (a different frequency
        // whenever CTUN has shifted the listen point away from it)
        // draws the client's own axis right, but the underlying data --
        // genuinely captured around the LO -- ends up looking shifted
        // relative to it.
        hw_frequency_hz: Arc<AtomicU32>,
        // RadioSession::rx_rf_offset_hz: added to hw_frequency_hz so dds
        // is in the same (transverter RF) space as vfo. Without it, a
        // QO-100 LNB's ~9.75 GHz offset ended up in `if`.
        rx_rf_offset_hz: Arc<AtomicI64>,
        // See radio::VfoBShared: reported as vfo:0,1 and set by it.
        vfo_b: Arc<crate::radio::VfoBShared>,
        sample_rate: Arc<AtomicU32>,
        demod_params: Arc<Mutex<DemodParams>>,
        mox: Arc<AtomicBool>,
        // See main.rs's tx_frequency_allowed doc comment -- real
        // request, a safety default against accidentally transmitting
        // outside the ham bands, checked before "trx" is honored to key
        // ON.
        tx_frequency_hz: Arc<AtomicU32>,
        allow_out_of_band_tx: Arc<AtomicBool>,
        tci_audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
        iq_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
        tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
        tci_tx_gain: Arc<Mutex<f32>>,
        tci_wants_mic: Arc<AtomicBool>,
        // See RadioSession::rit_enabled/rit_offset_hz/xit_enabled/
        // xit_offset_hz's doc comments -- backs the incoming
        // rit_offset/rit_enable/xit_offset/xit_enable commands and their
        // real values in the initial state push.
        rit_enabled: Arc<AtomicBool>,
        rit_offset_hz: Arc<AtomicI32>,
        xit_enabled: Arc<AtomicBool>,
        xit_offset_hz: Arc<AtomicI32>,
        // For the initial state push's device: field -- the actual
        // detected board (e.g. "Orion2"), not this project's own name.
        // See handle_client's doc comment on why this matters.
        board_name: String,
        // RadioSession::cw_keyer: the CW hang time, and live keying from
        // remote clients (radio::CwLive).
        cw_keyer: Arc<crate::radio::CwKeyerAtomics>,
        logging: DebugLog,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        println!("tci: listening on {addr}");

        let demod_params: DemodParamsCell = Arc::new(Mutex::new(demod_params));
        let display: DisplayCell = Arc::new(Mutex::new(None));
        let remote_share = Arc::new(crate::remote::RemoteShare::default());
        let audio_iq: AudioIqCell = Arc::new(Mutex::new(AudioIqTaps { audio: tci_audio_out, iq: iq_out }));
        let stop = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicU32::new(0));
        // See TciServer::local_addrs's own doc comment.
        let local_addrs: Arc<Mutex<Vec<std::net::SocketAddr>>> = Arc::new(Mutex::new(Vec::new()));
        let client_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        // See ClientAudioIqSink/spawn_audio_iq_broadcaster's doc comments
        // -- replaces the single-client "supersede" enforcement this
        // used to need.
        let audio_iq_registry: ClientAudioIqRegistry = Arc::new(Mutex::new(Vec::new()));
        let broadcaster_thread =
            spawn_audio_iq_broadcaster(
                Arc::clone(&audio_iq),
                Arc::clone(&audio_iq_registry),
                Arc::clone(&remote_share),
                Arc::clone(&stop),
            );
        let accept_stop = Arc::clone(&stop);
        let accept_connected = Arc::clone(&connected);
        let accept_local_addrs = Arc::clone(&local_addrs);
        let accept_client_threads = Arc::clone(&client_threads);
        let accept_demod_params = Arc::clone(&demod_params);
        let accept_display = Arc::clone(&display);
        let accept_remote_share = Arc::clone(&remote_share);
        let accept_audio_iq_registry = Arc::clone(&audio_iq_registry);
        let accept_tci_tx_audio = Arc::clone(&tci_tx_audio);
        let accept_tci_tx_gain = Arc::clone(&tci_tx_gain);
        let accept_tci_wants_mic = Arc::clone(&tci_wants_mic);
        let accept_logging = logging.clone();
        let thread = thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        accept_logging.log(&format!("client connected from {peer}"));
                        // See TciServer::local_addrs's own doc comment.
                        let local_addr = stream.local_addr().ok();
                        let conn_local_addrs = Arc::clone(&accept_local_addrs);
                        let freq = Arc::clone(&requested_frequency_hz);
                        let rx_freq = Arc::clone(&rx_frequency_hz);
                        let hw_freq = Arc::clone(&hw_frequency_hz);
                        let rf_offset = Arc::clone(&rx_rf_offset_hz);
                        let conn_vfo_b = Arc::clone(&vfo_b);
                        let rate = Arc::clone(&sample_rate);
                        let params = Arc::clone(&accept_demod_params);
                        let conn_display = Arc::clone(&accept_display);
                        let conn_remote_share = Arc::clone(&accept_remote_share);
                        let conn_audio_iq_registry = Arc::clone(&accept_audio_iq_registry);
                        let tx_audio = Arc::clone(&accept_tci_tx_audio);
                        let tx_gain = Arc::clone(&accept_tci_tx_gain);
                        let wants_mic = Arc::clone(&accept_tci_wants_mic);
                        let conn_mox = Arc::clone(&mox);
                        let conn_tx_frequency_hz = Arc::clone(&tx_frequency_hz);
                        let conn_allow_out_of_band_tx = Arc::clone(&allow_out_of_band_tx);
                        let conn_rit_enabled = Arc::clone(&rit_enabled);
                        let conn_rit_offset_hz = Arc::clone(&rit_offset_hz);
                        let conn_xit_enabled = Arc::clone(&xit_enabled);
                        let conn_xit_offset_hz = Arc::clone(&xit_offset_hz);
                        let conn_stop = Arc::clone(&accept_stop);
                        let conn_connected = Arc::clone(&accept_connected);
                        let conn_logging = accept_logging.clone();
                        let conn_board_name = board_name.clone();
                        let conn_cw_keyer = Arc::clone(&cw_keyer);
                        let handle = thread::spawn(move || {
                            conn_connected.fetch_add(1, Ordering::Relaxed);
                            if let Some(addr) = local_addr {
                                conn_local_addrs.lock().unwrap().push(addr);
                            }
                            handle_client(
                                stream, freq, rx_freq, hw_freq, rf_offset, conn_vfo_b, rate, params, conn_display, conn_remote_share, conn_audio_iq_registry, tx_audio,
                                tx_gain, wants_mic, conn_mox, conn_tx_frequency_hz, conn_allow_out_of_band_tx,
                                conn_rit_enabled, conn_rit_offset_hz, conn_xit_enabled, conn_xit_offset_hz,
                                conn_stop, conn_board_name, conn_cw_keyer, conn_logging,
                            );
                            conn_connected.fetch_sub(1, Ordering::Relaxed);
                            if let Some(addr) = local_addr {
                                let mut addrs = conn_local_addrs.lock().unwrap();
                                if let Some(pos) = addrs.iter().position(|a| *a == addr) {
                                    addrs.remove(pos);
                                }
                            }
                        });
                        let mut threads = accept_client_threads.lock().unwrap();
                        threads.retain(|h| !h.is_finished()); // opportunistic cleanup
                        threads.push(handle);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            demod_params,
            display,
            remote_share,
            audio_iq,
            stop,
            broadcaster_thread: Some(broadcaster_thread),
            connected,
            local_addrs,
            thread: Some(thread),
            client_threads,
        })
    }

    /// Points this server (and every currently-connected client's
    /// handler thread) at a different DemodParams -- see rigctl.rs's
    /// identical set_demod_params for the full explanation (this fixes
    /// the same reported "disconnects on sample rate change" bug for
    /// TCI clients too).
    pub fn set_demod_params(&self, new_demod_params: Arc<Mutex<DemodParams>>) {
        *self.demod_params.lock().unwrap() = new_demod_params;
    }

    /// The display the remote extensions' spectrum stream reads -- see
    /// DisplayCell. Set after start, and again whenever it's rebuilt.
    pub fn set_display(&self, display: Arc<Mutex<crate::spectrum::SpectrumDisplay>>) {
        *self.display.lock().unwrap() = Some(display);
    }

    /// The radio's band buttons, for remote clients -- see remote::RemoteShare.
    pub fn set_bands(&self, bands: Vec<hpsdr_proto::bands::BandInfo>) {
        self.remote_share.set(bands);
    }

    /// A band a remote client has asked for, for main.rs to apply.
    pub fn take_band_request(&self) -> Option<String> {
        self.remote_share.take_request()
    }

    /// hpsdr-remote clients (web or native) connected now.
    pub fn remote_clients(&self) -> usize {
        self.remote_share.clients()
    }

    /// The transmitter as remote clients see it -- see remote::TxInfo.
    pub fn set_tx_info(&self, info: crate::remote::TxInfo) {
        self.remote_share.set_tx(info);
    }

    /// The saved TX profiles, for tx_profiles_ex and tx_profile_ex.
    pub fn set_tx_profiles(&self, profiles: crate::remote::TxProfiles) {
        self.remote_share.set_tx_profiles(profiles);
    }

    /// A TX power setting (W) a remote client has asked for, for main.rs
    /// to apply as its own slider would.
    pub fn take_power_request(&self) -> Option<u32> {
        self.remote_share.take_power_request()
    }

    /// CW text, a stop and a speed TCI clients have asked for (cw_macros
    /// and its kin), for main.rs to apply -- see remote::CwRequests.
    pub fn take_cw(&self) -> crate::remote::CwRequests {
        self.remote_share.take_cw()
    }

    /// Receiver 1 (see Rx2Share): the first extra receiver's shared
    /// settings, audio and S-meter, and its frequencies -- None when
    /// there's no extra receiver. main.rs calls this every frame.
    pub fn set_rx2(&self, rx2: Option<(Rx2Taps, Rx2State)>) {
        *self.remote_share.rx2.rx.lock().unwrap() = rx2;
    }

    /// What clients have asked of receiver 1 since the last call.
    pub fn take_rx2_requests(&self) -> Rx2Requests {
        std::mem::take(&mut *self.remote_share.rx2.requests.lock().unwrap())
    }

    /// Whether a client has changed receiver 0's filter width since the
    /// last call (see RemoteShare::filter_changed).
    pub fn take_filter_changed(&self) -> bool {
        self.remote_share.take_filter_changed()
    }

    /// Tune and Tune Power, as TCI clients have asked (tune, tune_drive).
    pub fn take_control(&self) -> crate::remote::ControlRequests {
        self.remote_share.take_control()
    }

    /// The saved CW messages, shown to hpsdr-remote clients.
    pub fn set_cw_messages(&self, list: &[String]) {
        self.remote_share.set_cw_messages(list);
    }

    /// The keys a paddle plugged into an hpsdr-remote client types.
    pub fn set_paddle_keys(&self, keys: (char, char)) {
        self.remote_share.set_paddle_keys(keys);
    }

    /// Same idea as set_demod_params, for the streaming taps -- a
    /// SpectrumHandle recreated on a sample-rate change (main.rs's
    /// change_sample_rate) hands out entirely new audio_out/iq_out
    /// queues, so any client currently mid-stream needs pointing at
    /// the new ones or its stream would silently go dead.
    pub fn set_audio_iq(
        &self,
        new_audio_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
        new_iq_out: Arc<Mutex<VecDeque<(f32, f32)>>>,
    ) {
        *self.audio_iq.lock().unwrap() = AudioIqTaps { audio: new_audio_out, iq: new_iq_out };
    }

    /// True while at least one client is currently connected. Callers
    /// (the Network settings tab, the status indicator) use this to
    /// tell "listening but idle" apart from "actively in use".
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed) > 0
    }

    /// Distinct local (this machine's) IP addresses currently-connected
    /// clients actually landed on -- see `local_addrs`'s own doc
    /// comment for why this is more useful than the "0.0.0.0" bind
    /// address for a UI showing which interface is actually in use.
    /// Deduplicated (a real report showed several clients from the same
    /// interface, which would otherwise repeat the same IP), sorted for
    /// a stable display order.
    pub fn connected_ips(&self) -> Vec<std::net::IpAddr> {
        let mut ips: Vec<std::net::IpAddr> =
            self.local_addrs.lock().unwrap().iter().map(|a| a.ip()).collect();
        ips.sort();
        ips.dedup();
        ips
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Join client threads too -- see client_threads' doc comment.
        // Each should already be on its way out (its own read timeout
        // means it notices `stop` within ~250ms), this just makes sure
        // stop() doesn't return before that's actually happened.
        let threads: Vec<JoinHandle<()>> = self.client_threads.lock().unwrap().drain(..).collect();
        for t in threads {
            let _ = t.join();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.broadcaster_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for TciServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// ROOT CAUSE FIX: `ws.send(...)` failing with `WouldBlock` used to be
/// treated as fatal (tearing down the whole connection) everywhere it's
/// called below -- confirmed via a real Windows report + the debug-log
/// error text (`Io(Os { code: 10035, kind: WouldBlock, ... })`, WinSock's
/// WSAEWOULDBLOCK) as the actual cause of TCI Remote reconnecting every
/// ~2s on Windows (never on Linux, same build otherwise): the socket's
/// send buffer was only ever momentarily full, not actually broken --
/// this project only sets a READ timeout on the stream (see
/// set_read_timeout above), not a write one, so a send "should" just
/// block until buffer space frees up the way it apparently does on
/// Linux, but Windows evidently doesn't honor that the same way here.
/// A `WouldBlock` send is now just skipped (the caller drops that one
/// chunk/reply and tries again next tick) rather than closing the
/// connection -- fine for audio/IQ streaming samples (a dropped chunk
/// beats added latency from retrying synchronously) and for command
/// replies/TxChrono (both already tolerate occasional loss elsewhere in
/// this file's own logic, e.g. tx_chrono_outstanding's staleness reset).
fn send_is_fatal(result: &tungstenite::Result<()>) -> bool {
    match result {
        Ok(()) => false,
        Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(_) => true,
    }
}

/// Sends one outgoing TCI text message and logs it (">> msg", matching
/// the existing reply-logging convention below) in the same call --
/// used for the initial per-client state push, which previously wasn't
/// logged at all. ROOT CAUSE FIX for a real report: with the push
/// invisible in tci_log.txt, there was no way to confirm from the log
/// alone whether a fix to that push (e.g. ready/start's trailing-
/// semicolon fix) had actually taken effect on a given build, as
/// opposed to the log simply predating a rebuild.
fn send_logged(ws: &mut tungstenite::WebSocket<TcpStream>, logging: &DebugLog, msg: String) {
    logging.log(&format!(">> {msg}"));
    let _ = ws.send(Message::Text(msg.into()));
}

fn handle_client(
    stream: TcpStream,
    requested_frequency_hz: Arc<AtomicU64>,
    rx_frequency_hz: Arc<AtomicU64>,
    hw_frequency_hz: Arc<AtomicU32>,
    rx_rf_offset_hz: Arc<AtomicI64>,
    vfo_b: Arc<crate::radio::VfoBShared>,
    sample_rate: Arc<AtomicU32>,
    demod_params: DemodParamsCell,
    display: DisplayCell,
    remote_share: Arc<crate::remote::RemoteShare>,
    // See ClientAudioIqSink's doc comment -- this client registers its
    // own sink into the registry below rather than draining a queue
    // shared with every other connected client.
    audio_iq_registry: ClientAudioIqRegistry,
    tci_tx_audio: Arc<Mutex<VecDeque<f32>>>,
    tci_tx_gain: Arc<Mutex<f32>>,
    tci_wants_mic: Arc<AtomicBool>,
    mox: Arc<AtomicBool>,
    // See main.rs's tx_frequency_allowed doc comment -- real request, a
    // safety default against accidentally transmitting outside the ham
    // bands, checked before "trx" is honored to key ON. Distinct from
    // hw_frequency_hz above (the real parked hardware LO) -- this is
    // RadioSession::tx_frequency_hz, the CTUN/Split/XIT-aware value that
    // actually reflects what frequency a transmission would go out on.
    tx_frequency_hz: Arc<AtomicU32>,
    allow_out_of_band_tx: Arc<AtomicBool>,
    rit_enabled: Arc<AtomicBool>,
    rit_offset_hz: Arc<AtomicI32>,
    xit_enabled: Arc<AtomicBool>,
    xit_offset_hz: Arc<AtomicI32>,
    stop: Arc<AtomicBool>,
    // Real detected board (e.g. "Orion2"), for the initial state push's
    // device: field -- see that field's own doc comment for why this
    // shouldn't just be this project's own name.
    board_name: String,
    cw_keyer: Arc<crate::radio::CwKeyerAtomics>,
    logging: DebugLog,
) {
    let _ = stream.set_nodelay(true);
    // BUG FIX: same underlying Windows socket-mode quirk as
    // send_is_fatal's own doc comment above (that one confirmed via
    // WSAEWOULDBLOCK/error 10035 on writes), showing up here on the
    // read side instead, at a point that fix didn't reach. The listener
    // this stream came from is non-blocking (TciServer::start's
    // listener.set_nonblocking(true), needed for its own accept-loop
    // poll), and on Windows a socket returned by accept() on a
    // non-blocking listener inherits that non-blocking state too --
    // unlike Linux/macOS, where an accepted socket is always a fresh,
    // independent descriptor that defaults to blocking regardless of
    // the listener's own mode. Without this, tungstenite::accept()'s
    // single blocking-style read below could run before the client's
    // handshake bytes had actually arrived, see 0 bytes available, and
    // (unlike send_is_fatal's handling, there's no WouldBlock-tolerant
    // retry here -- tungstenite's own accept() treats it as the client
    // closing the connection) report "WebSocket protocol error:
    // handshake not finished" and give up immediately, instead of
    // actually waiting for the handshake to arrive. Confirmed via a
    // real report + packet capture on Windows: a client's connection
    // got an unsolicited FIN from this server ~65ms after connecting,
    // with zero bytes exchanged either direction, then sent its real
    // handshake ~700ms later onto an already-closed connection.
    let _ = stream.set_nonblocking(false);

    // Through the web server with no password: listen and tune only --
    // see crate::web_server::RECEIVE_ONLY_HEADER.
    let mut web_receive_only = false;
    let mut ws = match tungstenite::accept_hdr(
        stream,
        |request: &tungstenite::handshake::server::Request, response: tungstenite::handshake::server::Response| {
            web_receive_only = request.headers().contains_key(crate::web_server::RECEIVE_ONLY_HEADER);
            Ok(response)
        },
    ) {
        Ok(ws) => ws,
        Err(e) => {
            logging.log(&format!("websocket handshake failed: {e}"));
            return;
        }
    };

    // Poll frequently enough for real-time audio/IQ streaming to not
    // feel laggy (previously 250ms, fine for control-only but far too
    // coarse once this loop is also responsible for pushing streaming
    // data at roughly this same cadence -- see the streaming sends
    // below). Still just a read timeout, not a hard latency guarantee.
    //
    // LOWERED from 20ms to 5ms -- see spawn_audio_iq_broadcaster's doc
    // comment for the real report this addresses. Every other timing
    // decision in this loop (TxChrono's buffer-target control loop,
    // the 1s vfo/dds/modulation/trx heartbeat) is driven by wall-clock
    // Instant::elapsed() checks, not by counting iterations of this
    // loop, so running it more often only makes those checks more
    // responsive -- it doesn't change what they converge to.
    if let Err(e) = ws.get_ref().set_read_timeout(Some(Duration::from_millis(5))) {
        eprintln!("tci: failed to set read timeout: {e}");
    }

    // This client's own private audio/IQ sink -- see ClientAudioIqSink's
    // doc comment. Starts empty by construction, so unlike the old
    // shared-queue design there's no "burst of stale pre-connect audio
    // on the very first drain" concern to work around here: nothing
    // gets pushed into this sink until spawn_audio_iq_broadcaster's next
    // tick, after this client is already registered. Kept alive as a
    // local variable for this whole function -- the registry below only
    // holds a Weak reference, so this Arc is what keeps the sink (and
    // this client's registration) alive for as long as this thread runs.
    let sink = Arc::new(ClientAudioIqSink {
        audio: Mutex::new(VecDeque::new()),
        iq: Mutex::new(VecDeque::new()),
        audio2: Mutex::new(VecDeque::new()),
        iq2: Mutex::new(VecDeque::new()),
    });
    audio_iq_registry.lock().unwrap().push(Arc::downgrade(&sink));

    // Best-effort initial state push -- see module-level note.
    //
    // REORDERED to match a real Thetis TCI session log's actual
    // sequence closely, not just its content -- a prior pass (see the
    // BUG FIX comments retained below on the individual fields that
    // pass added) matched Thetis's full field list but kept this
    // project's own original ordering (protocol/device first, ready;/
    // start; near the end), and a client ("TCI Remote Compactor", a
    // bandwidth-compacting relay, not TCI Remote itself) still kept
    // reconnecting every 1-3s even with every field present -- ruling
    // out "missing content" as the cause. Thetis's own reference
    // sequence sends tx_profile_ex/tx_profiles_ex FIRST, ready;/start;
    // (that order, not start;/ready;) right after the client's own
    // ready/start, and protocol:/device: LAST -- the opposite of what
    // this project was doing. device: specifically was never actually
    // sent at all despite an earlier comment here claiming it was
    // "added alongside" protocol -- confirmed missing by grep, not just
    // reasoning; Thetis's reference explicitly includes it.
    //
    // The start;/ready; ORDER swap is the one change here with a small
    // known regression risk: the original start;-then-ready; order was
    // copied from rustyHPSDR while fixing a real WSJT-X report ("TCI
    // SDR is not switched on"), but that report was about start;
    // missing entirely, not about its position relative to ready; --
    // there's no independent confirmation the order itself mattered to
    // WSJT-X, so matching Thetis (whose protocol identity this project
    // already claims via PROTOCOL_MESSAGE) is the more consistent
    // choice if this needs to be picked one way.
    let freq = rx_frequency_hz.load(Ordering::Relaxed);
    // See hw_frequency_hz's doc comment: dds is the real parked LO the
    // raw IQ tap is actually centered on, and if_offset (the `if`
    // message) is the gap between that and the CTUN'd `freq`/vfo above
    // -- 0 whenever CTUN is off, since the two are then equal.
    let dds_freq = (hw_frequency_hz.load(Ordering::Relaxed) as i64 + rx_rf_offset_hz.load(Ordering::Relaxed)).max(0);
    let if_offset = freq as i64 - dds_freq;
    let params = *demod_params.lock().unwrap().clone().lock().unwrap();
    let mode = params.mode;
    let (pb_low, pb_high) = params.passband();
    let nb_on = params.noise_blanker != NoiseBlanker::Off;
    let nr_on = params.noise_reduction != NoiseReduction::Off;

    // CORRECTED per a real packet capture of actual Thetis wire traffic
    // the user provided (tci-idle-thetis.pcapng, an idle ExpertSDR3/
    // Thetis session), which directly contradicts a written protocol
    // reference (pure-editions.com/on7off's TCI Protocol Reference) an
    // earlier pass here trusted instead: that reference claims `ready`/
    // `start` are bare tokens with no trailing semicolon, but the actual
    // bytes on the wire from Thetis -- confirmed by exact WebSocket
    // frame length (8 bytes = 2-byte frame header + 6-byte payload
    // "start;"/"ready;", not "start"/"ready") -- are semicolon-
    // terminated after all, sent as **start; then ready;** (not
    // ready;/start; as an earlier pass here also had it), with
    // tx_profile_ex/tx_profiles_ex following AFTER ready, not before
    // it. A hard packet capture of the real reference implementation
    // outweighs a written doc here. This also vindicates this project's
    // OWN original start;-then-ready; order (copied from rustyHPSDR),
    // which a much earlier pass swapped away from based on an
    // unconfirmed belief about Thetis's own order.
    send_logged(&mut ws, &logging, "start;".into());
    send_logged(&mut ws, &logging, "ready;".into());
    // Settings -> TX -> TX Profile's (see tx_profile_state).
    for (_, msg) in tx_profile_state(&remote_share) {
        send_logged(&mut ws, &logging, msg.into());
    }
    send_logged(&mut ws, &logging, tx_filter_message(&remote_share.tx()).into());

    // TX_ENABLE (spec section 4.3): "informs clients that TX is
    // enabled... sent to the client when connected... in case
    // transmitter permission was changed" -- i.e. tells the client
    // whether it's allowed to transmit at all. AUDIO_SAMPLERATE/
    // IQ_SAMPLERATE and the four audio-stream parameters are, per spec,
    // normally client-to-server -- but Thetis proactively announces its
    // own values for them at connect too (sensible defaults a client
    // can still override), and a client that reads these rather than
    // assuming its own defaults would otherwise silently disagree with
    // this project's real values. AUDIO_STREAM_SAMPLES tracks
    // TCI_TX_AUDIO_CHUNK (this project's own real per-reply request
    // size -- see that constant's doc comment for the full back-and-
    // forth on what value actually belongs here).
    send_logged(&mut ws, &logging, format!("mon_volume:{:.1};", monitor_volume_db(&remote_share.tx())).into());
    send_logged(&mut ws, &logging, format!("mon_enable:{};", remote_share.tx().monitor).into());
    send_logged(&mut ws, &logging, format!("cw_keyer_speed:{};", remote_share.tx().cw_speed_wpm).into());
    send_logged(&mut ws, &logging, format!("tune:0,{};", remote_share.tx().tune).into());
    send_logged(&mut ws, &logging, format!("rx_mute:0,{};", params.muted).into());
    send_logged(&mut ws, &logging, format!("mute:{};", params.muted).into());
    send_logged(&mut ws, &logging, "tx_stream_audio_buffering:50;".into());
    send_logged(&mut ws, &logging, format!("audio_stream_samples:{TCI_TX_AUDIO_CHUNK};").into());
    send_logged(&mut ws, &logging, "audio_stream_channels:2;".into());
    send_logged(&mut ws, &logging, "audio_stream_sample_type:float32;".into());
    send_logged(&mut ws, &logging, format!("audio_samplerate:{TCI_AUDIO_SAMPLE_RATE};").into());
    send_logged(&mut ws, &logging, format!("iq_samplerate:{};", sample_rate.load(Ordering::Relaxed)).into());
    send_logged(&mut ws, &logging, "iq_stop:0;".into());
    send_logged(&mut ws, &logging, format!("trx:0,{};", mox.load(Ordering::Relaxed)).into());
    // Real values now (they used to be fixed): kept up to date after
    // this by the live notifications -- see live_state.
    let tx_info = remote_share.tx();
    send_logged(&mut ws, &logging, format!("tune_drive:0,{};", tx_info.tune_power_percent).into());
    send_logged(&mut ws, &logging, format!("drive:0,{};", drive_percent(&tx_info)).into());
    send_logged(&mut ws, &logging, "rx_channel_enable:0,0,true;".into());
    send_logged(&mut ws, &logging, format!("tx_enable:0,{};", !web_receive_only).into());
    send_logged(&mut ws, &logging, format!("split_enable:0,{};", tx_info.split).into());
    // No real value to report for features this project doesn't
    // implement at all (CW keyer, squelch, calibration,
    // preamp/step attenuator) -- a safe/neutral static default (matching
    // Thetis's own example values where they're clearly just
    // "off"/"none") still beats the client getting no reply at all to a
    // field it expects.
    send_logged(&mut ws, &logging, format!("sql_level:0,{};", squelch_to_tci_db(params.squelch_level)).into());
    send_logged(&mut ws, &logging, format!("sql_enable:0,{};", params.squelch_enabled).into());
    for (_, msg) in vfo_lock_state(&remote_share.tx()) {
        send_logged(&mut ws, &logging, msg.into());
    }
    // Powered off: the handshake's start; is followed by stop;, as Thetis
    // sends its Power in the initial state (sendStartStop).
    if remote_share.tx().power_off {
        send_logged(&mut ws, &logging, "stop;".into());
    }
    // Real values below where this project actually tracks the
    // underlying state (RIT/XIT, CTUN, AGC mode, noise blanker/
    // reduction, audio gain, filter passband, frequency/mode/dds).
    // Channel 0 only, matching this project's own trx_count:1/
    // channels_count:1 self-declaration below.
    send_logged(&mut ws, &logging, format!("xit_offset:0,{};", xit_offset_hz.load(Ordering::Relaxed)).into());
    send_logged(&mut ws, &logging, format!("rit_offset:0,{};", rit_offset_hz.load(Ordering::Relaxed)).into());
    send_logged(&mut ws, &logging, format!("xit_enable:0,{};", xit_enabled.load(Ordering::Relaxed)).into());
    send_logged(&mut ws, &logging, format!("rit_enable:0,{};", rit_enabled.load(Ordering::Relaxed)).into());
    send_logged(&mut ws, &logging, format!("rx_ctun_ex:0,{};", params.ctun).into());
    send_logged(&mut ws, &logging, "fm_deviation_ex:0,5000;".into());
    send_logged(&mut ws, &logging, "agc_auto_ex:0,false;".into());
    send_logged(&mut ws, &logging, format!("agc_mode:0,{};", agc_to_tci(params.agc)).into());
    send_logged(&mut ws, &logging, "rx_preamp_att_ex:0,0;".into());
    for (_, msg) in rx_att_state(&remote_share.tx()) {
        send_logged(&mut ws, &logging, msg.into());
    }
    send_logged(&mut ws, &logging, format!("rx_balance:0,0,{:.2};", pan_to_balance(params.audio_pan)).into());
    send_logged(&mut ws, &logging, format!("rx_volume:0,0,{:.2};", gain_to_tci_db(params.gain)).into());
    send_logged(&mut ws, &logging, format!("volume:{:.1};", gain_to_tci_db(params.gain).clamp(-60.0, 0.0)).into());
    send_logged(&mut ws, &logging, format!("agc_gain:0,{};", params.agc_top_db.round() as i64).into());
    send_logged(&mut ws, &logging, format!("agc_auto_ex:0,{};", params.agc_auto).into());
    send_logged(&mut ws, &logging, format!("rx_nf_enable:0,{};", crate::spectrum::tnf()).into());
    send_logged(&mut ws, &logging, format!("rx_apf_enable:0,{};", params.apf).into());
    send_logged(&mut ws, &logging, format!("rx_anf_enable:0,{};", params.anf).into());
    send_logged(&mut ws, &logging, format!("rx_bin_enable:0,{};", params.binaural).into());
    // ROOT CAUSE FIX: stage was hardcoded to 0 here regardless of which
    // NB/NR stage was actually active -- harmless as long as it stayed
    // Off, but a real report of TCI Remote showing the wrong NB/NR
    // button highlighted right after connecting (when a non-Off stage
    // was already active from a previous session) traced back to this:
    // see rx_nb_enable_ex/rx_nr_enable_ex's own doc comments for why
    // stage must be 1-indexed to match what's parsed on the way in.
    let nb_stage = if params.noise_blanker == NoiseBlanker::Nb2 { 2 } else { 1 };
    let nr_stage = match params.noise_reduction {
        NoiseReduction::Nr2 => 2,
        NoiseReduction::Nr3 => 3,
        _ => 1,
    };
    send_logged(&mut ws, &logging, format!("rx_nb_enable_ex:0,{nb_on},{nb_stage};").into());
    send_logged(&mut ws, &logging, format!("rx_nb_enable:0,{nb_on};").into());
    send_logged(
        &mut ws,
        &logging,
        format!("rx_nb2_enable:0,{};", params.noise_blanker == NoiseBlanker::Nb2).into(),
    );
    send_logged(&mut ws, &logging, format!("rx_nr_enable_ex:0,{nr_on},{nr_stage};").into());
    send_logged(&mut ws, &logging, format!("rx_nr_enable:0,{nr_on};").into());
    send_logged(&mut ws, &logging, "rx_enable:0,true;".into());
    // Receiver 1 itself, and its state, follow in the live notifications.
    send_logged(&mut ws, &logging, format!("rx_filter_band:0,{},{};", pb_low.round() as i64, pb_high.round() as i64).into());
    send_logged(&mut ws, &logging, format!("modulation:0,{};", mode_to_tci(mode)).into());
    for (_, msg) in tx_frequency_state(
        &rx_frequency_hz,
        &vfo_b,
        &xit_enabled,
        &xit_offset_hz,
        &remote_share,
    ) {
        send_logged(&mut ws, &logging, msg);
    }
    send_logged(&mut ws, &logging, format!("vfo:0,0,{freq};").into());
    send_logged(&mut ws, &logging, format!("if:0,0,{if_offset};").into());
    send_logged(&mut ws, &logging, format!("dds:0,{dds_freq};").into());
    let vfo_b_freq = vfo_b.frequency_hz.load(Ordering::Relaxed);
    if vfo_b_freq != 0 {
        send_logged(&mut ws, &logging, format!("vfo:0,1,{vfo_b_freq};").into());
        send_logged(&mut ws, &logging, format!("if:0,1,{};", vfo_b_freq as i64 - dds_freq).into());
    }
    // MODULATIONS_LIST uses the canonical spellings tci_to_mode below
    // actually keys on, not its aliases (CWR/PKTUSB/PKTLSB/WFM).
    // IF_LIMITS/VFO_LIMITS: VFO_LIMITS mirrors rigctl.rs's own
    // permissive 0Hz-4GHz range (see its dump_state's doc comment)
    // rather than modeling exact hardware limits -- no single value is
    // right for every supported board/filter combination, and a
    // wide-open range never incorrectly rejects a client's request.
    // RECEIVE_ONLY: true for receive-only hardware (board_name is the
    // Boards variant's name), so a client doesn't offer to transmit;
    // false otherwise (Settings -> TX gates actual PTT, not the
    // protocol handshake).
    // TRX_COUNT/CHANNEL_COUNT:1 -- TCI (unlike rigctl) has no second-
    // VFO/extra-receiver concept implemented here; see this file's
    // module note on trx always being 0.
    send_logged(&mut ws, &logging, "modulations_list:LSB,USB,DSB,CWL,CWU,AM,NFM,DIGU,DIGL,SAM;".into());
    send_logged(&mut ws, &logging, "if_limits:-96000,96000;".into());
    send_logged(&mut ws, &logging, "vfo_limits:0,4000000000;".into());
    // FIELD NAME FIX: was "channel_count" (singular) -- confirmed wrong
    // against the same authoritative reference as the ready/start fix
    // above; the real field is "channels_count" (plural). Harmless
    // either way for TCI Remote specifically (this field is "accepted,
    // discarded" per that reference), but worth being correct for other
    // TCI clients. Value bumped to 2 to match this project's own
    // audio_stream_channels:2 declaration just above (RX audio frames
    // are always stereo here, mono duplicated to both channels).
    send_logged(&mut ws, &logging, "channels_count:2;".into());
    // Two, as Thetis: receiver 1 is the first extra receiver, when there
    // is one (rx_enable:1 says) -- see Rx2Share.
    send_logged(&mut ws, &logging, "trx_count:2;".into());
    let receive_only = matches!(board_name.as_str(), "Rx888" | "RtlSdr" | "MsiSdr");
    send_logged(&mut ws, &logging, format!("receive_only:{};", receive_only || web_receive_only).into());
    // DEVICE identifies the actual radio hardware (e.g. Thetis reports
    // "ANAN8000D" for its connected board) -- a real report/correction:
    // this used to send this project's own name ("hpsdr-rs") here
    // instead, which isn't what the field is for. board_name is
    // whatever discovery.rs's own Boards enum detected (e.g. "Orion2"),
    // not a specific commercial model name -- this project has no way
    // to know a radio's marketing/model name (e.g. "ANAN8000D" vs the
    // underlying "Orion2" board it's built around), only the board type
    // reported over the wire.
    send_logged(&mut ws, &logging, format!("device:{board_name};").into());
    send_logged(&mut ws, &logging, PROTOCOL_MESSAGE.into());
    // Which program this really is, and its version: protocol: has to say
    // ExpertSDR3 for clients that expect it, so a client that wants to
    // tell hpsdr-rs apart (ThetisLink asked) looks here.
    send_logged(&mut ws, &logging, APP_MESSAGE.into());

    // Per-client streaming state -- audio defaults to ON (see below),
    // IQ defaults to OFF, only enabled by an explicit iq_start. This
    // asymmetry matches rustyHPSDR's own TCI server (confirmed working
    // against TCI Remote): it streams audio to any connected client
    // unconditionally, with no audio_start/audio_stop gate at all, and
    // only gates iq_start/iq_stop. audio_start/audio_stop are still
    // handled below (see handle_command) in case a client does send
    // them -- harmless either way, and keeps this spec-compliant for
    // any other TCI client that relies on that gate.
    let mut audio_streaming = true;
    // Samples per audio message, both ways -- MAX_AUDIO_SAMPLES_PER_MESSAGE
    // unless the client asks otherwise (audio_stream_samples).
    let mut audio_samples = MAX_AUDIO_SAMPLES_PER_MESSAGE;
    // hpsdr-rs's remote extensions, if this client asks for them -- see
    // remote.rs and docs/remote-protocol.md.
    let mut remote = crate::remote::RemoteStreams::default();
    remote.receive_only = web_receive_only;
    if web_receive_only {
        logging.log("receive only: through the web server, which has no password");
    }
    // Counts this client as a remote client once it says hpsdr_hello, until
    // it goes -- see remote::ClientCount.
    let mut remote_count: Option<crate::remote::ClientCount> = None;
    // The transmitter, for a remote client's hpsdr_mox and TX audio --
    // the same state trx and TxAudioStream below use.
    let tx_link = crate::remote::TxLink {
        mox: &mox,
        tx_frequency_hz: &tx_frequency_hz,
        allow_out_of_band: &allow_out_of_band_tx,
        wants_mic: &tci_wants_mic,
        audio: &tci_tx_audio,
        cw: &cw_keyer,
    };
    let mut iq_streaming = false;
    // ROOT CAUSE INVESTIGATION continued: a real Windows report's
    // connections never logged a read error either (see "connection
    // error, closing" above) -- consistent with a connection just going
    // quiet (no read error, no data) until the client gives up and opens
    // a new one. Confirmed via a later report + tci_log.txt timestamps:
    // this project's own single-client "supersede" enforcement (since
    // removed -- see ClientAudioIqSink's doc comment) was then killing
    // that new connection's *predecessor* within milliseconds, even
    // when the predecessor was perfectly healthy and already streaming
    // -- multiple clients are now allowed to coexist instead. These
    // one-shot markers still narrow down WHERE a stream first starts
    // flowing, which remains useful for diagnosing anything similar in
    // the future: logged the first time each stream actually sends real
    // data, so comparing against "iq_start"/"audio_start" timestamps
    // already logged shows whether data flows at all before a given
    // reconnect, or never starts flowing in the first place (which
    // would point at the RX pipeline itself, not networking).
    let mut audio_first_sent = false;
    let mut iq_first_sent = false;
    // ROOT CAUSE FIX for a real report (WSJT-X RX audio "fuzzy"
    // specifically over a Protocol 1 radio, never Protocol 2, on the
    // SAME server code -- confirmed via a real Wireshark capture: the
    // actual decoded audio content was clean when played back as a
    // WAV file and re-fed into WSJT-X directly, ruling out any content
    // corruption, but RxAudioStream message inter-arrival times showed
    // real jitter, 36-56ms around a 42.67ms mean for 2048-sample/48kHz
    // chunks, versus none of this loop's several independent 5ms-poll
    // stages (spectrum.rs's own run() loop, spawn_audio_iq_broadcaster,
    // and this loop's own read-timeout tick) doing anything to smooth
    // that out -- each sends/forwards a chunk the INSTANT it's ready,
    // so whatever jitter P1's own delivery has (plausibly more than
    // P2's, given the very different wire structure) propagates
    // straight through to the network. A real-time client turning
    // network arrivals directly into audio (unlike a WAV file played
    // back on a steady local clock) is exposed to that jitter as
    // audible glitching. Fixed with absolute-deadline pacing on the
    // SEND side (same pattern already used for P1/P2 TX packet pacing
    // -- see radio.rs's sender_loop/p2_tx_iq_loop) -- next_audio_send
    // advances by exactly one chunk's worth of wall-clock time
    // regardless of small timing variance in when the queue actually
    // has data ready, so the OUTGOING cadence stays metronomic even if
    // the underlying production isn't. Falls behind gracefully (resyncs
    // to now, matching the same fallback those references use) if the
    // queue can't keep up rather than bursting to catch up.
    // (Worked out at each send, from the client's own block size --
    // audio_samples.)
    let mut next_audio_send = Instant::now();
    let mut audio_trim = BacklogTrim::new();
    // BUG FIX: a bad (garbage-value) pair used to be dropped outright
    // (`continue`, pushing nothing), which shortens tci_tx_audio's
    // effective timeline by one sample every time it fires -- confirmed
    // via real-hardware log analysis to happen at a real, sometimes
    // substantial rate (up to ~7% of pairs in one capture), not the
    // rare edge case it was assumed to be. A real timing discontinuity
    // repeated at that rate throughout a whole transmission is a
    // plausible source of real spectral splatter (phase/timing glitches
    // produce FM-like sidebands), and only affects TCI-sourced TX audio
    // -- mic/PipeWire audio never touches this path, matching a real
    // report of splatter/no-decode specific to TCI.
    //
    // BUG FIX (round 2): holding the last known-good sample flat for
    // the whole bad stretch (the first attempt at this) fixed the
    // timeline-shortening problem but introduced a new, worse one --
    // confirmed via the message-boundary-jump diagnostic below: it
    // produced a real, CONSTANT ~1.14 amplitude jump (in a +-1.0-range
    // signal, over half the full dynamic range) every time real data
    // resumed after a held stretch, repeating on nearly every single
    // second of a real capture. That's a much more direct, plausible
    // cause of the splatter being chased than anything upstream of
    // this. Fixed properly now: bad pairs are held back (not pushed
    // yet) until the next good sample arrives, then the whole gap is
    // linearly interpolated from the last confirmed-good sample to
    // that new one and pushed as a smooth ramp -- no flat spot, no
    // jump. pending_bad_count is capped (see PENDING_BAD_LIMIT) so a
    // long run of consecutive bad messages can't grow this unboundedly
    // or add unbounded latency; past that point it falls back to the
    // old hold behavior for the excess, same as before this fix.
    let mut last_confirmed_good: f32 = 0.0;
    let mut pending_bad_count: usize = 0;
    // See the periodic vfo/modulation/trx heartbeat below.
    let mut last_status_broadcast = Instant::now();
    // Live notifications (see live_state): what this client was last
    // told of each, starting from what the connect handshake just sent;
    // and when it last sent a command itself, by name, to hold back
    // reports of what it's still changing (see LIVE_HOLD).
    let mut live_sent: HashMap<String, String> = live_state(
        &rx_frequency_hz,
        &hw_frequency_hz,
        &rx_rf_offset_hz,
        &vfo_b,
        &demod_params.lock().unwrap().clone().lock().unwrap(),
        &mox,
        &rit_enabled,
        &rit_offset_hz,
        &xit_enabled,
        &xit_offset_hz,
        &remote_share,
    )
    .into_iter()
    .collect();
    let mut live_held: HashMap<String, Instant> = HashMap::new();
    // rx_sensors_enable / tx_sensors_enable -- see Sensors.
    let mut sensors = Sensors::default();
    // Receiver 1's audio (audio_start:1) -- see Rx2Share. Off until asked
    // for, unlike receiver 0's (see audio_streaming).
    let mut audio2_streaming = false;
    let mut next_audio2_send = Instant::now();
    let mut audio2_trim = BacklogTrim::new();
    // Receiver 1's IQ (iq_start:1), off until asked for, as receiver 0's.
    let mut iq2_streaming = false;
    // BUG FIX (round 2 -- replaced fixed-interval pacing entirely):
    // TxChrono used to be sent one-at-a-time, real-time paced (one
    // request roughly every TCI_TX_AUDIO_CHUNK/TCI_AUDIO_SAMPLE_RATE),
    // with a low-water-mark catch-up for the ~12.5% of replies WSJT-X's
    // own ring-buffer bug corrupts. That fixed the original runaway-
    // request bug (see git history: sending unconditionally once per
    // loop iteration let ws.read() returning instantly for a waiting
    // reply spin this loop at ~80,000 msgs/sec, fast-forwarding WSJT-X's
    // internal tone generator through an entire transmission in 1-2
    // real seconds) but kept tci_tx_audio perpetually thin -- never more
    // than about one chunk ahead of real-time consumption. Splatter
    // persisted regardless of every audio-CONTENT fix tried (gain,
    // clamping, interpolating around bad messages, matching every TCI
    // handshake announcement Thetis sends) until directly comparing
    // this project's pacing against Thetis's own (cmaster.cs's TCI TX
    // buffering logic, confirmed via source): Thetis targets a genuine
    // ~100ms PRE-BUFFERED queue (TX_STREAM_AUDIO_BUFFERING's default
    // 50ms + its own hardcoded TCI_TX_EXTRA_BUFFER_MS=50), keeping up to
    // TCI_TX_MAX_OUTSTANDING=64 TxChrono requests pipelined (sent before
    // their replies arrive) rather than one in flight at a time --
    // fundamentally a buffer-target control loop, not a real-time
    // one-for-one pull. tx_chrono_outstanding/TX_CHRONO_MAX_OUTSTANDING/
    // TX_CHRONO_TARGET_BUFFER_SAMPLES below mirror that: each tick,
    // enough requests are sent to bring (queued + outstanding*chunk) up
    // to the target, self-limiting once the buffer is full (steady
    // state sends nothing) and self-correcting as real consumption
    // drains it -- not the same failure mode as the original unbounded
    // flood, which had no target and no cap at all. Decremented back
    // down in the TxAudioStream handler below as real replies actually
    // arrive (matching Thetis's own dequeue-and-decrement).
    let mut tx_chrono_outstanding: u32 = 0;
    let mut last_tx_chrono_activity = Instant::now();
    let mut mox_was_active = false;

    while !stop.load(Ordering::Relaxed) {
        match ws.read() {
            Ok(Message::Text(text)) => {
                for cmd in text.split(';') {
                    let cmd = cmd.trim();
                    if cmd.is_empty() {
                        continue;
                    }
                    logging.log(&format!("<< {cmd};"));
                    let name = cmd.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
                    if web_receive_only && transmits(cmd) {
                        logging.log("refused: receive only");
                        continue;
                    }
                    for family in live_families(&name) {
                        live_held.insert(family.to_string(), Instant::now());
                    }
                    if sensors.command(cmd) {
                        continue;
                    }
                    // A setting a client changes is reported back once
                    // LIVE_HOLD is over, as it then is -- confirming what it
                    // asked for, or telling it the radio didn't take it.
                    let families = live_families(&name);
                    live_sent.retain(|key, _| !families.contains(&key.split(':').next().unwrap_or("")));
                    // Receiver 1's own commands -- see Rx2Share.
                    if let Some(reply) = rx2_command(cmd, &name, &remote_share, &mut audio2_streaming, &mut iq2_streaming, &sink) {
                        if let Some(reply) = reply {
                            logging.log(&format!(">> {reply}"));
                            if send_is_fatal(&ws.send(Message::Text(reply.into()))) {
                                return;
                            }
                        }
                        continue;
                    }
                    let control = {
                        let params = demod_params.lock().unwrap().clone();
                        control_command(cmd, &remote_share, &params)
                    };
                    if let Some(reply) = control {
                        if let Some(reply) = reply {
                            logging.log(&format!(">> {reply}"));
                            if send_is_fatal(&ws.send(Message::Text(reply.into()))) {
                                return;
                            }
                        }
                        continue;
                    }
                    if cmd.to_ascii_lowercase().starts_with("hpsdr_") {
                        let current_params = demod_params.lock().unwrap().clone();
                        for c in hpsdr_proto::tci::parse(cmd) {
                            if let Some(reply) = remote.handle(&c, &current_params, &remote_share, &tx_link) {
                                logging.log(&format!(">> {reply}"));
                                let result = ws.send(Message::Text(reply.into()));
                                if send_is_fatal(&result) {
                                    return;
                                }
                            }
                        }
                        // It takes the extensions' compressed audio
                        // instead of TCI's float stream.
                        if remote.hello {
                            audio_streaming = false;
                            if remote_count.is_none() {
                                remote_count = Some(crate::remote::ClientCount::new(Arc::clone(&remote_share)));
                            }
                        }
                        continue;
                    }
                    // TCI's CW text commands (cw_macros, cw_macros_stop,
                    // cw_macros_speed) -- see remote::RemoteStreams::cw_command.
                    let lower = cmd.to_ascii_lowercase();
                    if lower.starts_with("cw_macros") || lower.starts_with("keyer:") {
                        let mode = demod_params.lock().unwrap().lock().unwrap().mode;
                        for c in hpsdr_proto::tci::parse(cmd) {
                            let reply = if c.name == hpsdr_proto::cw::KEYER {
                                remote.keyer(&c, mode, &remote_share, &tx_link)
                            } else {
                                remote.cw_command(&c, mode, &remote_share, &tx_link)
                            };
                            if let Some(reply) = reply {
                                logging.log(&format!(">> {reply}"));
                                let result = ws.send(Message::Text(reply.into()));
                                if send_is_fatal(&result) {
                                    return;
                                }
                            }
                        }
                        continue;
                    }
                    // Resolved fresh on every command (not once per
                    // connection) so a sample-rate change mid-session --
                    // see set_demod_params -- takes effect immediately
                    // for already-connected clients too, not just new
                    // ones.
                    let current_params = demod_params.lock().unwrap().clone();
                    if let Some(response) = handle_command(
                        cmd,
                        &requested_frequency_hz,
                        &rx_frequency_hz,
                        &vfo_b,
                        &current_params,
                        &mox,
                        &tx_frequency_hz,
                        &allow_out_of_band_tx,
                        &rit_enabled,
                        &rit_offset_hz,
                        &xit_enabled,
                        &xit_offset_hz,
                        &tci_wants_mic,
                        &mut audio_streaming,
                        &mut audio_samples,
                        &mut iq_streaming,
                        &sink,
                    ) {
                        logging.log(&format!(">> {response}"));
                        let result = ws.send(Message::Text(response.into()));
                        if send_is_fatal(&result) {
                            logging.log(&format!("reply send failed, closing: {:?}", result.unwrap_err()));
                            return;
                        }
                    }
                }
            }
            Ok(Message::Close(_)) => {
                logging.log("client closed the connection");
                break;
            }
            // Receive only: no TX audio either.
            Ok(Message::Binary(_)) if web_receive_only => {}
            // A remote client's TX audio: its own ADPCM blocks (remote.rs).
            Ok(Message::Binary(data)) if remote.hello => remote.tx_audio(&data, &tx_link),
            Ok(Message::Binary(data)) => {
                // A client sending TX audio -- see decode_binary_message's
                // doc comment for the confidence caveat on this whole
                // exchange (no confirmed-working reference for the
                // server side of it, unlike RX audio/IQ above).
                if let Some((msg_type, samples)) = decode_binary_message(&data) {
                    if msg_type == BinaryMessageType::TxAudioStream as u32 {
                        // One reply consumes one outstanding TxChrono
                        // request -- see tx_chrono_outstanding's doc
                        // comment above. Matches Thetis's own
                        // dequeue-and-decrement (cmaster.cs).
                        tx_chrono_outstanding = tx_chrono_outstanding.saturating_sub(1);
                        last_tx_chrono_activity = Instant::now();
                        // Stereo -> mono: take the LEFT channel only, NOT
                        // an L/R average -- matches deskHPSDR's own real,
                        // working TCI server (`~/github/deskhpsdr/src/
                        // tci_audio.c`, `tci_audio_handle_tx_frame`:
                        // `samples[i] = left;`, right discarded entirely).
                        //
                        // A real report of WSJT-X Tune showing a clean
                        // single tone via rigctl+PipeWire but TWO closely-
                        // spaced tones via TCI first looked like an L/R
                        // averaging artifact (this change was made on that
                        // theory), but a temporary diagnostic that logged
                        // raw stereo pairs during a real transmission
                        // found L and R bit-identical throughout -- ruling
                        // that out. The ACTUAL cause: TCI TX gain left at
                        // a stale 10dB (~3.16x) from before RadioSession::
                        // tci_tx_gain's own fix (WSJT-X's real signal
                        // arrives already near full scale, so 0dB/1.0x is
                        // correct). Combined with real samples already
                        // ~0.8 peak, that clipped hard against this loop's
                        // `.clamp(-1.0, 1.0)` on nearly every cycle --
                        // clipping a clean tone produces strong odd
                        // harmonics (3rd harmonic ~3x the tone frequency),
                        // which was the actual second "tone". Fixed by the
                        // user resetting TCI TX gain to 0dB, not a code
                        // change -- left this left-channel-only change in
                        // place regardless since it's still correct and
                        // matches the reference.
                        // Sanity-check each pair before mixing: a real
                        // WSJT-X test (see decode_binary_message's doc
                        // comment) showed every 8th TxAudioStream
                        // message periodically containing astronomical
                        // (~1e27+) garbage values on WSJT-X's own side
                        // -- likely a stale/uninitialized buffer region
                        // on its end, not a framing bug here (message
                        // size and payload offset were identical on
                        // good and bad messages alike).
                        //
                        // DROPPING a bad pair, not muting it to 0.0 --
                        // an earlier version of this substituted hard
                        // silence instead, on the reasoning that WDSP's
                        // stateful TXA chain (AGC, IIR filters) would
                        // ring/saturate from a single insane sample.
                        // That didn't fix a real report of wide/noisy
                        // WSJT-X-only TX spectrum with power stuck near
                        // 0W and ALC pinned heavily negative regardless
                        // of drive level -- a real A/B test (same TCI
                        // session, TX audio source switched to the
                        // radio's own mic input, bypassing this queue
                        // entirely) confirmed the fault really is in
                        // this TCI audio content path, not PTT/mox
                        // sequencing. Forcing silence, THEN jumping back
                        // to real audio, repeated every 8th message for
                        // the WHOLE transmission, is itself a periodic
                        // discontinuity an ALC/leveler never gets to
                        // settle past -- dropping instead just shrinks
                        // this cycle's contribution to the queue by a
                        // pair, seamless as long as the queue has any
                        // headroom (normal case; the existing capacity
                        // trim above already handles genuine underrun).
                        // Applied to the mixed-but-not-yet-gained sample,
                        // so gain doesn't turn a legitimately-quiet good
                        // pair into a false positive -- see RadioSession::
                        // tci_tx_gain's doc comment for why gain is a
                        // separate control from tx.rs's mic_gain.
                        let gain = *tci_tx_gain.lock().unwrap();
                        let mut q = tci_tx_audio.lock().unwrap();
                        let capacity = q.capacity(); // matches radio.rs's TCI_TX_AUDIO_CAPACITY
                        for pair in samples.chunks_exact(2) {
                            let (l, r) = (pair[0], pair[1]);
                            if !l.is_finite() || !r.is_finite() || l.abs() > 2.0 || r.abs() > 2.0 {
                                if pending_bad_count >= PENDING_BAD_LIMIT {
                                    // Safety fallback -- see
                                    // PENDING_BAD_LIMIT's doc comment.
                                    if q.len() >= capacity {
                                        q.pop_front();
                                    }
                                    q.push_back(last_confirmed_good);
                                } else {
                                    pending_bad_count += 1;
                                }
                                continue;
                            }
                            // BUG FIX: this used to push the gained
                            // sample with no clamp at all -- unlike
                            // spectrum.rs's RX audio path, which clamps
                            // to +-1.0 after applying its own gain.
                            // tci_tx_gain's range is 0.0..=1000.0 (see
                            // its slider's own doc comment -- WSJT-X's
                            // TCI audio arrives at roughly 1/700th
                            // normal amplitude, so gain routinely needs
                            // to be in the hundreds), and the sanity
                            // check just above only rejects raw samples
                            // above 2.0 -- so a real, legitimate gain
                            // setting could easily produce values in the
                            // hundreds or thousands here, fed straight
                            // into WDSP's TX chain with nothing to catch
                            // it. Confirmed via real-hardware report:
                            // gain=1000, TX power fluctuating 35-55W
                            // instead of a steady 100W, visibly
                            // splattered/broadband TX spectrum, and no
                            // PSKReporter decodes -- all consistent with
                            // a badly overdriven, clipped signal.
                            // Left channel only -- see this loop's own
                            // "Stereo -> mono" doc comment above. `r`
                            // is still checked for finiteness/range just
                            // above (still a useful signal that this
                            // whole pair came from a corrupted message),
                            // just no longer part of the actual sample.
                            let sample = (l * gain).clamp(-1.0, 1.0);
                            // Resolve any held-back bad stretch now that
                            // we have a real value to ramp toward -- see
                            // pending_bad_count's doc comment.
                            for i in 1..=pending_bad_count {
                                let t = i as f32 / (pending_bad_count + 1) as f32;
                                let interp = last_confirmed_good + (sample - last_confirmed_good) * t;
                                if q.len() >= capacity {
                                    q.pop_front();
                                }
                                q.push_back(interp);
                            }
                            pending_bad_count = 0;
                            last_confirmed_good = sample;
                            if q.len() >= capacity {
                                q.pop_front();
                            }
                            q.push_back(sample);
                        }
                    }
                }
            }
            Ok(_) => {} // ping/pong -- ignored for now
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Falls through to the streaming sends below rather
                // than `continue`ing past them -- a read timing out
                // is the NORMAL case for most of this loop's life
                // (nothing to read most of the time), and streaming
                // needs to keep flowing on every tick regardless of
                // whether a text command happened to arrive this
                // cycle.
            }
            Err(e) => {
                // ROOT CAUSE INVESTIGATION: a real report of TCI Remote
                // reconnecting every ~2s on Windows (never on Linux, same
                // build otherwise) with no "client closed the connection"
                // ever logged points straight at this arm -- the only
                // other way this loop exits without logging something.
                // ~2s is suspiciously close to this read's own timeout
                // (20ms when this was diagnosed, since lowered to 5ms --
                // see set_read_timeout's own doc comment -- but the same
                // reasoning applies at either value) ticking over many
                // times right after the
                // handshake goes quiet, which is consistent with Windows
                // surfacing a DIFFERENT io::ErrorKind (or a non-Io
                // tungstenite::Error variant entirely) for what's
                // actually just an ordinary idle-read timeout than Linux
                // does for the exact same socket state -- but logging the
                // real error here beats guessing further at which kind
                // that might be.
                logging.log(&format!("connection error, closing: {e:?}"));
                break;
            }
        }

        // This client's own sink -- see ClientAudioIqSink's doc comment.
        // No re-resolving needed on a sample-rate change the way the
        // old shared-taps design required: spawn_audio_iq_broadcaster is
        // the one place that has to follow TciServer::set_audio_iq's new
        // queues, and it feeds this same sink regardless.
        if audio_streaming {
            // ROOT CAUSE FIX: this used to drain and send whatever had
            // accumulated since the last tick, whole -- fine at the old
            // 20ms tick (close to one full MAX_AUDIO_SAMPLES_PER_MESSAGE
            // chunk's worth at 48kHz), but the 5ms tick lowered for the
            // IQ burst fix (see spawn_audio_iq_broadcaster's doc
            // comment) means each tick only accumulates ~240 samples --
            // far short of a full chunk -- so every message sent was an
            // undersized partial chunk instead. A real report of WSJT-X
            // RX audio being fuzzy specifically over TCI (clean via a
            // virtual-audio-cable path on the same signal) traced back
            // to exactly this: a real capture of Thetis's own RX audio
            // (from the earlier TCI Remote Compactor investigation)
            // showed EVERY SINGLE one of 888 RxAudioStream messages was
            // exactly MAX_AUDIO_SAMPLES_PER_MESSAGE (2048) pairs, never
            // smaller -- Thetis buffers until it has a full chunk, not
            // send-whatever's-there. Only drain full
            // MAX_AUDIO_SAMPLES_PER_MESSAGE-sized chunks now, leaving
            // any remainder queued for the next tick(s) to complete --
            // adds at most one chunk's worth (~42ms at 48kHz) of extra
            // latency, the same latency this size chunking already
            // implies for Thetis.
            //
            // Paced now (see next_audio_send's own doc comment above) --
            // was an unconditional `loop` sending every complete chunk
            // the INSTANT it became available, which is exactly what let
            // upstream jitter (this loop's own 5ms poll granularity,
            // stacked on spectrum.rs's/the broadcaster's own independent
            // 5ms polls) reach the network unfiltered. Sends AT MOST one
            // chunk per deadline -- if several intervals' worth backed
            // up (the thread was blocked, a slow client write, etc.),
            // this deliberately does NOT burst-send the backlog, same
            // "resync to now rather than catch up" choice already made
            // for P1/P2 TX pacing, since bursting here would just move
            // the jitter problem rather than fix it.
            let now = Instant::now();
            if now >= next_audio_send {
                let (stereo, trimmed): (Option<Vec<(f32, f32)>>, usize) = {
                    let mut q = sink.audio.lock().unwrap();
                    if q.len() >= audio_samples {
                        let stereo = q.drain(..audio_samples).collect();
                        (Some(stereo), audio_trim.after_send(&mut q, now))
                    } else {
                        (None, 0)
                    }
                };
                if trimmed > 0 {
                    logging.log(&format!(
                        "RX audio: dropped {:.0} ms of standing delay",
                        trimmed as f64 * 1000.0 / TCI_AUDIO_SAMPLE_RATE as f64
                    ));
                }
                if let Some(stereo) = stereo {
                    next_audio_send +=
                        Duration::from_secs_f64(audio_samples as f64 / TCI_AUDIO_SAMPLE_RATE as f64);
                    if next_audio_send < now {
                        next_audio_send = now; // fell behind -- resync, don't chase
                    }
                    // Genuinely stereo now (see DemodParams::binaural's doc
                    // comment) -- identical L/R pairs when binaural is off,
                    // the same as this project's own former mono-duplicated-
                    // to-stereo encoding produced, so this is a no-op change
                    // for that case. TCI's audio format is stereo either way
                    // (both the reference client library and rustyHPSDR's
                    // own confirmed-working server always declare
                    // channels=2).
                    // BUG FIX: `length` here used to be stereo.len() (frame-PAIR
                    // count), matching rustyHPSDR's own convention (confirmed
                    // working against TCI Remote). A real report of WSJT-X's
                    // waterfall/decode looking compressed/stretched over TCI
                    // audio led to checking github.com/ftl/tci (an independent
                    // Go client library) directly: its ParseBinaryMessage reads
                    // `data = make([]float32, msg.DataLength)`, i.e. DataLength
                    // is the RAW FLOAT COUNT (both channels included), not a
                    // frame-pair count -- exactly half of what this project was
                    // sending. A client following that convention (apparently
                    // WSJT-X, unlike TCI Remote) would read only half the
                    // intended samples per packet as "the whole chunk", which
                    // is exactly the timing distortion reported. Only the
                    // announced `length` value changes here -- the actual
                    // payload (`&stereo`) and its real sample count are
                    // untouched, so this doesn't affect the real audio
                    // content itself. The IQ stream below got the identical
                    // fix later, once a client hit the same issue there too
                    // -- see its own doc comment.
                    let msg = encode_binary_message(
                        0,
                        TCI_AUDIO_SAMPLE_RATE,
                        BinaryMessageType::RxAudioStream,
                        stereo.len() as u32 * 2,
                        &stereo,
                    );
                    let result = ws.send(Message::Binary(msg.into()));
                    if send_is_fatal(&result) {
                        logging.log(&format!("audio stream send failed, closing: {:?}", result.unwrap_err()));
                        return;
                    }
                    if result.is_ok() && !audio_first_sent {
                        audio_first_sent = true;
                        logging.log("first audio data sent");
                    }
                }
            }
        }

        // Receiver 1's audio (audio_start:1), as receiver 0's: blocks of
        // the client's own size, paced, the receiver in the header.
        if audio2_streaming && Instant::now() >= next_audio2_send {
            let (stereo, trimmed): (Option<Vec<(f32, f32)>>, usize) = {
                let mut q = sink.audio2.lock().unwrap();
                if q.len() >= audio_samples {
                    let stereo = q.drain(..audio_samples).collect();
                    (Some(stereo), audio2_trim.after_send(&mut q, Instant::now()))
                } else {
                    (None, 0)
                }
            };
            if trimmed > 0 {
                logging.log(&format!(
                    "receiver 1 audio: dropped {:.0} ms of standing delay",
                    trimmed as f64 * 1000.0 / TCI_AUDIO_SAMPLE_RATE as f64
                ));
            }
            if let Some(stereo) = stereo {
                next_audio2_send += Duration::from_secs_f64(audio_samples as f64 / TCI_AUDIO_SAMPLE_RATE as f64);
                next_audio2_send = next_audio2_send.max(Instant::now());
                let msg = encode_binary_message(
                    1,
                    TCI_AUDIO_SAMPLE_RATE,
                    BinaryMessageType::RxAudioStream,
                    stereo.len() as u32 * 2,
                    &stereo,
                );
                let result = ws.send(Message::Binary(msg.into()));
                if send_is_fatal(&result) {
                    logging.log(&format!("receiver 1 audio send failed, closing: {:?}", result.unwrap_err()));
                    return;
                }
            }
        }

        // Receiver 1's IQ (iq_start:1), as receiver 0's, with receiver 1
        // and its own rate in each message's header: an extra receiver
        // can run at a rate of its own (Protocol 2), and TCI's
        // iq_samplerate is receiver 0's.
        if iq2_streaming {
            let pairs: Vec<(f32, f32)> = sink.iq2.lock().unwrap().drain(..).collect();
            let rate = remote_share.rx2.get().map_or(0, |(_, f)| f.sample_rate_hz);
            if !pairs.is_empty() && rate != 0 {
                let swapped: Vec<(f32, f32)> = pairs.into_iter().map(|(i, q)| (q, i)).collect();
                for chunk in swapped.chunks(MAX_IQ_PAIRS_PER_MESSAGE) {
                    let msg =
                        encode_binary_message(1, rate, BinaryMessageType::IqStream, chunk.len() as u32 * 2, chunk);
                    let result = ws.send(Message::Binary(msg.into()));
                    if send_is_fatal(&result) {
                        logging.log(&format!("receiver 1 IQ send failed, closing: {:?}", result.unwrap_err()));
                        return;
                    }
                }
            }
        }

        // hpsdr-rs's remote extensions: compressed audio from this
        // client's own sink (filled whether or not TCI's float audio is
        // on), and spectrum rows from the main receiver's display.
        if remote.audio_on() {
            let stereo: Vec<(f32, f32)> = sink.audio.lock().unwrap().drain(..).collect();
            for msg in remote.audio_messages(&stereo) {
                let result = ws.send(Message::Binary(msg.into()));
                if send_is_fatal(&result) {
                    logging.log(&format!("remote audio send failed, closing: {:?}", result.unwrap_err()));
                    return;
                }
            }
        }
        // Its DSP settings (hpsdr_state): every second, and straight after
        // a change from anywhere.
        let state = if remote.hello {
            let params = demod_params.lock().unwrap().clone();
            let p = params.lock().unwrap();
            remote.state_message(&p)
        } else {
            None
        };
        if let Some(why) = remote.tx_tick(&remote_share, &tx_link) {
            logging.log(why);
            eprintln!("remote: {why}");
        }
        if let Some(why) = remote.key_tick(&remote_share) {
            logging.log(why);
            eprintln!("remote: {why}");
        }
        if let Some(bands) = remote.bands_message(&remote_share) {
            let result = ws.send(Message::Text(bands.into()));
            if send_is_fatal(&result) {
                return;
            }
        }
        if let Some(tx_state) = remote.tx_message(&remote_share, &mox) {
            let result = ws.send(Message::Text(tx_state.into()));
            if send_is_fatal(&result) {
                return;
            }
        }
        for cw in remote.cw_messages(&remote_share) {
            logging.log(&format!(">> {cw}"));
            let result = ws.send(Message::Text(cw.into()));
            if send_is_fatal(&result) {
                return;
            }
        }
        if let Some(state) = state {
            let result = ws.send(Message::Text(state.into()));
            if send_is_fatal(&result) {
                return;
            }
        }
        if remote.spectrum_on() {
            let display = display.lock().unwrap().clone();
            if let Some(display) = display {
                // What the row covers: the radio's span at its zoom,
                // around the hardware frequency plus pan (spectrum.rs's
                // set_zoom_pan), in RF terms like dds.
                let rate = sample_rate.load(Ordering::Relaxed) as f64;
                let (zoom, pan) = {
                    let params = demod_params.lock().unwrap().clone();
                    let p = params.lock().unwrap();
                    (p.zoom.max(1) as f64, p.pan as f64)
                };
                let dds = hw_frequency_hz.load(Ordering::Relaxed) as f64 + rx_rf_offset_hz.load(Ordering::Relaxed) as f64;
                let centre = (dds + pan * (rate / 2.0) * (1.0 - 1.0 / zoom)).max(0.0) as u64;
                let msg = remote.spectrum_message(&display.lock().unwrap(), centre, (rate / zoom) as u32);
                if let Some(msg) = msg {
                    let result = ws.send(Message::Binary(msg.into()));
                    if send_is_fatal(&result) {
                        logging.log(&format!("remote spectrum send failed, closing: {:?}", result.unwrap_err()));
                        return;
                    }
                }
            }
        }

        if iq_streaming {
            let pairs: Vec<(f32, f32)> = {
                let mut q = sink.iq.lock().unwrap();
                q.drain(..).collect()
            };
            if !pairs.is_empty() {
                // Q before I -- confirmed against rustyHPSDR's own
                // working IQ streaming code, which swaps this
                // explicitly ("SWAP: Push Q then I"), not I before Q
                // as would be the naive/obvious order.
                let swapped: Vec<(f32, f32)> = pairs.into_iter().map(|(i, q)| (q, i)).collect();
                // BUG FIX: `length` here used to be swapped.len() (frame-
                // pair count), matching rustyHPSDR's own convention
                // (confirmed working against TCI Remote) -- same
                // reasoning as the audio stream's own identical fix
                // above, which was deliberately NOT extended to IQ at
                // the time since nothing had reported it broken. A real
                // report since then: "TCI Remote Compactor" (a separate
                // bridge app, re-encoding TCI for a bandwidth-constrained
                // link to a remote TCI Remote client -- not TCI Remote
                // itself) kept re-sending iq_start every few hundred ms
                // after already receiving "first IQ data sent" and
                // getting no closer, then giving up and reconnecting
                // from scratch -- audio_start was never retried the same
                // way, pointing specifically at the IQ stream's framing,
                // not a general connection problem. Matches the same
                // class of bug as the WSJT-X audio report: a client
                // reading `length` as the raw float count (both channels)
                // reads only half the intended samples per packet.
                // Payload (`&swapped`) and its real sample count are
                // unchanged, only the announced `length` value.
                //
                // FURTHER BUG FIX, found chasing the exact Compactor
                // symptom described above via a real packet capture: the
                // first drain after iq_start could be the client's whole
                // backlog (built up while iq_streaming was false for this
                // client but the broadcaster kept filling its sink
                // regardless -- up to CLIENT_SINK_MAX_IQ_PAIRS), sent as
                // ONE oversized WS message. A capture of a Compactor probe
                // connection caught exactly this: a single 1,600,064-byte
                // first IQ frame, closed by the client's own WebSocket
                // library with code 1009 "Message Too Big". Chunked to
                // MAX_IQ_PAIRS_PER_MESSAGE -- see that constant's doc
                // comment.
                for chunk in swapped.chunks(MAX_IQ_PAIRS_PER_MESSAGE) {
                    let msg = encode_binary_message(
                        0,
                        sample_rate.load(Ordering::Relaxed),
                        BinaryMessageType::IqStream,
                        chunk.len() as u32 * 2,
                        chunk,
                    );
                    let result = ws.send(Message::Binary(msg.into()));
                    if send_is_fatal(&result) {
                        logging.log(&format!("IQ stream send failed, closing: {:?}", result.unwrap_err()));
                        return;
                    }
                    if result.is_ok() && !iq_first_sent {
                        iq_first_sent = true;
                        logging.log("first IQ data sent");
                    }
                }
            }
        }

        // TxChrono -- requests TX audio from this client while
        // transmitting. See tx_chrono_outstanding's doc comment above
        // for the buffer-target pipelined strategy this uses (mirroring
        // Thetis's own confirmed-working approach) in place of the
        // earlier one-request-at-a-time real-time pacing. A client that
        // doesn't implement TX audio simply won't respond to this;
        // harmless either way (outstanding just naturally stays at 0
        // forever, tci_tx_audio stays empty, tx.rs falls through to
        // mic_buffer exactly as if no TCI client were sending audio).
        let mox_active = mox.load(Ordering::Relaxed);
        if mox_active && !mox_was_active {
            // Resync on every fresh PTT rather than trusting whatever
            // outstanding count survived from a previous transmission.
            tx_chrono_outstanding = 0;
            last_tx_chrono_activity = Instant::now();
        }
        mox_was_active = mox_active;
        // A remote client (remote.rs) sends its TX audio as it goes, not on
        // request, so it gets no TxChrono.
        if mox_active && !remote.hello {
            // Staleness reset -- if WSJT-X stops replying entirely
            // (connection hiccup, client-side stall), outstanding would
            // otherwise sit stuck at whatever count it last reached,
            // permanently blocking new requests once
            // TX_CHRONO_MAX_OUTSTANDING is hit. 500ms mirrors Thetis's
            // own reset threshold (max(250, bufferingMs*4) with its
            // 50ms default buffering -- 500ms is that same formula's
            // result here).
            if tx_chrono_outstanding > 0
                && last_tx_chrono_activity.elapsed() >= Duration::from_millis(500)
            {
                tx_chrono_outstanding = 0;
            }
            let queued = tci_tx_audio.lock().unwrap().len();
            let future = queued + tx_chrono_outstanding as usize * audio_samples;
            if future < TX_CHRONO_TARGET_BUFFER_SAMPLES {
                let deficit = TX_CHRONO_TARGET_BUFFER_SAMPLES - future;
                let requests_needed = deficit.div_ceil(audio_samples) as u32;
                let requests_needed =
                    requests_needed.min(TX_CHRONO_MAX_OUTSTANDING.saturating_sub(tx_chrono_outstanding));
                for _ in 0..requests_needed {
                    let chrono = encode_binary_message(
                        0,
                        TCI_AUDIO_SAMPLE_RATE,
                        BinaryMessageType::TxChrono,
                        audio_samples as u32,
                        &[],
                    );
                    let result = ws.send(Message::Binary(chrono.into()));
                    if send_is_fatal(&result) {
                        logging.log(&format!("TxChrono send failed, closing: {:?}", result.unwrap_err()));
                        return;
                    }
                    if result.is_err() {
                        // WouldBlock -- the send buffer is full, so the
                        // rest of this batch would almost certainly hit
                        // the same thing; stop for this tick rather than
                        // spinning through requests_needed more attempts
                        // that will likely all fail too. tx_chrono_outstanding
                        // is deliberately NOT incremented for this one --
                        // it was never actually sent, so there's no real
                        // reply to wait for.
                        break;
                    }
                    tx_chrono_outstanding += 1;
                }
            }
        }

        // rx_sensors / tx_sensors, if asked for.
        let rx2_taps = remote_share.rx2.get().filter(|_| !remote.hello).map(|(taps, _)| taps);
        for msg in sensors.due(&display, rx2_taps.as_ref(), &remote_share.tx(), mox.load(Ordering::Relaxed)) {
            let result = ws.send(Message::Text(msg.into()));
            if send_is_fatal(&result) {
                return;
            }
        }

        // Live notifications: anything changed elsewhere -- hpsdr-rs's
        // own window, MIDI, CAT, another client -- reaches this client
        // within a tick of this loop (5 ms), not at the next heartbeat.
        {
            let params_now = *demod_params.lock().unwrap().clone().lock().unwrap();
            let mut state = live_state(
                &rx_frequency_hz,
                &hw_frequency_hz,
                &rx_rf_offset_hz,
                &vfo_b,
                &params_now,
                &mox,
                &rit_enabled,
                &rit_offset_hz,
                &xit_enabled,
                &xit_offset_hz,
                &remote_share,
            );
            // Receiver 1 (see Rx2Share) -- not for an hpsdr-remote client,
            // which has only the one. Gone, it's forgotten, so all of it
            // is sent again when one's back.
            if !remote.hello {
                let rx2 = remote_share.rx2.get();
                state.push(("rx_enable:1".to_string(), format!("rx_enable:1,{};", rx2.is_some())));
                match rx2 {
                    Some((taps, f)) => {
                        let params2 = *taps.demod_params.lock().unwrap();
                        // Its channel too, as Thetis: what makes a client
                        // that asked for its audio and IQ at connect ask
                        // again now it's open.
                        state.push(("rx_channel_enable:1,0".to_string(), "rx_channel_enable:1,0,true;".to_string()));
                        state.extend(receiver_live_state(1, &f, &params2));
                    }
                    None => live_sent.retain(|key, _| key == "rx_enable:1" || !is_rx1_key(key)),
                }
            }
            for (key, msg) in state {
                if live_sent.get(&key) == Some(&msg) {
                    continue;
                }
                // Receiver 1's state only once the client's been told it's
                // there (rx_enable:1,true comes first in `state`).
                if is_rx1_key(&key)
                    && key != "rx_enable:1"
                    && live_sent.get("rx_enable:1").map(String::as_str) != Some("rx_enable:1,true;")
                {
                    continue;
                }
                let family = key.split(':').next().unwrap_or("");
                if live_held.get(family).is_some_and(|t| t.elapsed() < LIVE_HOLD) {
                    continue;
                }
                logging.log(&format!(">> {msg}"));
                let result = ws.send(Message::Text(msg.clone().into()));
                if send_is_fatal(&result) {
                    return;
                }
                live_sent.insert(key, msg);
            }
        }

        // BUG FIX: vfo/modulation/trx state was previously only ever
        // sent once at connect (or in direct reply to a client's own
        // command) -- never reasserted afterward. A real report of
        // WSJT-X reporting "TCI failed set mode" consistently ~2s after
        // PTT engages, despite the initial trx:0,true;/modulation
        // exchange completing correctly (confirmed via a real capture:
        // WSJT-X received a proper reply to both), is consistent with a
        // client-side staleness check that expects to keep seeing
        // confirmation of the current state, not just a one-time ack.
        // Resent every second here (piggybacking on this loop's
        // existing read-timeout tick) as a low-risk heartbeat -- harmless for
        // clients that don't need it (TCI Remote/rustyHPSDR never
        // solicited this either, and ignore unsolicited state messages
        // they don't ask for).
        if last_status_broadcast.elapsed() >= Duration::from_secs(1) {
            let freq = rx_frequency_hz.load(Ordering::Relaxed);
            // See hw_frequency_hz's doc comment -- re-derived every
            // heartbeat, not just once at connect, so toggling/adjusting
            // CTUN mid-session doesn't leave an already-connected
            // client's dds/if stuck at whatever they were at connect
            // time.
            let dds_freq =
                (hw_frequency_hz.load(Ordering::Relaxed) as i64 + rx_rf_offset_hz.load(Ordering::Relaxed)).max(0);
            let if_offset = freq as i64 - dds_freq;
            let mode = demod_params.lock().unwrap().clone().lock().unwrap().mode;
            let mox_on = mox.load(Ordering::Relaxed);
            let _ = ws.send(Message::Text(format!("vfo:0,0,{freq};").into()));
            let _ = ws.send(Message::Text(format!("if:0,0,{if_offset};").into()));
            let _ = ws.send(Message::Text(format!("dds:0,{dds_freq};").into()));
            let vfo_b_freq = vfo_b.frequency_hz.load(Ordering::Relaxed);
            if vfo_b_freq != 0 {
                let _ = ws.send(Message::Text(format!("vfo:0,1,{vfo_b_freq};").into()));
                let _ = ws.send(Message::Text(format!("if:0,1,{};", vfo_b_freq as i64 - dds_freq).into()));
            }
            let _ =
                ws.send(Message::Text(format!("modulation:0,{};", mode_to_tci(mode)).into()));
            if ws
                .send(Message::Text(format!("trx:0,{mox_on};").into()))
                .is_err()
            {
                return;
            }
            last_status_broadcast = Instant::now();
        }
    }
}

/// The state a client is told of as it changes (handle_client's live
/// notifications), as (key, message): the key is the message up to its
/// value -- the command and which receiver/VFO -- so each is compared
/// with what that client was last told. All of it is in the connect
/// handshake too.
#[allow(clippy::too_many_arguments)]
fn live_state(
    rx_frequency_hz: &AtomicU64,
    hw_frequency_hz: &AtomicU32,
    rx_rf_offset_hz: &AtomicI64,
    vfo_b: &crate::radio::VfoBShared,
    params: &DemodParams,
    mox: &AtomicBool,
    rit_enabled: &AtomicBool,
    rit_offset_hz: &AtomicI32,
    xit_enabled: &AtomicBool,
    xit_offset_hz: &AtomicI32,
    share: &crate::remote::RemoteShare,
) -> Vec<(String, String)> {
    let tx = &share.tx();
    let dds_freq = (hw_frequency_hz.load(Ordering::Relaxed) as i64 + rx_rf_offset_hz.load(Ordering::Relaxed)).max(0);
    let mut out = receiver_live_state(
        0,
        &Rx2State {
            frequency_hz: rx_frequency_hz.load(Ordering::Relaxed),
            dds_hz: dds_freq as u64,
            vfo_b_hz: vfo_b.frequency_hz.load(Ordering::Relaxed),
            rit_enabled: rit_enabled.load(Ordering::Relaxed),
            rit_offset_hz: rit_offset_hz.load(Ordering::Relaxed),
            ctun: params.ctun,
            ..Default::default()
        },
        params,
    );
    out.extend(
        [
            ("trx:0", format!("trx:0,{};", mox.load(Ordering::Relaxed))),
            ("xit_enable:0", format!("xit_enable:0,{};", xit_enabled.load(Ordering::Relaxed))),
            ("xit_offset:0", format!("xit_offset:0,{};", xit_offset_hz.load(Ordering::Relaxed))),
            ("volume", format!("volume:{:.1};", gain_to_tci_db(params.gain).clamp(-60.0, 0.0))),
            ("tune:0", format!("tune:0,{};", tx.tune)),
            ("tune_drive:0", format!("tune_drive:0,{};", tx.tune_power_percent)),
            ("drive:0", format!("drive:0,{};", drive_percent(tx))),
            ("split_enable:0", format!("split_enable:0,{};", tx.split)),
            ("mute", format!("mute:{};", params.muted)),
            ("mon_enable", format!("mon_enable:{};", tx.monitor)),
            ("mon_volume", format!("mon_volume:{:.1};", monitor_volume_db(tx))),
            ("cw_keyer_speed", format!("cw_keyer_speed:{};", tx.cw_speed_wpm)),
            ("tx_filter_band_ex", tx_filter_message(tx)),
        ]
        .map(|(k, m)| (k.to_string(), m)),
    );
    out.extend(tx_profile_state(share));
    out.extend(vfo_lock_state(tx));
    out.extend(rx_att_state(tx));
    // The Power button, as Thetis reports its Power to clients.
    out.push(("start_stop".to_string(), power_message(tx).to_string()));
    out.extend(tx_frequency_state(rx_frequency_hz, vfo_b, xit_enabled, xit_offset_hz, share));
    out
}

/// Where hpsdr-rs transmits, as Thetis reports it (TCIServer.cs
/// sendTXFrequencyChanged): `tx_frequency:<Hz>;` and
/// `tx_frequency_ex:<Hz>,<band>,<RX2 on>,<TX on VFO B>;` -- VFO A, or
/// VFO B with Split or Duplex, as shown on screen (through its
/// transverter), with XIT. The dial, as Thetis's: not the CW pitch
/// hpsdr-rs moves its carrier by. The band is Thetis's style (b40m), from
/// the radio's band list (gen outside them); RX2 on is whether TCI's
/// receiver 1 is there (see Rx2Share).
fn tx_frequency_state(
    rx_frequency_hz: &AtomicU64,
    vfo_b: &crate::radio::VfoBShared,
    xit_enabled: &AtomicBool,
    xit_offset_hz: &AtomicI32,
    share: &crate::remote::RemoteShare,
) -> Vec<(String, String)> {
    let tx = share.tx();
    let vfo_b_hz = vfo_b.frequency_hz.load(Ordering::Relaxed);
    let dial = if tx.tx_on_vfo_b && vfo_b_hz != 0 { vfo_b_hz } else { rx_frequency_hz.load(Ordering::Relaxed) };
    let xit = if xit_enabled.load(Ordering::Relaxed) { xit_offset_hz.load(Ordering::Relaxed) as i64 } else { 0 };
    let hz = (dial as i64 + xit).max(0) as u64;
    let band = share
        .band_name(hz)
        .map(|n| format!("b{}", n.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect::<String>()))
        .filter(|b| b.len() > 1)
        .unwrap_or_else(|| "gen".to_string());
    vec![
        ("tx_frequency".to_string(), format!("tx_frequency:{hz};")),
        (
            "tx_frequency_ex".to_string(),
            format!("tx_frequency_ex:{hz},{band},{},{};", share.rx2.get().is_some(), tx.tx_on_vfo_b),
        ),
    ]
}

/// One receiver's part of live_state: its frequencies, mode, filter,
/// RIT, CTUN, AGC, volume, noise and squelch settings -- for receiver 0,
/// and for receiver 1 (Rx2Share) with `rx` 1.
fn receiver_live_state(rx: u32, f: &Rx2State, params: &DemodParams) -> Vec<(String, String)> {
    let freq = f.frequency_hz;
    let dds_freq = f.dds_hz as i64;
    let (pb_low, pb_high) = params.passband();
    let nb_on = params.noise_blanker != NoiseBlanker::Off;
    let nr_on = params.noise_reduction != NoiseReduction::Off;
    let nb_stage = if params.noise_blanker == NoiseBlanker::Nb2 { 2 } else { 1 };
    let nr_stage = match params.noise_reduction {
        NoiseReduction::Nr2 => 2,
        NoiseReduction::Nr3 => 3,
        _ => 1,
    };
    let mut out = vec![
        (format!("vfo:{rx},0"), format!("vfo:{rx},0,{freq};")),
        (format!("if:{rx},0"), format!("if:{rx},0,{};", freq as i64 - dds_freq)),
        (format!("dds:{rx}"), format!("dds:{rx},{dds_freq};")),
        (format!("modulation:{rx}"), format!("modulation:{rx},{};", mode_to_tci(params.mode))),
        (
            format!("rx_filter_band:{rx}"),
            format!("rx_filter_band:{rx},{},{};", pb_low.round() as i64, pb_high.round() as i64),
        ),
        (format!("rit_enable:{rx}"), format!("rit_enable:{rx},{};", f.rit_enabled)),
        (format!("rit_offset:{rx}"), format!("rit_offset:{rx},{};", f.rit_offset_hz)),
        (format!("rx_ctun_ex:{rx}"), format!("rx_ctun_ex:{rx},{};", f.ctun)),
        (format!("agc_mode:{rx}"), format!("agc_mode:{rx},{};", agc_to_tci(params.agc))),
        (format!("rx_volume:{rx},0"), format!("rx_volume:{rx},0,{:.2};", gain_to_tci_db(params.gain))),
        (format!("agc_gain:{rx}"), format!("agc_gain:{rx},{};", params.agc_top_db.round() as i64)),
        (format!("agc_auto_ex:{rx}"), format!("agc_auto_ex:{rx},{};", params.agc_auto)),
        (format!("rx_anf_enable:{rx}"), format!("rx_anf_enable:{rx},{};", params.anf)),
        (format!("rx_apf_enable:{rx}"), format!("rx_apf_enable:{rx},{};", params.apf)),
        // TNF is every receiver's, as Thetis's (GetMNF).
        (format!("rx_nf_enable:{rx}"), format!("rx_nf_enable:{rx},{};", crate::spectrum::tnf())),
        (format!("rx_bin_enable:{rx}"), format!("rx_bin_enable:{rx},{};", params.binaural)),
        (format!("rx_nb_enable_ex:{rx}"), format!("rx_nb_enable_ex:{rx},{nb_on},{nb_stage};")),
        (format!("rx_nb_enable:{rx}"), format!("rx_nb_enable:{rx},{nb_on};")),
        (
            format!("rx_nb2_enable:{rx}"),
            format!("rx_nb2_enable:{rx},{};", params.noise_blanker == NoiseBlanker::Nb2),
        ),
        (format!("rx_nr_enable_ex:{rx}"), format!("rx_nr_enable_ex:{rx},{nr_on},{nr_stage};")),
        (format!("rx_nr_enable:{rx}"), format!("rx_nr_enable:{rx},{nr_on};")),
        (format!("sql_enable:{rx}"), format!("sql_enable:{rx},{};", params.squelch_enabled)),
        (format!("sql_level:{rx}"), format!("sql_level:{rx},{};", squelch_to_tci_db(params.squelch_level))),
        (format!("rx_mute:{rx}"), format!("rx_mute:{rx},{};", params.muted)),
        (format!("rx_balance:{rx},0"), format!("rx_balance:{rx},0,{:.2};", pan_to_balance(params.audio_pan))),
    ];
    if f.vfo_b_hz != 0 {
        out.push((format!("vfo:{rx},1"), format!("vfo:{rx},1,{};", f.vfo_b_hz)));
        out.push((format!("if:{rx},1"), format!("if:{rx},1,{};", f.vfo_b_hz as i64 - dds_freq)));
    }
    out
}

/// Settings -> TX -> TX Profile as Thetis reports its TX profiles
/// (TCIServer.cs sendTXProfiles/sendTXProfile): tx_profiles_ex with the
/// names, comma-separated, then tx_profile_ex with the chosen one ("" for
/// none). With none saved, a single "Default", as before there were any.
fn tx_profile_state(share: &crate::remote::RemoteShare) -> Vec<(String, String)> {
    let p = share.tx_profiles();
    let (names, current) =
        if p.names.is_empty() { ("Default".to_string(), "Default".to_string()) } else { (p.names.join(","), p.current) };
    vec![
        ("tx_profiles_ex".to_string(), format!("tx_profiles_ex:{names};")),
        ("tx_profile_ex".to_string(), format!("tx_profile_ex:{current};")),
    ]
}

/// VFO A's and VFO B's Lock and Sync, as Thetis reports them without RX2
/// (TCIServer.cs sendLock, sendAllVFOLocks): lock:0 and vfo_lock:0,0 are
/// VFO A, vfo_lock:0,1 VFO B; then vfo_sync_ex.
fn vfo_lock_state(tx: &crate::remote::TxInfo) -> Vec<(String, String)> {
    vec![
        ("lock:0".to_string(), format!("lock:0,{};", tx.vfo_a_lock)),
        ("vfo_lock:0,0".to_string(), format!("vfo_lock:0,0,{};", tx.vfo_a_lock)),
        ("vfo_lock:0,1".to_string(), format!("vfo_lock:0,1,{};", tx.vfo_b_lock)),
        ("vfo_sync_ex".to_string(), format!("vfo_sync_ex:{};", tx.vfo_sync)),
    ]
}

/// The TX filter's passband (see TxInfo::tx_filter) as
/// tx_filter_band_ex:<low>,<high>; -- signed as rx_filter_band's.
/// start; or stop;, for the Power button -- see live_state.
fn power_message(tx: &crate::remote::TxInfo) -> &'static str {
    if tx.power_off {
        "stop;"
    } else {
        "start;"
    }
}

fn tx_filter_message(tx: &crate::remote::TxInfo) -> String {
    format!("tx_filter_band_ex:{},{};", tx.tx_filter.0, tx.tx_filter.1)
}

/// Monitor TX Audio's level as TCI's mon_volume, dB, -60 (and below:
/// silence) to 0 -- as Thetis's (its TXAF), the same scale as volume.
fn monitor_volume_db(tx: &crate::remote::TxInfo) -> f64 {
    gain_to_tci_db(tx.monitor_volume).clamp(-60.0, 0.0) as f64
}

/// A receiver's audio pan (spectrum::DemodParams::audio_pan, -1.0 left
/// to 1.0 right) as TCI's rx_balance, -40 to 40 -- Thetis's scale and
/// sign (TCIServer.cs: balance = 40 - pan * 0.8, pan 0 left to 100
/// right), so +40 is all the way left.
fn pan_to_balance(pan: f32) -> f64 {
    // + 0.0: the middle is 0.00, not -0.00.
    -40.0 * pan.clamp(-1.0, 1.0) as f64 + 0.0
}

fn balance_to_pan(balance: f64) -> f32 {
    (-balance.clamp(-40.0, 40.0) / 40.0) as f32
}

/// Receiver 0's front end as TCI has it (see remote::RxAtt):
/// rx_step_att_ex, attenuation dB, and rx_step_att_enabled_ex, whether
/// there's a step attenuator at all.
fn rx_att_state(tx: &crate::remote::TxInfo) -> Vec<(String, String)> {
    let (db, on) = tx.rx_att.map_or((0, false), |a| (a.db, true));
    vec![
        ("rx_step_att_ex:0".to_string(), format!("rx_step_att_ex:0,{db};")),
        ("rx_step_att_enabled_ex:0".to_string(), format!("rx_step_att_enabled_ex:0,{on};")),
    ]
}

/// A live_state key belongs to receiver 1: its first argument is 1.
fn is_rx1_key(key: &str) -> bool {
    key.split_once(':').is_some_and(|(_, args)| args == "1" || args.starts_with("1,"))
}

/// TCI's sensors, for one client: rx_sensors_enable:<bool>[,<ms>]; and
/// tx_sensors_enable:<bool>[,<ms>]; turn them on and off, as Thetis
/// (TCIServer.cs) has them -- every `ms` (200 to start with, 30-1000),
/// and only with a fresh reading:
///
/// - receiving: `rx_sensors:0,<dBm>;`, `rx_channel_sensors:0,0,<dBm>;`
///   and `rx_channel_sensors_ex:0,0,<dBm>,<average dBm>,<peak bin dBm>;`
///   -- the S-meter, its running average, and the strongest spectrum bin;
/// - transmitting: `tx_sensors:0,<mic dB>,<W>,<peak W>,<SWR>;` -- the
///   power and SWR as the main window's meter shows them (so peak power
///   is the same as power, as in Thetis).
///
/// Not answered, as in Thetis.
struct Sensors {
    rx: Option<Duration>,
    tx: Option<Duration>,
    rx_sent: Option<Instant>,
    tx_sent: Option<Instant>,
    /// The spectrum revision last reported (only fresh readings go out),
    /// and the running average of the S-meter, dBm.
    rx_revision: u64,
    rx_average_dbm: Option<f64>,
    /// The same for receiver 1 (see Rx2Share).
    rx2_revision: u64,
    rx2_average_dbm: Option<f64>,
}

impl Default for Sensors {
    fn default() -> Self {
        Self {
            rx: None,
            tx: None,
            rx_sent: None,
            tx_sent: None,
            rx_revision: u64::MAX,
            rx_average_dbm: None,
            rx2_revision: u64::MAX,
            rx2_average_dbm: None,
        }
    }
}

const SENSORS_DEFAULT_MS: u64 = 200;

/// One receiver's rx_sensors messages, if its S-meter has a fresh
/// reading since `revision`: the level, its running average (kept in
/// `average`), and the strongest spectrum bin. True if there was one.
fn receiver_sensors(
    rx: u32,
    display: &Mutex<crate::spectrum::SpectrumDisplay>,
    revision: &mut u64,
    average: &mut Option<f64>,
    out: &mut Vec<String>,
) -> bool {
    let d = display.lock().unwrap();
    if d.revision == *revision || d.spectrum.is_empty() {
        return false;
    }
    *revision = d.revision;
    let level = d.meter_db;
    let avg = match *average {
        Some(a) => a + (level - a) * 0.2,
        None => level,
    };
    *average = Some(avg);
    let peak = d.spectrum.iter().copied().fold(f32::MIN, f32::max);
    out.push(format!("rx_sensors:{rx},{level:.1};"));
    out.push(format!("rx_channel_sensors:{rx},0,{level:.1};"));
    out.push(format!("rx_channel_sensors_ex:{rx},0,{level:.1},{avg:.1},{peak:.1};"));
    true
}

impl Sensors {
    /// Takes a sensors command, if `cmd` is one.
    fn command(&mut self, cmd: &str) -> bool {
        let (name, args) = cmd.split_once(':').unwrap_or((cmd, ""));
        let slot = match name.trim().to_ascii_lowercase().as_str() {
            "rx_sensors_enable" => &mut self.rx,
            "tx_sensors_enable" => &mut self.tx,
            _ => return false,
        };
        let mut args = args.split(',').map(str::trim);
        let on = match args.next().map(str::to_ascii_lowercase).as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => return true,
        };
        let ms = match args.next() {
            Some(a) => match a.parse::<u64>() {
                Ok(ms) => ms,
                Err(_) => return true,
            },
            None => slot.map_or(SENSORS_DEFAULT_MS, |d| d.as_millis() as u64),
        };
        *slot = on.then(|| Duration::from_millis(ms.clamp(30, 1000)));
        // Straight away, then every interval.
        if name.trim().eq_ignore_ascii_case("rx_sensors_enable") {
            self.rx_sent = None;
        } else {
            self.tx_sent = None;
        }
        true
    }

    /// The sensor messages due now.
    fn due(
        &mut self,
        display: &DisplayCell,
        rx2: Option<&Rx2Taps>,
        tx: &crate::remote::TxInfo,
        transmitting: bool,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let due = |interval: Option<Duration>, sent: Option<Instant>| {
            interval.is_some_and(|i| sent.is_none_or(|t| t.elapsed() >= i))
        };
        if !transmitting && due(self.rx, self.rx_sent) {
            let display = display.lock().unwrap().clone();
            let mut fresh = false;
            if let Some(display) = display {
                fresh |= receiver_sensors(0, &display, &mut self.rx_revision, &mut self.rx_average_dbm, &mut out);
            }
            // Receiver 1 (see Rx2Share), when there is one.
            if let Some(rx2) = rx2 {
                fresh |= receiver_sensors(1, &rx2.display, &mut self.rx2_revision, &mut self.rx2_average_dbm, &mut out);
            }
            if fresh {
                self.rx_sent = Some(Instant::now());
            }
        }
        if transmitting && due(self.tx, self.tx_sent) {
            out.push(format!(
                "tx_sensors:0,{:.1},{:.1},{:.1},{:.1};",
                tx.mic_db, tx.forward_w, tx.forward_w, tx.swr
            ));
            self.tx_sent = Some(Instant::now());
        }
        out
    }
}

/// The commands that name a receiver first, which receiver 1 has too.
const RECEIVER_COMMANDS: &[&str] = &[
    "vfo",
    "modulation",
    "rx_filter_band",
    "rx_nb_enable",
    "rx_nb_enable_ex",
    "rx_nr_enable",
    "rx_nr_enable_ex",
    "rx_anf_enable",
    "rx_apf_enable",
    "rx_nf_enable",
    "rx_bin_enable",
    "rit_enable",
    "rit_offset",
    "rx_ctun_ex",
    "agc_mode",
    "agc_gain",
    "agc_auto_ex",
    "rx_volume",
    "sql_enable",
    "sql_level",
    "audio_start",
    "audio_stop",
    "iq_start",
    "iq_stop",
    "rx_enable",
    "rx_mute",
    "rx_balance",
];

/// A command for receiver 1 (see Rx2Share): None if it isn't one --
/// receiver 0's, or one with no receiver -- else what to answer, if
/// anything. Its frequencies, RIT and CTUN are asked of main.rs and
/// echoed, as receiver 0's are; its audio is this client's
/// audio2_streaming and IQ iq2_streaming; its DSP settings are set as
/// receiver 0's are, on its own. With no extra receiver behind it, it's
/// ignored.
fn rx2_command(
    cmd: &str,
    name: &str,
    share: &crate::remote::RemoteShare,
    audio2_streaming: &mut bool,
    iq2_streaming: &mut bool,
    sink: &ClientAudioIqSink,
) -> Option<Option<String>> {
    if !RECEIVER_COMMANDS.contains(&name) {
        return None;
    }
    let args: Vec<&str> = cmd.split_once(':').map_or(Vec::new(), |(_, a)| a.split(',').map(str::trim).collect());
    if args.first() != Some(&"1") {
        return None;
    }
    // rx_enable:1,<bool> opens or closes it (main.rs): not answered at
    // once -- the client hears how it turned out once LIVE_HOLD is over.
    if name == "rx_enable" {
        if let Some(on) = args.get(1).and_then(|a| a.to_ascii_lowercase().parse::<bool>().ok()) {
            share.rx2.requests.lock().unwrap().enable = Some(on);
            return Some(None);
        }
    }
    let Some((taps, f)) = share.rx2.get() else {
        // Audio and IQ asked for before receiver 1 is open (a client that
        // asks once, at connect -- ThetisLink does): remembered, so they
        // flow as soon as it opens.
        match name {
            "audio_start" => *audio2_streaming = true,
            "audio_stop" => *audio2_streaming = false,
            "iq_start" => *iq2_streaming = true,
            "iq_stop" => *iq2_streaming = false,
            _ => {}
        }
        return Some(match name {
            "rx_enable" => Some("rx_enable:1,false;".to_string()),
            "audio_start" | "audio_stop" | "iq_start" | "iq_stop" => Some(format!("{name}:1;")),
            _ => None,
        });
    };
    let mut requests = share.rx2.requests.lock().unwrap();
    let reply = match name {
        "vfo" => {
            let vfo_b = args.get(1) == Some(&"1");
            match args.get(2).and_then(|a| a.parse::<f64>().ok()) {
                Some(hz) => {
                    let hz = hz.round().max(0.0) as u64;
                    if vfo_b {
                        requests.vfo_b_hz = Some(hz);
                    } else {
                        requests.frequency_hz = Some(hz);
                    }
                    format!("vfo:1,{},{hz};", u8::from(vfo_b))
                }
                None => format!("vfo:1,{},{};", u8::from(vfo_b), if vfo_b { f.vfo_b_hz } else { f.frequency_hz }),
            }
        }
        "rit_enable" => match args.get(1).and_then(|a| a.to_ascii_lowercase().parse::<bool>().ok()) {
            Some(on) => {
                requests.rit_enabled = Some(on);
                format!("rit_enable:1,{on};")
            }
            None => format!("rit_enable:1,{};", f.rit_enabled),
        },
        "rit_offset" => match args.get(1).and_then(|a| a.parse::<f64>().ok()) {
            Some(hz) => {
                let hz = hz.round() as i32;
                requests.rit_offset_hz = Some(hz);
                format!("rit_offset:1,{hz};")
            }
            None => format!("rit_offset:1,{};", f.rit_offset_hz),
        },
        "rx_ctun_ex" => match args.get(1).and_then(|a| a.to_ascii_lowercase().parse::<bool>().ok()) {
            Some(on) => {
                requests.ctun = Some(on);
                format!("rx_ctun_ex:1,{on};")
            }
            None => format!("rx_ctun_ex:1,{};", f.ctun),
        },
        "audio_start" => {
            if !*audio2_streaming {
                sink.audio2.lock().unwrap().clear();
            }
            *audio2_streaming = true;
            "audio_start:1;".to_string()
        }
        "audio_stop" => {
            *audio2_streaming = false;
            "audio_stop:1;".to_string()
        }
        // As receiver 0's: what queued before it was asked for is dropped,
        // so it starts from now -- only when it wasn't already on.
        "iq_start" => {
            if !*iq2_streaming {
                sink.iq2.lock().unwrap().clear();
            }
            *iq2_streaming = true;
            "iq_start:1;".to_string()
        }
        "iq_stop" => {
            *iq2_streaming = false;
            "iq_stop:1;".to_string()
        }
        "rx_enable" => "rx_enable:1,true;".to_string(),
        _ => {
            drop(requests);
            // Its DSP settings, as receiver 0's: the same handlers, on its
            // own settings.
            if let Some(reply) = control_command(cmd, share, &taps.demod_params) {
                return Some(reply);
            }
            let unused_u64 = Arc::new(AtomicU64::new(0));
            return Some(handle_command(
                cmd,
                &unused_u64,
                &Arc::new(AtomicU64::new(f.frequency_hz)),
                &crate::radio::VfoBShared::default(),
                &taps.demod_params,
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicU32::new(0)),
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicI32::new(0)),
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicI32::new(0)),
                &Arc::new(AtomicBool::new(false)),
                &mut false,
                &mut MAX_AUDIO_SAMPLES_PER_MESSAGE.clone(),
                &mut false,
                sink,
            ));
        }
    };
    Some(Some(reply))
}

/// TCI's controls, as Thetis takes them (TCIServer.cs): tune, drive,
/// tune_drive, rx_filter_band, volume and rx_volume, agc_mode and
/// agc_gain, sql_enable and sql_level. With only the receiver it's a
/// question, answered with the setting; with a value it sets it, not
/// answered at once -- the client hears what it became, from handle_client's
/// live notifications, once LIVE_HOLD is over. None if `cmd` isn't one
/// of these.
///
/// Tune and drive go through main.rs, as the TUNE button and the TX
/// Power slider (RemoteShare); the rest straight into the receiver's
/// settings, as the hpsdr-remote client's hpsdr_set does.
/// Whether `cmd` (one command, without its ';') would key the radio or
/// change how it transmits -- refused from a receive-only client. Asking
/// what trx, tune or drive are (the receiver alone) is fine.
fn transmits(cmd: &str) -> bool {
    let (name, args) = cmd.split_once(':').unwrap_or((cmd, ""));
    let name = name.trim().to_ascii_lowercase();
    let mut args = args.split(',').map(str::trim).filter(|a| !a.is_empty());
    match name.as_str() {
        "trx" | "tune" | "drive" | "tune_drive" => args.nth(1).is_some(),
        "tx_profile_ex" | "tx_filter_band_ex" => args.next().is_some(),
        // Not transmitting, but a listen-only client mustn't switch the
        // radio off (or on) under the station either.
        "start" | "stop" => true,
        hpsdr_proto::tx::MOX | hpsdr_proto::cw::KEY | hpsdr_proto::cw::KEYER => true,
        hpsdr_proto::state::SET => args.next() == Some(hpsdr_proto::tx::SET_POWER),
        n => n.starts_with(hpsdr_proto::cw::MACROS),
    }
}

fn control_command(cmd: &str, share: &crate::remote::RemoteShare, params: &Mutex<DemodParams>) -> Option<Option<String>> {
    let (name, args) = cmd.split_once(':').unwrap_or((cmd, ""));
    let name = name.trim().to_ascii_lowercase();
    let args: Vec<&str> = args.split(',').map(str::trim).filter(|a| !a.is_empty()).collect();
    let tx = share.tx();
    // vfo_swap_ex; -- no arguments at all, as the A<>B button.
    if name == "vfo_swap_ex" {
        share.request_vfo_swap();
        return Some(None);
    }
    // start; / stop; -- as Thetis (TCIServer.cs handleStart/handleStop),
    // its Power: the Power button here. No reply; the live state reports
    // start;/stop; once it's done.
    if name == "start" || name == "stop" {
        share.request_power_on(name == "start");
        return Some(None);
    }
    // TX profiles and the TX filter (Settings -> TX): no receiver. As
    // Thetis, choosing a profile has no reply -- the live notification
    // reports it (unknown names do nothing, main.rs).
    match name.as_str() {
        "tx_profiles_ex" => return Some(Some(tx_profile_state(share)[0].1.clone())),
        "tx_profile_ex" => {
            return Some(match args.first() {
                Some(profile) => {
                    share.request_tx_profile(profile);
                    None
                }
                None => Some(tx_profile_state(share)[1].1.clone()),
            });
        }
        // As Thetis without RX2 (TCIServer.cs handleLock, handleVFOLock):
        // lock:0 is VFO A, lock:1 VFO B; vfo_lock:0,0 VFO A, vfo_lock:0,1
        // VFO B, any other receiver or VFO nothing. With the value it's
        // set (reported live), without it answered.
        "lock" | "vfo_lock" => {
            let vfo_b = match (name.as_str(), args.first().copied(), args.get(1).copied()) {
                ("lock", Some("0"), _) | ("vfo_lock", Some("0"), Some("0")) => false,
                ("lock", Some("1"), _) | ("vfo_lock", Some("0"), Some("1")) => true,
                _ => return Some(None),
            };
            let value = args.get(if name == "lock" { 1 } else { 2 });
            return Some(match value.and_then(|v| v.to_ascii_lowercase().parse::<bool>().ok()) {
                Some(on) => {
                    share.request_vfo_lock(vfo_b, on);
                    None
                }
                None => {
                    let on = if vfo_b { tx.vfo_b_lock } else { tx.vfo_a_lock };
                    Some(if name == "lock" {
                        format!("lock:{},{on};", args[0])
                    } else {
                        format!("vfo_lock:0,{},{on};", args[1])
                    })
                }
            });
        }
        "vfo_sync_ex" => {
            return Some(match args.first().and_then(|v| v.to_ascii_lowercase().parse::<bool>().ok()) {
                Some(on) => {
                    share.request_vfo_sync(on);
                    None
                }
                None => Some(format!("vfo_sync_ex:{};", tx.vfo_sync)),
            });
        }
        "tx_filter_band_ex" => {
            let edges = (args.first().and_then(|v| v.parse::<f64>().ok()), args.get(1).and_then(|v| v.parse::<f64>().ok()));
            return Some(match edges {
                (Some(low), Some(high)) if high > low => {
                    share.request_tx_filter(low, high);
                    None
                }
                _ => Some(tx_filter_message(&tx)),
            });
        }
        _ => {}
    }
    let mut p = params.lock().unwrap();
    // Receiver, then the value(s) -- rx_volume has a channel too.
    let values = match name.as_str() {
        "volume" | "mute" | "mon_enable" | "mon_volume" | "cw_keyer_speed" => &args[..],
        "rx_balance" => args.get(2..).unwrap_or(&[]),
        "rx_volume" => args.get(2..).unwrap_or(&[]),
        "tune" | "drive" | "tune_drive" | "split_enable" | "rx_filter_band" | "agc_mode" | "agc_gain" | "sql_enable"
        | "sql_level" | "rx_mute" | "rx_step_att_ex" | "rx_step_att_enabled_ex" => {
            args.get(1..).unwrap_or(&[])
        }
        _ => return None,
    };
    let rx = args.first().copied().unwrap_or("0");
    let number = |i: usize| values.get(i).and_then(|v| v.parse::<f64>().ok());
    let boolean = |i: usize| values.get(i).and_then(|v| v.to_ascii_lowercase().parse::<bool>().ok());
    if values.is_empty() {
        let (pb_low, pb_high) = p.passband();
        return Some(Some(match name.as_str() {
            "tune" => format!("tune:{rx},{};", tx.tune),
            "split_enable" => format!("split_enable:{rx},{};", tx.split),
            "drive" => format!("drive:{rx},{};", drive_percent(&tx)),
            "tune_drive" => format!("tune_drive:{rx},{};", tx.tune_power_percent),
            "rx_filter_band" => format!("rx_filter_band:{rx},{},{};", pb_low.round() as i64, pb_high.round() as i64),
            "volume" => format!("volume:{:.1};", gain_to_tci_db(p.gain).clamp(-60.0, 0.0)),
            "rx_volume" => format!("rx_volume:{rx},{},{:.2};", args.get(1).unwrap_or(&"0"), gain_to_tci_db(p.gain)),
            "agc_mode" => format!("agc_mode:{rx},{};", agc_to_tci(p.agc)),
            "agc_gain" => format!("agc_gain:{rx},{};", p.agc_top_db.round() as i64),
            "sql_enable" => format!("sql_enable:{rx},{};", p.squelch_enabled),
            "rx_mute" => format!("rx_mute:{rx},{};", p.muted),
            "mute" => format!("mute:{};", p.muted),
            "mon_enable" => format!("mon_enable:{};", tx.monitor),
            "mon_volume" => format!("mon_volume:{:.1};", monitor_volume_db(&tx)),
            // Sub-receiver (channel 1): hpsdr-rs has none, so it's in the
            // middle.
            "rx_balance" => {
                let chan = args.get(1).copied().unwrap_or("0");
                let balance = if chan == "0" { pan_to_balance(p.audio_pan) } else { 0.0 };
                format!("rx_balance:{rx},{chan},{balance:.2};")
            }
            "cw_keyer_speed" => format!("cw_keyer_speed:{};", tx.cw_speed_wpm),
            "rx_step_att_ex" => format!("rx_step_att_ex:{rx},{};", tx.rx_att.map_or(0, |a| a.db)),
            "rx_step_att_enabled_ex" => format!("rx_step_att_enabled_ex:{rx},{};", tx.rx_att.is_some()),
            _ => format!("sql_level:{rx},{};", squelch_to_tci_db(p.squelch_level)),
        }));
    }
    match name.as_str() {
        "tune" => {
            if let Some(on) = boolean(0) {
                share.request_tune(on);
            }
        }
        "split_enable" => {
            if let Some(on) = boolean(0) {
                share.request_split(on);
            }
        }
        "drive" => {
            if let Some(percent) = number(0) {
                let percent = percent.clamp(0.0, 100.0);
                share.request_power((percent * tx.max_power_w as f64 / 100.0).round() as u32);
            }
        }
        "tune_drive" => {
            if let Some(percent) = number(0) {
                share.request_tune_power(percent.clamp(0.0, 100.0).round() as u32);
            }
        }
        "rx_filter_band" => {
            if let (Some(low), Some(high)) = (number(0), number(1)) {
                if let Some(width) = width_for_band(p.mode, low, high) {
                    p.width_hz = width.clamp(50.0, 20_000.0);
                    // The edge nearest the carrier too, as Thetis sets
                    // both (REAL REQUEST 2026-12-15).
                    if let Some(low_cut) = low_cut_for_band(p.mode, low, high) {
                        p.low_cut_hz = Some(low_cut);
                    }
                    // Receiver 0's: the TX filter follows (main.rs).
                    if rx != "1" {
                        share.filter_changed();
                    }
                }
            }
        }
        "volume" | "rx_volume" => {
            if let Some(db) = number(0) {
                p.gain = tci_db_to_gain(db);
            }
        }
        "agc_mode" => {
            if let Some(mode) = values.first() {
                p.agc = tci_to_agc(mode);
            }
        }
        "agc_gain" => {
            // Thetis takes -20 to 120 (its AGC-T); this AGC's top is 0-140.
            // Setting it turns Auto AGC off, as the slider does.
            if let Some(db) = number(0) {
                p.agc_top_db = db.clamp(0.0, 140.0);
                p.agc_auto = false;
            }
        }
        "sql_enable" => {
            if let Some(on) = boolean(0) {
                p.squelch_enabled = on;
            }
        }
        // As the main window's Mute: this receiver's speakers only.
        "rx_mute" | "mute" => {
            if let Some(on) = boolean(0) {
                p.muted = on;
            }
        }
        "mon_enable" => {
            if let Some(on) = boolean(0) {
                share.request_monitor(on);
            }
        }
        "mon_volume" => {
            if let Some(db) = number(0) {
                share.request_monitor_volume(tci_db_to_gain(db));
            }
        }
        // Channel 0 only: there's no sub-receiver to pan.
        "rx_balance" => {
            if let (Some(balance), Some(&"0")) = (number(0), args.get(1)) {
                p.audio_pan = balance_to_pan(balance);
            }
        }
        "cw_keyer_speed" => {
            if let Some(wpm) = number(0) {
                share.request_cw_speed(wpm.round().max(0.0) as u32);
            }
        }
        // Receiver 0's only: one front end (main.rs clamps it to the
        // board's range).
        "rx_step_att_ex" => {
            if let (Some(db), "0", Some(_)) = (number(0), rx, tx.rx_att) {
                share.request_rx_att(db.round() as i32);
            }
        }
        // There's a step attenuator or there isn't: nothing to set.
        "rx_step_att_enabled_ex" => {}
        _ => {
            if let Some(db) = number(0) {
                p.squelch_level = tci_db_to_squelch(db);
            }
        }
    }
    Some(None)
}

/// The filter width that gives a passband nearest `low`-`high` Hz in
/// `mode`: hpsdr-rs's filters are a width placed by the mode (see
/// spectrum::passband_for), so a passband the mode can't make is
/// matched by its width -- the edge away from the carrier for SSB and
/// digital (whose other edge is the low cut, see low_cut_for_band), the
/// whole span for CW, the wider side for AM and FM. None for nonsense
/// (high not above low).
fn width_for_band(mode: Mode, low: f64, high: f64) -> Option<f64> {
    if high <= low {
        return None;
    }
    Some(match mode {
        Mode::Lsb | Mode::Digl => -low,
        Mode::Usb | Mode::Digu | Mode::Spec => high,
        Mode::Cwl | Mode::Cwu => high - low,
        Mode::Am | Mode::Sam | Mode::Dsb | Mode::Fmn | Mode::Drm | Mode::Wfm => low.abs().max(high.abs()),
    })
    .filter(|w| *w > 0.0)
}

/// The low cut (spectrum::DemodParams::low_cut_hz) a `low`-`high`
/// passband asks for in a mode that has one (spectrum::has_low_cut): the
/// edge nearest the carrier, as Hz from it. None for other modes, or a
/// passband straddling the carrier (no low cut, so 0).
fn low_cut_for_band(mode: Mode, low: f64, high: f64) -> Option<f64> {
    if !crate::spectrum::has_low_cut(mode) || high <= low {
        return None;
    }
    Some(match mode {
        Mode::Lsb | Mode::Digl => (-high).max(0.0),
        _ => low.max(0.0),
    })
}

#[cfg(test)]
mod low_cut_tests {
    use super::*;

    #[test]
    fn low_cut_for_band_takes_the_edge_nearest_the_carrier() {
        assert_eq!(low_cut_for_band(Mode::Usb, 300.0, 2700.0), Some(300.0));
        assert_eq!(low_cut_for_band(Mode::Lsb, -2700.0, -250.0), Some(250.0));
        assert_eq!(low_cut_for_band(Mode::Digu, 100.0, 3000.0), Some(100.0));
        assert_eq!(low_cut_for_band(Mode::Digl, -3000.0, 0.0), Some(0.0));
        // Straddling the carrier: no low cut.
        assert_eq!(low_cut_for_band(Mode::Usb, -100.0, 2700.0), Some(0.0));
        assert_eq!(low_cut_for_band(Mode::Am, -5000.0, 5000.0), None);
        assert_eq!(low_cut_for_band(Mode::Cwu, 350.0, 850.0), None);
        assert_eq!(low_cut_for_band(Mode::Usb, 2700.0, 300.0), None);
    }
}

/// TCI's volume, dB, as this project's linear gain: as Thetis, -60 dB
/// and below is silence, 0 dB the most.
fn tci_db_to_gain(db: f64) -> f32 {
    if db <= -60.0 { 0.0 } else { 10f64.powf(db.min(0.0) / 20.0) as f32 }
}

/// A client's AGC mode, as Thetis reads it (tciModeToAgcMode): off or
/// fixed is off, normal/med/medium (and anything it doesn't know) medium.
fn tci_to_agc(mode: &str) -> Agc {
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "fixd" | "fixed" => Agc::Off,
        "long" => Agc::Long,
        "slow" => Agc::Slow,
        "fast" => Agc::Fast,
        _ => Agc::Medium,
    }
}

/// TCI's sql_level, dB (-140 to 0), as the squelch's 0-100 -- the
/// reverse of squelch_to_tci_db.
fn tci_db_to_squelch(db: f64) -> f32 {
    ((db.clamp(-140.0, 0.0) + 140.0) / 1.4) as f32
}

/// The TX power setting as TCI's drive, 0-100 % of the radio's maximum.
fn drive_percent(tx: &crate::remote::TxInfo) -> u32 {
    if tx.max_power_w == 0 {
        0
    } else {
        (tx.power_w * 100 + tx.max_power_w / 2) / tx.max_power_w
    }
}

/// The squelch level (0-100, 0 open) as TCI's sql_level, dB from -140
/// (open) to 0 -- Thetis's range; hpsdr-rs's own level is per-mode
/// (see spectrum::Squelch), so this is a straight scaling, not a real
/// signal level.
fn squelch_to_tci_db(level: f32) -> i32 {
    (-140.0 + level.clamp(0.0, 100.0) * 1.4).round() as i32
}

/// After a client sends a command, reports of what it changes are held
/// back this long: the radio may not have caught up with it yet, and
/// reporting the value it's on its way from would make a client still
/// tuning or sliding jump back. Anything still different once it's over
/// is sent then.
const LIVE_HOLD: Duration = Duration::from_millis(500);

/// The live_state messages, by command name, that a client's command
/// `name` changes -- held back for LIVE_HOLD.
fn live_families(name: &str) -> &'static [&'static str] {
    match name {
        "vfo" | "hpsdr_band" => &["vfo", "if", "dds"],
        "modulation" => &["modulation", "rx_filter_band"],
        "rx_filter_band" => &["rx_filter_band"],
        "trx" | "hpsdr_mox" => &["trx"],
        "rit_enable" => &["rit_enable"],
        "rit_offset" => &["rit_offset"],
        "xit_enable" => &["xit_enable"],
        "xit_offset" => &["xit_offset"],
        "rx_ctun_ex" => &["rx_ctun_ex"],
        "agc_mode" => &["agc_mode"],
        // Setting the gain turns Auto AGC off.
        "agc_gain" => &["agc_gain", "agc_auto_ex"],
        "agc_auto_ex" => &["agc_auto_ex"],
        "rx_volume" | "volume" => &["rx_volume", "volume"],
        "tune" => &["tune", "drive"],
        "split_enable" => &["split_enable", "tx_frequency", "tx_frequency_ex"],
        "drive" => &["drive"],
        "tune_drive" => &["tune_drive", "drive"],
        "sql_enable" => &["sql_enable"],
        "rx_enable" => &["rx_enable"],
        "sql_level" => &["sql_level"],
        "rx_mute" | "mute" => &["rx_mute", "mute"],
        "mon_enable" => &["mon_enable"],
        "mon_volume" => &["mon_volume"],
        "rx_balance" => &["rx_balance"],
        "cw_keyer_speed" | "cw_macros_speed" => &["cw_keyer_speed"],
        "rx_step_att_ex" => &["rx_step_att_ex"],
        "tx_profile_ex" => &["tx_profile_ex", "tx_filter_band_ex"],
        "tx_filter_band_ex" => &["tx_filter_band_ex"],
        // A lock turns Sync off; Sync turns Split off and moves VFO B.
        "lock" | "vfo_lock" => &["lock", "vfo_lock", "vfo_sync_ex"],
        "vfo_sync_ex" => &["vfo_sync_ex", "split_enable", "vfo", "if", "tx_frequency", "tx_frequency_ex"],
        "vfo_swap_ex" => &["vfo", "if", "dds", "tx_frequency", "tx_frequency_ex"],
        "start" | "stop" => &["start_stop"],
        "rx_anf_enable" => &["rx_anf_enable"],
        "rx_apf_enable" => &["rx_apf_enable"],
        "rx_nf_enable" => &["rx_nf_enable"],
        "rx_bin_enable" => &["rx_bin_enable"],
        "rx_nb_enable" | "rx_nb_enable_ex" | "rx_nb2_enable" => &["rx_nb_enable", "rx_nb_enable_ex", "rx_nb2_enable"],
        "rx_nr_enable" | "rx_nr_enable_ex" => &["rx_nr_enable", "rx_nr_enable_ex"],
        "hpsdr_set" => &[
            "rx_filter_band",
            "agc_mode",
            "rx_anf_enable",
            "rx_nb_enable",
            "rx_nb_enable_ex",
            "rx_nb2_enable",
            "rx_nr_enable",
            "rx_nr_enable_ex",
        ],
        _ => &[],
    }
}

/// Samples requested per TxChrono message -- NOT tied to tx.rs's own
/// TX_BUFFER_SIZE (that's this project's WDSP-consumption granularity;
/// tci_tx_audio, a plain queue, already decouples producer and consumer
/// chunk sizes from each other), and NOT tied to TX_CHRONO_TARGET_
/// BUFFER_SAMPLES either -- request size and standing buffer depth are
/// independent knobs.
///
/// BUG FIX (round 3): raised to 2048, reverted to 512 on a wrong theory
/// (per-reply envelope shaping), now raised back to 2048 on the real
/// one. A temporary per-sample-pair silence diagnostic (since removed)
/// proved neither of those first two theories right: with the queue
/// confirmed healthy (a temporary outstanding/queued diagnostic, also
/// since removed, showed it never starving) and 512, 85-90% of
/// individual TxAudioStream replies came back near-silent
/// throughout an entire Tune -- WSJT-X legitimately padding most
/// replies with real silence, not corruption (which the existing
/// per-pair sanity check already handles separately). The likely cause:
/// at 512 samples/request, this project's own real-time consumption
/// (tx.rs draining TX_BUFFER_SIZE every ~10.7ms) forces a fresh
/// TxChrono roughly every ~10.7ms -- apparently faster than WSJT-X's
/// own internal Tune-audio generation can keep up with, so most
/// requests arrive before it has anything new and get silence-padded
/// (spec explicitly permits this: "may send a signal with zero counts,
/// which corresponds to no signal"). At 2048, each reply covers
/// ~42.7ms, so a fresh request is only needed about a quarter as often
/// -- much closer to Thetis's own proven-working cadence (its default
/// AUDIO_STREAM_SAMPLES, confirmed via a real captured working
/// session). The earlier "periodic pulsing" seen at 2048 was recorded
/// before that silence diagnostic existed to check WHY -- never actually
/// confirmed to be worse than 512's own pulsing, just assumed so from
/// an inconclusive visual read of a raw forward-power diagnostic's
/// bounce pattern; the silence diagnostic's first version also measured
/// whole-message peak rather than per-sample, which is itself biased
/// toward making larger chunk sizes look artificially better.
///
/// Overall conclusion (also since confirmed directly via WDSP's own
/// mic_pk meter -- see SetTXAALCMaxGain's doc comment in tx.rs): the
/// real defect is WSJT-X's own TCI Tune-audio generation genuinely,
/// repeatedly alternating in level -- not a request-cadence problem
/// this project can fix by tuning TCI_TX_AUDIO_CHUNK further. 2048 is
/// kept because it's the best-evidenced value (matches a real working
/// Thetis session), not because it resolved the underlying issue.
///
/// Now the default only, announced at connect: a client that sends
/// audio_stream_samples gets TX audio asked for in blocks of its own
/// size instead (see MAX_AUDIO_SAMPLES_PER_MESSAGE).
const TCI_TX_AUDIO_CHUNK: u32 = 2048;

/// Target amount of TX audio to keep pre-buffered in tci_tx_audio while
/// transmitting -- see tx_chrono_outstanding's doc comment for the full
/// story. 4800 samples = 100ms at 48kHz, matching Thetis's own default
/// target exactly (cmaster.cs: TX_STREAM_AUDIO_BUFFERING's 50ms default
/// + its hardcoded TCI_TX_EXTRA_BUFFER_MS=50).
const TX_CHRONO_TARGET_BUFFER_SAMPLES: usize = 4_800;

/// Cap on simultaneously outstanding (sent, not yet replied-to) TxChrono
/// requests -- see tx_chrono_outstanding's doc comment. Matches Thetis's
/// own TCI_TX_MAX_OUTSTANDING exactly (cmaster.cs).
const TX_CHRONO_MAX_OUTSTANDING: u32 = 64;

/// Safety cap on how many consecutive bad TxAudioStream pairs get held
/// back for interpolation (see pending_bad_count's doc comment) before
/// falling back to holding the last good sample for the excess -- 2048
/// pairs (~43ms at 48kHz), comfortably more than the observed ~1-in-8
/// corrupted-message rate, so this only engages on a genuinely abnormal
/// run of consecutive bad messages, not ordinary operation. Deliberately
/// NOT tied to TCI_TX_AUDIO_CHUNK (unrelated concepts: that's a TxChrono
/// request size, this is an interpolation-window safety bound) --
/// keeping this at its original effective value even after
/// TCI_TX_AUDIO_CHUNK's own increase above.
const PENDING_BAD_LIMIT: usize = 2_048;

/// RX audio's fixed output rate -- must match spectrum.rs's own
/// OUTPUT_RATE (not imported directly since that constant is private
/// to that module and this is the only other place that needs it).
/// Lines up exactly with TCI's own AudioSampleRate48k, one of only
/// four rates (8k/12k/24k/48k) the protocol defines for audio.
const TCI_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// How long BacklogTrim watches the queue before deciding.
const TCI_AUDIO_TRIM_WINDOW: Duration = Duration::from_secs(2);
/// A lowest level above this, for a whole window, is standing delay.
/// Measured on a Raspberry Pi 5 in normal running: 2 to 40 ms.
const TCI_AUDIO_TRIM_ABOVE_MS: usize = 100;
/// What a trim leaves in the queue.
const TCI_AUDIO_TRIM_KEEP_MS: usize = 40;

/// Keeps RX audio waiting for a TCI client from turning into lasting
/// delay. The sender is paced at exactly 48 kHz and never bursts (see
/// handle_client), so audio that piles up while the stream is
/// interrupted stays queued for good. REAL REPORT (ThetisLink on a Pi 5,
/// the fewest pairs waiting between sends, per 10 s): 5 to 40 ms after a
/// fresh start; about 290 ms, stable for minutes, after a DDC rate
/// change; about 256 ms when the client connected before the radio ran;
/// up to 1000 ms after the Pi was heavily loaded. Only a later shortage
/// or a restart took it away. Sending faster would only move the delay
/// into the client's buffer, so the excess is dropped once, from the
/// old end, when the lowest level over a whole window says it is
/// standing.
struct BacklogTrim {
    floor: usize,
    since: Option<Instant>,
}

impl BacklogTrim {
    fn new() -> Self {
        Self { floor: usize::MAX, since: None }
    }

    /// After each send, with the queue as it stands. Returns the pairs
    /// dropped.
    fn after_send<T>(&mut self, q: &mut VecDeque<T>, now: Instant) -> usize {
        let since = *self.since.get_or_insert(now);
        self.floor = self.floor.min(q.len());
        if now.duration_since(since) < TCI_AUDIO_TRIM_WINDOW {
            return 0;
        }
        let floor = std::mem::replace(&mut self.floor, usize::MAX);
        self.since = Some(now);
        let rate = TCI_AUDIO_SAMPLE_RATE as usize;
        if floor <= rate * TCI_AUDIO_TRIM_ABOVE_MS / 1000 {
            return 0;
        }
        let excess = floor - rate * TCI_AUDIO_TRIM_KEEP_MS / 1000;
        q.drain(..excess);
        excess
    }
}

/// TCI's binary streaming message types -- numeric values confirmed
/// against BOTH github.com/ftl/tci and rustyHPSDR's own TCIStreamType
/// enum (rustyHPSDR's is the stronger reference here: it's confirmed
/// actually working against TCI Remote, the exact client this was
/// written for). TxAudioStream/TxChrono (a client sending TX audio
/// back to the radio) are BEST-EFFORT, not confirmed the way the RX
/// side is -- see decode_binary_message's and the TxChrono call
/// site's doc comments.
#[derive(PartialEq)]
enum BinaryMessageType {
    IqStream = 0,
    RxAudioStream = 1,
    TxAudioStream = 2,
    TxChrono = 3,
}

/// Encodes one TCI binary streaming message: a fixed 64-byte
/// little-endian header, then `frames` interleaved sample pairs as
/// little-endian f32 (so `frames.len()` samples per channel, 2*
/// `frames.len()` floats total). Header layout and field values
/// confirmed against rustyHPSDR's own TCI server
/// (~/github/rustyHPSDR/src/tci/mod.rs), which is proven working
/// against TCI Remote -- this replaced an earlier version based on
/// github.com/ftl/tci (a third-party client library, not confirmed
/// against this specific app) that had it subtly wrong: Format=4
/// instead of 3, no explicit `channels` field (rustyHPSDR always
/// declares stereo, channels=2), 9 reserved u32s instead of 8, and
/// `length` as total float count instead of frame-pair count.
/// `trx` is always 0 here -- rigctl/TCI only ever expose the primary
/// receiver (see spawn_extra_receiver and TciServer's own module
/// note), so there's no second index to send. `length` is passed
/// explicitly rather than derived from `frames.len()` so a TxChrono
/// message (no payload bytes at all, per the one confirmed detail
/// found on this exchange -- see ftl/tci's own decode skipping
/// payload parsing for this type) can still carry a requested-sample-
/// count hint in the header.
fn encode_binary_message(
    trx: u32,
    sample_rate: u32,
    msg_type: BinaryMessageType,
    length: u32,
    frames: &[(f32, f32)],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64 + frames.len() * 8);
    buf.extend_from_slice(&trx.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&3u32.to_le_bytes()); // Format: float32
    buf.extend_from_slice(&0u32.to_le_bytes()); // Codec: uncompressed
    buf.extend_from_slice(&0u32.to_le_bytes()); // CRC: unused
    buf.extend_from_slice(&length.to_le_bytes()); // frame-pair count, not float count
    buf.extend_from_slice(&(msg_type as u32).to_le_bytes());
    buf.extend_from_slice(&2u32.to_le_bytes()); // channels: always stereo
    buf.extend_from_slice(&[0u8; 32]); // Reserved: 8 * u32
    for (a, b) in frames {
        buf.extend_from_slice(&a.to_le_bytes());
        buf.extend_from_slice(&b.to_le_bytes());
    }
    buf
}

/// Inverse of encode_binary_message -- parses the 64-byte header and
/// returns (Type, samples), where `samples` is the raw float32 payload
/// (still interleaved, e.g. stereo L,R,L,R for TxAudioStream; caller
/// downmixes). Returns None if the buffer is shorter than the header.
///
/// CORRECTED after real-world testing against TCI Remote: the header's
/// `length` field used to NOT be used at all to decide how many floats
/// to read. An earlier version derived the expected float count from
/// `length` (assuming it meant frame-pairs, matching this project's own
/// *outgoing* convention, confirmed against rustyHPSDR) and REJECTED
/// the whole frame if the payload didn't match that exactly -- but real
/// frames from TCI Remote were rejected this way (16448 bytes = 64-byte
/// header + 16384-byte payload = exactly 4096 f32s / 2048 stereo pairs,
/// yet still didn't satisfy that check), meaning this client's `length`
/// doesn't follow the same frame-pair convention for data it SENDS
/// (whatever it actually means here isn't confirmed). The fix then was
/// to ignore `length` entirely and derive the float count purely from
/// the actual received payload size.
///
/// FURTHER BUG FIX, found chasing a real report of WSJT-X-over-TCI TX
/// audio "pulsing" (confirmed via a side-by-side packet capture against
/// Thetis on the same Windows machine/WSJT-X: Thetis stayed clean,
/// this project pulsed) -- decoded and inspected the actual float
/// payload of every TxAudioStream message in both captures. Both
/// receive the SAME garbage: WSJT-X's `length` field (2048, matching
/// TCI_TX_AUDIO_CHUNK) is reliably the count of floats it actually
/// wrote real audio into; the payload is still a full 4096-float
/// (16448-byte) message regardless, so anything beyond `length` is
/// stale/uninitialized buffer content (varying 0-50% of the whole
/// message, cycling with WSJT-X's own internal ring-buffer reuse every
/// 8 messages -- matches this function's own `channels` observation
/// above) -- confirmed exhaustively: in both captures, EVERY single
/// value beyond index `length` that exceeded handle_client's existing
/// sanity threshold did so, and NOT ONE value before it ever did.
/// Thetis apparently already trusts `length` as an upper bound and
/// never reads past it; this project read the whole payload every
/// time, handing WDSP's TX chain a stream that's genuinely garbage
/// ~0-50% of the time in a repeating pattern -- exactly what "pulsing"
/// sounds like, and far more of it than the existing per-pair
/// interpolation safety net (sized for occasional corruption, not a
/// deterministic near-half-the-message pattern) was ever meant to
/// absorb.
///
/// Only ever SHRINKS the read count, and only when `length` is
/// non-zero and smaller than the payload already implies -- doesn't
/// reintroduce the old reject-on-mismatch bug (TCI Remote's own
/// `length`, whatever it means, has never been observed smaller than
/// its real payload, so this is a no-op for it either way).
fn decode_binary_message(data: &[u8]) -> Option<(u32, Vec<f32>)> {
    if data.len() < 64 {
        return None;
    }
    let msg_type = u32::from_le_bytes(data[24..28].try_into().ok()?);
    let declared_length = u32::from_le_bytes(data[20..24].try_into().ok()?) as usize;
    // format/channels (bytes 8-12/28-32) are NOT validated against what
    // this project's own encode_binary_message assumes (float32, 2
    // interleaved channels) -- confirmed harmless to skip: a real
    // packet capture of WSJT-X's own TxAudioStream messages showed its
    // declared `channels` field is just unwritten reserved padding
    // (a different garbage value every connection, changing per 8-
    // message cycle in step with WSJT-X's own internal ring-buffer
    // reuse -- see the sanity-check below), not a real field, and
    // `format` isn't otherwise in question (payload starts at the same
    // fixed 64-byte offset regardless).
    let payload = &data[64..];
    let payload_floats = payload.len() / 4; // drops any trailing partial float, if ever present
    // See this function's own doc comment for why this cap exists and
    // why it's safe: only takes effect when the sender's own declared
    // length is smaller than the payload, never larger.
    let num_floats = if declared_length > 0 && declared_length < payload_floats {
        declared_length
    } else {
        payload_floats
    };
    let samples = payload[..num_floats * 4]
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    Some((msg_type, samples))
}

/// Returns Some(response-to-send) for recognized commands, or None to
/// send nothing back -- including for unrecognized commands, since the
/// protocol itself says invalid commands should just be ignored.
fn handle_command(
    cmd: &str,
    requested_frequency_hz: &Arc<AtomicU64>,
    rx_frequency_hz: &Arc<AtomicU64>,
    vfo_b: &crate::radio::VfoBShared,
    demod_params: &Arc<Mutex<DemodParams>>,
    mox: &Arc<AtomicBool>,
    // See main.rs's tx_frequency_allowed doc comment -- real request, a
    // safety default against accidentally transmitting outside the ham
    // bands. Checked before "trx" is honored to key ON, same as every
    // other PTT path in this project.
    tx_frequency_hz: &Arc<AtomicU32>,
    allow_out_of_band_tx: &Arc<AtomicBool>,
    rit_enabled: &Arc<AtomicBool>,
    rit_offset_hz: &Arc<AtomicI32>,
    xit_enabled: &Arc<AtomicBool>,
    xit_offset_hz: &Arc<AtomicI32>,
    tci_wants_mic: &Arc<AtomicBool>,
    audio_streaming: &mut bool,
    audio_samples: &mut usize,
    iq_streaming: &mut bool,
    sink: &ClientAudioIqSink,
) -> Option<String> {
    let mut parts = cmd.splitn(2, ':');
    let name = parts.next().unwrap_or("").to_lowercase();
    let args: Vec<&str> = parts.next().unwrap_or("").split(',').collect();

    match name.as_str() {
        // vfo:receiver,vfo,frequency;
        "vfo" => {
            let f = args.get(2)?.parse::<f64>().ok()?;
            let f = f.round().max(0.0) as u64;
            // The second argument picks the VFO: 1 is VFO B, which used
            // to retune VFO A.
            if args.get(1).map(|v| v.trim()) == Some("1") {
                if f != 0 {
                    vfo_b.requested_hz.store(f, Ordering::Relaxed);
                }
            } else {
                requested_frequency_hz.store(f, Ordering::Relaxed);
            }
            Some(format!(
                "vfo:{},{},{};",
                args.first().unwrap_or(&"0"),
                args.get(1).unwrap_or(&"0"),
                f
            ))
        }
        // modulation:receiver,mode;
        "modulation" => {
            let requested = *args.get(1)?;
            let mode = tci_to_mode(requested, rx_frequency_hz.load(Ordering::Relaxed))?;
            demod_params.lock().unwrap().mode = mode;
            // BUG FIX: this used to echo back mode_to_tci(mode) (this
            // project's own fixed-case convention, e.g. "USB") instead
            // of the case the client actually sent (e.g. "usb"). A real
            // report showed WSJT-X retrying modulation:0,usb; three
            // times in a row right after PTT, each time getting our
            // reply back correctly PARSED but in a different case, then
            // giving up with "TCI failed set mode" -- consistent with a
            // literal string comparison on the client side rather than
            // case-insensitive parsing. Echoing the exact string
            // received guarantees a match regardless of what case
            // convention any given client uses, at no cost (the parsed
            // `mode` value -- what actually matters -- is identical
            // either way).
            Some(format!("modulation:{},{};", args.first().unwrap_or(&"0"), requested))
        }
        // rx_nb_enable:receiver[,bool]; -- bare form (no bool) is a
        // query for the plain NB stage's current state -- confirmed via
        // a real TCI Remote session log (tci_log.txt): sent bare at
        // connect, paired with rx_nb2_enable's own identical bare query
        // just below. The set form's argument order (receiver,bool) is
        // confirmed against Thetis's own TCIServer.cs reference dump of
        // a real SunSDR2PRO session ("rx_nb_enable: 0,false;").
        "rx_nb_enable" => {
            let recv = args.first().unwrap_or(&"0");
            match args.get(1) {
                Some(v) => {
                    let on = v.trim().eq_ignore_ascii_case("true");
                    demod_params.lock().unwrap().noise_blanker =
                        if on { NoiseBlanker::Nb } else { NoiseBlanker::Off };
                    Some(format!("rx_nb_enable:{recv},{on};"))
                }
                None => {
                    let on = demod_params.lock().unwrap().noise_blanker == NoiseBlanker::Nb;
                    Some(format!("rx_nb_enable:{recv},{on};"))
                }
            }
        }
        // rx_nb2_enable:receiver[,bool]; -- TCI Remote's own dedicated
        // command for the second NB stage -- confirmed via the same
        // real session log: queried bare at connect alongside
        // rx_nb_enable above (its own button press, however, was
        // observed going through rx_nb_enable_ex's stage parameter
        // instead -- see that command's doc comment), so this is
        // mainly here to answer the query TCI Remote already sends,
        // plus a set form for any client that uses it directly.
        "rx_nb2_enable" => {
            let recv = args.first().unwrap_or(&"0");
            match args.get(1) {
                Some(v) => {
                    let on = v.trim().eq_ignore_ascii_case("true");
                    demod_params.lock().unwrap().noise_blanker =
                        if on { NoiseBlanker::Nb2 } else { NoiseBlanker::Off };
                    Some(format!("rx_nb2_enable:{recv},{on};"))
                }
                None => {
                    let on = demod_params.lock().unwrap().noise_blanker == NoiseBlanker::Nb2;
                    Some(format!("rx_nb2_enable:{recv},{on};"))
                }
            }
        }
        // rx_nb_enable_ex:receiver,bool,stage; -- ROOT CAUSE FIX:
        // `stage` is 1-INDEXED, not 0-indexed as an earlier version of
        // this assumed -- confirmed via a real TCI Remote session log:
        // its "NB" button (the plain/first stage) sends stage=1, its
        // "NB2" button sends stage=2. The earlier 0-indexed assumption
        // mapped EVERY press (stage 1 included) to Nb2, a real reported
        // bug ("NB just sets NB2"). TCI Remote sends this immediately
        // after the plain rx_nb_enable/rx_nb2_enable command above with
        // the same bool, so this handler (processed second) is what
        // actually determines the final state.
        "rx_nb_enable_ex" => {
            let on = args.get(1)?.trim().eq_ignore_ascii_case("true");
            let stage = args.get(2).and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(1);
            let nb = if !on {
                NoiseBlanker::Off
            } else if stage <= 1 {
                NoiseBlanker::Nb
            } else {
                NoiseBlanker::Nb2
            };
            demod_params.lock().unwrap().noise_blanker = nb;
            Some(format!("rx_nb_enable_ex:{},{on},{stage};", args.first().unwrap_or(&"0")))
        }
        // rx_nr_enable:receiver[,bool]; -- same bare-query-or-set
        // reasoning as rx_nb_enable above. This project's noise
        // reduction has more stages (Nr/Nr2/Nr3/Nr4) than TCI's plain
        // boolean can address; the set form's true selects the first
        // (NoiseReduction::Nr); the bare query reports whether ANY
        // stage is active (TCI Remote has no separate rx_nr2/nr3/
        // nr4_enable query the way it does for NB2 -- see
        // rx_nr_enable_ex below for how those are actually addressed).
        "rx_nr_enable" => {
            let recv = args.first().unwrap_or(&"0");
            match args.get(1) {
                Some(v) => {
                    let on = v.trim().eq_ignore_ascii_case("true");
                    demod_params.lock().unwrap().noise_reduction =
                        if on { NoiseReduction::Nr } else { NoiseReduction::Off };
                    Some(format!("rx_nr_enable:{recv},{on};"))
                }
                None => {
                    let on = demod_params.lock().unwrap().noise_reduction != NoiseReduction::Off;
                    Some(format!("rx_nr_enable:{recv},{on};"))
                }
            }
        }
        // rx_nr_enable_ex:receiver,bool,stage; -- ROOT CAUSE FIX, same
        // story as rx_nb_enable_ex above: `stage` is 1-indexed
        // (confirmed via a real TCI Remote session log: its NR/NR2/NR3/
        // NR4 buttons send stage 1/2/3/4 respectively), not ignored as
        // an earlier version of this did -- a real reported bug
        // ("NR/NR2/NR3/NR4 all just set NR"). This project's own
        // noise_reduction enum used to have a clean four-way 1:1 match
        // (Nr/Nr2/Nr3/Nr4); the WDSP 2.10 port (2026-09-07) collapsed
        // NR3/NR4 into one NNR-backed Nr3 stage (see NoiseReduction's
        // own doc comment in spectrum.rs), so stage 3 and stage 4 (and
        // anything beyond) both land on Nr3 here now.
        "rx_nr_enable_ex" => {
            let on = args.get(1)?.trim().eq_ignore_ascii_case("true");
            let stage = args.get(2).and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(1);
            let nr = if !on {
                NoiseReduction::Off
            } else {
                match stage {
                    1 => NoiseReduction::Nr,
                    2 => NoiseReduction::Nr2,
                    _ => NoiseReduction::Nr3,
                }
            };
            demod_params.lock().unwrap().noise_reduction = nr;
            Some(format!("rx_nr_enable_ex:{},{on},{stage};", args.first().unwrap_or(&"0")))
        }
        // rx_anf_enable:receiver[,bool]; -- same bare-query-or-set
        // pattern as rx_nb_enable/rx_nr_enable above. No _ex/stage
        // concept -- ANF (see DemodParams::anf's doc comment) has no
        // multi-stage equivalent, unlike NB/NR.
        "rx_anf_enable" => {
            let recv = args.first().unwrap_or(&"0");
            match args.get(1) {
                Some(v) => {
                    let on = v.trim().eq_ignore_ascii_case("true");
                    demod_params.lock().unwrap().anf = on;
                    Some(format!("rx_anf_enable:{recv},{on};"))
                }
                None => {
                    let on = demod_params.lock().unwrap().anf;
                    Some(format!("rx_anf_enable:{recv},{on};"))
                }
            }
        }
        // rx_apf_enable:receiver[,bool]; -- the CW Audio Peak Filter
        // (DemodParams::apf), set or asked as rx_anf_enable above. As
        // Thetis's (TCIServer.cs handleRxApfEnable) it can be on in any
        // mode but only runs in CW.
        "rx_apf_enable" => {
            let recv = args.first().unwrap_or(&"0");
            if let Some(on) = args.get(1).and_then(|v| v.trim().to_ascii_lowercase().parse::<bool>().ok()) {
                demod_params.lock().unwrap().apf = on;
            }
            Some(format!("rx_apf_enable:{recv},{};", demod_params.lock().unwrap().apf))
        }
        // agc_auto_ex:receiver[,bool]; -- Auto AGC (DemodParams::agc_auto),
        // set or asked as rx_apf_enable above. Thetis's TCI server has no
        // such command; this is ThetisLink's name for it.
        "agc_auto_ex" => {
            let recv = args.first().unwrap_or(&"0");
            if let Some(on) = args.get(1).and_then(|v| v.trim().to_ascii_lowercase().parse::<bool>().ok()) {
                demod_params.lock().unwrap().agc_auto = on;
            }
            Some(format!("agc_auto_ex:{recv},{};", demod_params.lock().unwrap().agc_auto))
        }
        // rx_nf_enable:receiver[,bool]; -- TNF, the manual notches' master
        // switch, which is every receiver's: as Thetis's handleRxNfEnable
        // (TNFActive), whichever receiver it names.
        "rx_nf_enable" => {
            let recv = args.first().unwrap_or(&"0");
            if let Some(on) = args.get(1).and_then(|v| v.trim().to_ascii_lowercase().parse::<bool>().ok()) {
                crate::spectrum::set_tnf(on);
            }
            Some(format!("rx_nf_enable:{recv},{};", crate::spectrum::tnf()))
        }
        // rx_bin_enable:receiver[,bool]; -- same bare-query-or-set
        // pattern as rx_anf_enable above. See DemodParams::binaural's
        // doc comment for what this actually controls.
        "rx_bin_enable" => {
            let recv = args.first().unwrap_or(&"0");
            match args.get(1) {
                Some(v) => {
                    let on = v.trim().eq_ignore_ascii_case("true");
                    demod_params.lock().unwrap().binaural = on;
                    Some(format!("rx_bin_enable:{recv},{on};"))
                }
                None => {
                    let on = demod_params.lock().unwrap().binaural;
                    Some(format!("rx_bin_enable:{recv},{on};"))
                }
            }
        }
        // rit_offset:receiver,value; -- see RadioSession::rit_enabled's
        // doc comment. Clamped to +-9999 Hz, matching main.rs's own UI
        // clamp for this value.
        "rit_offset" => {
            let v = args.get(1)?.trim().parse::<f64>().ok()?;
            let v = v.round().clamp(-9999.0, 9999.0) as i32;
            rit_offset_hz.store(v, Ordering::Relaxed);
            Some(format!("rit_offset:{},{};", args.first().unwrap_or(&"0"), v))
        }
        // rit_enable:receiver,bool;
        "rit_enable" => {
            let v = args.get(1)?.trim().eq_ignore_ascii_case("true");
            rit_enabled.store(v, Ordering::Relaxed);
            Some(format!("rit_enable:{},{};", args.first().unwrap_or(&"0"), v))
        }
        // xit_offset:receiver,value;
        "xit_offset" => {
            let v = args.get(1)?.trim().parse::<f64>().ok()?;
            let v = v.round().clamp(-9999.0, 9999.0) as i32;
            xit_offset_hz.store(v, Ordering::Relaxed);
            Some(format!("xit_offset:{},{};", args.first().unwrap_or(&"0"), v))
        }
        // xit_enable:receiver,bool;
        "xit_enable" => {
            let v = args.get(1)?.trim().eq_ignore_ascii_case("true");
            xit_enabled.store(v, Ordering::Relaxed);
            Some(format!("xit_enable:{},{};", args.first().unwrap_or(&"0"), v))
        }
        // trx:receiver,state,source; -- source (arg3) is optional, per
        // spec section 4.2: "tci" means take TX audio from the TCI
        // audio stream; mic1/mic2/micPC/ecoder2 mean take it from that
        // input instead. Stored in tci_wants_mic (true only for an
        // explicit non-tci source) -- see that field's doc comment in
        // radio.rs for why an absent arg3 deliberately does NOT disable
        // tci_tx_audio the way a strict reading of "signal is always
        // taken from the microphone... unless TCI is specified" would
        // suggest: TCI Remote, the one client this project's TX-audio
        // path is confirmed working against, never sends arg3 at all.
        "trx" => {
            let want_on = matches!(args.get(1), Some(&"true") | Some(&"1"));
            let allowed = !want_on
                || crate::tx_frequency_allowed(
                    tx_frequency_hz.load(Ordering::Relaxed),
                    allow_out_of_band_tx.load(Ordering::Relaxed),
                );
            if allowed {
                mox.store(want_on, Ordering::Relaxed);
            }
            if let Some(source) = args.get(2) {
                tci_wants_mic.store(!source.eq_ignore_ascii_case("tci"), Ordering::Relaxed);
            } else {
                tci_wants_mic.store(false, Ordering::Relaxed);
            }
            // Echoes the ACTUAL resulting state, not blindly the
            // request -- if refused, `on` stays false here so the
            // client doesn't believe it successfully keyed.
            let on = allowed && want_on;
            Some(format!("trx:{},{};", args.first().unwrap_or(&"0"), on))
        }
        // audio_start:receiver; / audio_stop:receiver; -- receiver index
        // itself is ignored (only the primary receiver is ever exposed
        // here, see this file's module note), so there's nothing to
        // distinguish.
        //
        // BUG FIX: these used to return None (no reply) on the theory
        // that they're fire-and-forget commands, not requests -- true
        // for rustyHPSDR's own TCI server (confirmed working against
        // TCI Remote, which has no audio_start handler at all and never
        // replies to iq_start either). WSJT-X's own TCI client is
        // stricter: a real report of "TCI Audio could not be switched
        // on" after WSJT-X sends audio_start is consistent with it
        // waiting for the same echoed confirmation every OTHER command
        // here already sends (vfo/modulation/trx all echo back what was
        // set) and giving up without one. Echoing the command back,
        // matching that existing convention, costs nothing for clients
        // that don't need it (TCI Remote/rustyHPSDR ignore replies to
        // commands they didn't ask a question with).
        "audio_start" => {
            // Discard whatever backlog the broadcaster already queued
            // into this sink before this client asked to start
            // streaming (it fills every registered sink unconditionally
            // -- see ClientAudioIqSink's doc comment) -- otherwise the
            // first send below replays stale, non-real-time audio
            // instead of starting fresh from now. Same reasoning as
            // iq_start's own identical clear.
            //
            // Only on the off->on transition, NOT on every audio_start
            // (a real client can send this more than once in a row
            // while already streaming, e.g. TCI Remote Compactor as
            // part of its own connect sequence, not just as an error
            // retry -- see iq_start's own identical guard for the full
            // story of why re-clearing on a repeat send is itself a
            // bug, not just redundant).
            if !*audio_streaming {
                sink.audio.lock().unwrap().clear();
            }
            *audio_streaming = true;
            Some(format!("audio_start:{};", args.first().unwrap_or(&"0")))
        }
        "audio_stop" => {
            *audio_streaming = false;
            Some(format!("audio_stop:{};", args.first().unwrap_or(&"0")))
        }
        // audio_stream_samples:n; -- the samples per audio message, both
        // RX audio and the TX audio asked for, AUDIO_STREAM_SAMPLES_MIN to
        // MAX_AUDIO_SAMPLES_PER_MESSAGE. As Thetis: anything else is
        // ignored, and the reply is the size in use either way.
        "audio_stream_samples" => {
            let n = args.first().and_then(|a| a.trim().parse::<usize>().ok());
            if let Some(n) = n.filter(|n| (AUDIO_STREAM_SAMPLES_MIN..=MAX_AUDIO_SAMPLES_PER_MESSAGE).contains(n)) {
                *audio_samples = n;
            }
            Some(format!("audio_stream_samples:{audio_samples};"))
        }
        // iq_start:receiver; / iq_stop:receiver; -- same reasoning as
        // audio_start/stop above.
        "iq_start" => {
            // BUG FIX: a real report of the spectrum/waterfall showing
            // ~1s of garbled/compressed data right after connecting
            // (via TCI Remote Compactor) traced back to this same
            // backlog-accumulation mechanism the oversized-frame bug
            // above came from: the broadcaster fills this sink from the
            // moment the client connects, regardless of iq_streaming,
            // so by the time a client finishes its setup handshake and
            // finally sends iq_start, the sink can already hold a
            // second or more of stale IQ data queued up while nobody
            // was listening. Chunking (above) fixed the disconnect that
            // backlog caused, but still played the whole stale backlog
            // back-to-back once chunked -- a client's spectrum/
            // waterfall has no way to know that burst isn't real-time,
            // so it renders wrong until real-time data catches up.
            // Clearing here means streaming starts from "now" instead.
            //
            // FURTHER BUG FIX: only clear on the off->on transition, not
            // on every iq_start -- a real client can legitimately send
            // this more than once in a row while already streaming
            // (part of Compactor's own normal connect sequence, not
            // just the error-retry case this file already documents
            // elsewhere). Clearing unconditionally on a repeat send
            // discarded a live, already-flowing stream right as it
            // started, producing exactly the reported symptom: a short
            // burst, a gap (the re-clear), another burst, then correct
            // -- two false starts instead of one clean one.
            if !*iq_streaming {
                sink.iq.lock().unwrap().clear();
            }
            *iq_streaming = true;
            Some(format!("iq_start:{};", args.first().unwrap_or(&"0")))
        }
        "iq_stop" => {
            *iq_streaming = false;
            Some(format!("iq_stop:{};", args.first().unwrap_or(&"0")))
        }
        _ => None,
    }
}

// BUG FIX: these were uppercase ("USB" etc). Confirmed via WSJT-X's own
// TCITransceiver.cpp (Transceiver/TCITransceiver.cpp, Cmd_Mode handler):
// it only lowercases an incoming modulation value when `device:` was
// exactly "Thetis" or "ExpertSDR3" (an internal ESDR3/HPSDR flag pair
// set from the Cmd_Version handler) -- any other device string (this
// project sends "hpsdr-rs") takes the plain `mode_ = args.at(1);`
// branch, no case-folding. Meanwhile WSJT-X's own OUTGOING/desired mode
// (`map_mode()`) is unconditionally lowercase ("usb" etc). If this
// project's own CONNECT-TIME handshake sent uppercase, WSJT-X's
// internal `mode_` would end up uppercase while its `requested_mode_`
// stays lowercase -- guaranteeing a mismatch the moment Tune/TX starts,
// which triggers WSJT-X's own confirmed race-prone blocking mode-set
// exchange (do_frequency, TCITransceiver.cpp ~line 1155) and a real
// chance of "TCI failed set mode". Sending lowercase everywhere (this
// project's own handshake, heartbeat, and command replies) means
// WSJT-X's `mode_` already matches `requested_mode_` before Tune is
// ever pressed, avoiding that exchange entirely rather than trying to
// win its race.
fn mode_to_tci(mode: Mode) -> &'static str {
    match mode {
        Mode::Lsb => "lsb",
        Mode::Usb => "usb",
        Mode::Dsb => "dsb",
        // As Thetis (TCIServer.cs sendMode, with its "CWL/CWU becomes CW"
        // option off, the default): the sideband, not plain CW.
        Mode::Cwl => "cwl",
        Mode::Cwu => "cwu",
        Mode::Fmn => "nfm",
        Mode::Wfm => "wfm",
        Mode::Am => "am",
        Mode::Digu => "digu",
        Mode::Digl => "digl",
        Mode::Sam => "sam",
        Mode::Drm => "am",
        Mode::Spec => "usb",
    }
}

/// A client's mode, at `freq_hz`. Plain CW (which some clients send)
/// takes the sideband Settings -> Network's "Plain CW means" gives (see
/// spectrum::PLAIN_CW; by band, the default, is CWL below 10 MHz and CWU
/// from 10 MHz up, as Thetis's "CW becomes CWU above 10 MHz" option) and
/// CWR the other one.
fn tci_to_mode(s: &str, freq_hz: u64) -> Option<Mode> {
    let (cw, cw_reverse) = crate::spectrum::plain_cw_modes(freq_hz);
    match s.to_uppercase().as_str() {
        "LSB" => Some(Mode::Lsb),
        "USB" => Some(Mode::Usb),
        "DSB" => Some(Mode::Dsb),
        "CWL" => Some(Mode::Cwl),
        "CWU" => Some(Mode::Cwu),
        "CW" => Some(cw),
        "CWR" => Some(cw_reverse),
        "NFM" | "FM" => Some(Mode::Fmn),
        "WFM" => Some(Mode::Wfm),
        "AM" => Some(Mode::Am),
        "DIGU" | "PKTUSB" => Some(Mode::Digu),
        "DIGL" | "PKTLSB" => Some(Mode::Digl),
        "SAM" => Some(Mode::Sam),
        _ => None,
    }
}

/// For the initial state push's agc_mode field -- lowercase, matching
/// Thetis's own "normal" example (this project has no confirmed spec
/// list of valid agc_mode strings beyond that one sample, so this just
/// mirrors this project's own Agc variant names in the same casing
/// convention rather than guessing at Thetis-specific names).
fn agc_to_tci(agc: Agc) -> &'static str {
    match agc {
        Agc::Off => "off",
        Agc::Long => "long",
        Agc::Slow => "slow",
        Agc::Medium => "medium",
        Agc::Fast => "fast",
    }
}

/// For the initial state push's rx_volume field -- TCI reports gain in
/// dB (see Thetis's own "-14.42" example), but this project's own gain
/// is a linear amplitude multiplier (see spectrum.rs's DemodParams::gain
/// doc comment), same as the main window's Audio Gain slider before its
/// own dB conversion. Standard 20*log10 amplitude-to-dB, floored well
/// below audible rather than propagating -infinity for a exactly-zero
/// gain.
fn gain_to_tci_db(gain: f32) -> f32 {
    if gain <= 0.0001 { -100.0 } else { 20.0 * gain.log10() }
}

#[cfg(test)]
mod backlog_trim_tests {
    use super::*;

    const MS: usize = TCI_AUDIO_SAMPLE_RATE as usize / 1000;

    /// The queue level after each send, every 20 ms for `secs`: what
    /// BacklogTrim leaves, and the pairs it dropped in all.
    fn run(level_ms: impl Fn(usize) -> usize, secs: usize) -> (usize, usize) {
        let mut trim = BacklogTrim::new();
        let start = Instant::now();
        let mut q: VecDeque<u8> = VecDeque::new();
        let mut dropped = 0;
        let mut offset = 0; // pairs dropped so far shift the level down
        for k in 0..secs * 50 {
            let want = (level_ms(k) * MS).saturating_sub(offset);
            q.resize(want, 0);
            let n = trim.after_send(&mut q, start + Duration::from_millis(20 * k as u64));
            dropped += n;
            offset += n;
        }
        (q.len(), dropped)
    }

    #[test]
    fn a_standing_queue_is_cut_back_once() {
        // 290 ms standing, with 20 ms of jitter on top.
        let (left, dropped) = run(|k| 290 + (k % 3) * 10, 10);
        assert_eq!(dropped, 250 * MS, "dropped {} ms", dropped / MS);
        assert!(left <= 60 * MS, "{} ms left", left / MS);
    }

    #[test]
    fn normal_jitter_is_left_alone() {
        // Swinging between 2 and 95 ms, as a bursty producer does.
        let (_, dropped) = run(|k| if k % 4 == 0 { 2 } else { 95 }, 10);
        assert_eq!(dropped, 0);
        // High most of the time, but low once in each window: not standing.
        let (_, dropped) = run(|k| if k % 90 == 0 { 10 } else { 400 }, 10);
        assert_eq!(dropped, 0);
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use crate::spectrum::SpectrumDisplay;

    /// A real TCI server and a WebSocket client asking for the remote
    /// extensions (docs/remote-protocol.md): the hello reply, spectrum
    /// rows and IMA-ADPCM audio arrive, and TCI's float audio doesn't.
    #[test]
    fn a_client_gets_the_extension_streams() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let tci_audio_out = Arc::new(Mutex::new(VecDeque::new()));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&tci_audio_out),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-remote-test.log")),
        )
        .unwrap();
        let display = Arc::new(Mutex::new(SpectrumDisplay {
            spectrum: (0..1024).map(|i| -120.0 + (i % 50) as f32).collect(),
            meter_db: -73.0,
            revision: 1,
            ..Default::default()
        }));
        server.set_display(Arc::clone(&display));

        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        }
        ws.send(Message::Text("hpsdr_hello:1;hpsdr_spectrum:256,10;hpsdr_audio:adpcm,24000;".into())).unwrap();

        let (mut hello, mut spectrum, mut adpcm, mut float_audio) = (false, 0, 0, 0);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            match ws.read() {
                Ok(Message::Text(t)) if t.contains("hpsdr_hello:1,spectrum,adpcm") => {
                    hello = true;
                    // Now the client is set up: a second of audio, and a
                    // newer display row every so often.
                    let tone = (0..48_000).map(|i| {
                        let v = 0.2 * (2.0 * std::f32::consts::PI * 800.0 * i as f32 / 48_000.0).sin();
                        (v, v)
                    });
                    tci_audio_out.lock().unwrap().extend(tone);
                }
                Ok(Message::Binary(b)) => {
                    let (header, payload) = hpsdr_proto::Header::decode(&b).unwrap();
                    match header.msg_type {
                        hpsdr_proto::TYPE_SPECTRUM => {
                            let f = hpsdr_proto::spectrum::SpectrumFrame::decode(&header, payload).unwrap();
                            assert_eq!((f.points.len(), f.centre_hz, f.span_hz, f.meter_dbm), (256, 7_100_000, 192_000, -73.0));
                            spectrum += 1;
                        }
                        hpsdr_proto::TYPE_ADPCM_AUDIO => {
                            assert_eq!((header.sample_rate, header.length), (24_000, 480));
                            adpcm += 1;
                        }
                        hpsdr_proto::TYPE_RX_AUDIO => float_audio += 1,
                        _ => {}
                    }
                }
                _ => {}
            }
            display.lock().unwrap().revision += 1;
        }
        // Counted as a remote client (the main window's Web indicator)
        // while connected, and not once it's gone.
        assert_eq!(server.remote_clients(), 1);
        drop(ws);
        let gone = Instant::now();
        while server.remote_clients() != 0 && gone.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(server.remote_clients(), 0);
        server.stop();
        println!("spectrum {spectrum}, adpcm {adpcm}, float audio {float_audio}");
        assert!(hello);
        assert!(spectrum >= 5, "{spectrum} spectrum rows");
        assert!(adpcm >= 45, "{adpcm} audio blocks of the 50 in a second");
        assert_eq!(float_audio, 0);
    }

    /// A remote client keys, its microphone's ADPCM blocks reach the
    /// transmitter's audio queue at 48 kHz, and going away unkeys.
    #[test]
    fn a_client_transmits_and_unkeys_when_it_goes() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mox = Arc::new(AtomicBool::new(false));
        let tci_tx_audio = Arc::new(Mutex::new(VecDeque::with_capacity(24_000)));
        let cw_keyer = Arc::new(crate::radio::CwKeyerAtomics::default());
        cw_keyer.live.rate.store(48_000, Ordering::Relaxed);
        cw_keyer.hang_time_ms.store(0, Ordering::Relaxed);
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(14_200_000)),
            Arc::new(AtomicU64::new(14_200_000)),
            Arc::new(AtomicU32::new(14_200_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::clone(&mox),
            Arc::new(AtomicU32::new(14_200_000)),
            // Allowed anywhere, so the test doesn't depend on band tables.
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::clone(&tci_tx_audio),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::clone(&cw_keyer),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-remote-tx-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo {
            available: true,
            remote_allowed: true,
            power_w: 10,
            max_power_w: 100,
            forward_w: 0.0,
            swr: 1.0,
            cw_sending: false,
            cw_speed_wpm: 20,
            ..Default::default()
        });

        // Through the web server with no password: told it can't, and
        // never keys.
        {
            use tungstenite::client::IntoClientRequest;
            let mut request = format!("ws://127.0.0.1:{port}").into_client_request().unwrap();
            request.headers_mut().insert(
                tungstenite::http::HeaderName::from_bytes(crate::web_server::RECEIVE_ONLY_HEADER.as_bytes()).unwrap(),
                "1".parse().unwrap(),
            );
            let (mut ws, _) = tungstenite::connect(request).unwrap();
            if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
                s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            }
            ws.send(Message::Text("hpsdr_hello:1;hpsdr_mox:true;trx:0,true;keyer:0,true;".into())).unwrap();
            let mut heard = String::new();
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                if let Ok(Message::Text(t)) = ws.read() {
                    heard.push_str(&t);
                }
                assert!(!mox.load(Ordering::Relaxed), "a receive-only client keyed the radio");
            }
            assert!(heard.contains("receive_only:true;") && heard.contains("tx_enable:0,false;"), "{heard}");
            assert!(heard.contains("hpsdr_tx:false,"), "{heard}");
        }

        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        }
        ws.send(Message::Text("hpsdr_hello:1;hpsdr_mox:true;".into())).unwrap();
        let keyed_by = Instant::now() + Duration::from_secs(2);
        while !mox.load(Ordering::Relaxed) && Instant::now() < keyed_by {
            let _ = ws.read();
        }
        assert!(mox.load(Ordering::Relaxed), "keyed");

        // Half a second of 16 kHz microphone audio, as the client sends it.
        let mut encoder = hpsdr_proto::adpcm::Encoder::new();
        for _ in 0..25 {
            let header = hpsdr_proto::Header {
                sample_rate: 16_000,
                format: hpsdr_proto::FORMAT_ADPCM,
                codec: hpsdr_proto::CODEC_IMA_ADPCM,
                length: 320,
                msg_type: hpsdr_proto::TYPE_ADPCM_AUDIO,
                channels: 1,
                ..Default::default()
            };
            let mut msg = Vec::new();
            header.encode(&mut msg);
            msg.extend(encoder.encode(&[8000; 320]));
            ws.send(Message::Binary(msg.into())).unwrap();
        }
        let filled_by = Instant::now() + Duration::from_secs(2);
        let has_audio = || tci_tx_audio.lock().unwrap().iter().any(|&s| (s - 8000.0 / 32768.0).abs() < 0.02);
        while !has_audio() && Instant::now() < filled_by {
            let _ = ws.read();
        }
        assert!(has_audio(), "the microphone's audio reached the TX queue");
        assert!(mox.load(Ordering::Relaxed), "still keyed while audio comes");

        drop(ws);
        let gone_by = Instant::now() + Duration::from_secs(2);
        while mox.load(Ordering::Relaxed) && Instant::now() < gone_by {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!mox.load(Ordering::Relaxed), "unkeyed once the client went");

        // CW text from a plain TCI client (no hpsdr_hello): told the
        // speed, and its text queued for main.rs, reserved characters
        // restored.
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        }
        ws.send(Message::Text("modulation:0,cw;cw_macros:0,TEST~ 73;".into())).unwrap();
        let by = Instant::now() + Duration::from_secs(2);
        let mut speed_told = false;
        let mut queued = Vec::new();
        while (!speed_told || queued.is_empty()) && Instant::now() < by {
            if let Ok(Message::Text(t)) = ws.read() {
                speed_told |= t.contains("cw_macros_speed:20;");
            }
            queued.extend(server.take_cw().text);
        }
        assert!(speed_told, "told the CW speed");
        assert_eq!(queued, vec!["TEST, 73".to_string()]);
        drop(ws);

        // Live keying from an hpsdr-remote client, in CW: the first
        // key-down keys the radio and is scheduled the delay ahead on the
        // transmitter's clock, the release 60 ms (2,880 samples) after it;
        // with no hang time the radio unkeys once the clock passes it.
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        }
        let live = &cw_keyer.live;
        live.clock.store(1_000, Ordering::Relaxed);
        ws.send(Message::Text("hpsdr_hello:1;modulation:0,cw;hpsdr_key:5000,true,100;hpsdr_key:5060,false,100;".into()))
            .unwrap();
        let by = Instant::now() + Duration::from_secs(2);
        while live.events.lock().unwrap().len() < 2 && Instant::now() < by {
            let _ = ws.read();
        }
        let start = 1_000 + 100 * 48;
        assert_eq!(live.events.lock().unwrap().iter().copied().collect::<Vec<_>>(), vec![(start, true), (start + 2_880, false)]);
        assert!(mox.load(Ordering::Relaxed) && live.active.load(Ordering::Relaxed), "keyed");
        live.clock.store(start + 2_880 + 10 * 48, Ordering::Relaxed);
        let by = Instant::now() + Duration::from_secs(2);
        while mox.load(Ordering::Relaxed) && Instant::now() < by {
            let _ = ws.read();
        }
        assert!(!mox.load(Ordering::Relaxed) && !live.active.load(Ordering::Relaxed), "unkeyed after the release");
        server.stop();
    }

    /// A plain TCI client asking for 20 ms audio blocks
    /// (audio_stream_samples:960, as Thetis allows) gets RX audio in
    /// blocks that size, and TX audio asked for in them; a size out of
    /// range is ignored, the reply giving the one in use.
    #[test]
    fn a_client_chooses_its_audio_block_size() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let tci_audio_out = Arc::new(Mutex::new(VecDeque::new()));
        let mox = Arc::new(AtomicBool::new(false));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::clone(&mox),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&tci_audio_out),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-block-test.log")),
        )
        .unwrap();
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        }
        ws.send(Message::Text("audio_stream_samples:960;audio_stream_samples:50;audio_start:0;".into())).unwrap();
        let (mut replies, mut rx_blocks, mut chrono) = (Vec::new(), 0, 0);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            match ws.read() {
                Ok(Message::Text(t)) if t.starts_with("audio_stream_samples:") => {
                    replies.push(t.to_string());
                    if replies.len() == 2 {
                        // Set up: half a second of audio, then key.
                        tci_audio_out.lock().unwrap().extend(std::iter::repeat_n((0.1f32, 0.1f32), 24_000));
                        mox.store(true, Ordering::Relaxed);
                    }
                }
                Ok(Message::Binary(b)) => {
                    let (header, payload) = hpsdr_proto::Header::decode(&b).unwrap();
                    match header.msg_type {
                        hpsdr_proto::TYPE_RX_AUDIO => {
                            // length counts floats, both channels.
                            assert_eq!((header.length, payload.len()), (960 * 2, 960 * 2 * 4));
                            rx_blocks += 1;
                        }
                        hpsdr_proto::TYPE_TX_CHRONO => {
                            assert_eq!(header.length, 960);
                            chrono += 1;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        server.stop();
        // The connect handshake announces the default first.
        assert_eq!(&replies[replies.len() - 2..], ["audio_stream_samples:960;", "audio_stream_samples:960;"]);
        assert!(rx_blocks >= 20, "{rx_blocks} RX audio blocks of 960");
        assert!(chrono >= 5, "{chrono} TX audio requests");
    }

    /// Changes made elsewhere -- here, as hpsdr-rs's own window would --
    /// reach a plain TCI client at once, not at the next once-a-second
    /// heartbeat; a value the client itself just set isn't reported back
    /// to it while it's still changing it.
    #[test]
    fn a_client_hears_of_changes_at_once() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mox = Arc::new(AtomicBool::new(false));
        let rx_freq = Arc::new(AtomicU64::new(7_100_000));
        let rit_on = Arc::new(AtomicBool::new(false));
        let requested = Arc::new(AtomicU64::new(7_100_000));
        let params = Arc::new(Mutex::new(DemodParams::default()));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::clone(&requested),
            Arc::clone(&rx_freq),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::clone(&params),
            Arc::clone(&mox),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&rit_on),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-live-test.log")),
        )
        .unwrap();
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        // Reads text messages for `ms`, returning them with when each came.
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    for m in t.split(';').filter(|m| !m.is_empty()) {
                        got.push((m.to_string(), start.elapsed()));
                    }
                }
            }
            got
        };
        let handshake = read_for(&mut ws, 300);
        assert!(handshake.iter().any(|(m, _)| m == "trx:0,false"));

        // The window keys, tunes, turns RIT and squelch on, presses
        // Tune at 30 %, sets the power to 50 W of 100 and turns split on.
        mox.store(true, Ordering::Relaxed);
        rx_freq.store(7_101_000, Ordering::Relaxed);
        rit_on.store(true, Ordering::Relaxed);
        {
            let mut p = params.lock().unwrap();
            p.squelch_enabled = true;
            p.squelch_level = 50.0;
        }
        server.set_tx_info(crate::remote::TxInfo {
            power_w: 50,
            max_power_w: 100,
            tune: true,
            tune_power_percent: 30,
            split: true,
            ..Default::default()
        });
        let got = read_for(&mut ws, 300);
        for want in [
            "trx:0,true",
            "vfo:0,0,7101000",
            "rit_enable:0,true",
            "sql_enable:0,true",
            "sql_level:0,-70",
            "tune:0,true",
            "tune_drive:0,30",
            "drive:0,50",
            "split_enable:0,true",
        ] {
            let at = got.iter().find(|(m, _)| m == want).unwrap_or_else(|| panic!("no {want} in {got:?}")).1;
            assert!(at < Duration::from_millis(100), "{want} after {at:?}");
        }

        // The client tunes itself: the radio's frequency, not yet caught
        // up, isn't reported back to it meanwhile.
        ws.send(Message::Text("vfo:0,0,7102000;".into())).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        rx_freq.store(7_101_500, Ordering::Relaxed);
        let got = read_for(&mut ws, 300);
        assert!(!got.iter().any(|(m, _)| m == "vfo:0,0,7101500"), "{got:?}");
        server.stop();
    }

    /// CW goes out as Thetis has it, CWL or CWU; a client's plain CW
    /// takes the usual sideband for the frequency, CWR the other.
    #[test]
    fn receive_only_refuses_what_transmits() {
        for cmd in ["trx:0,true", "TRX:0,false", "tune:0,true", "drive:0,50", "tune_drive:0,10", "hpsdr_mox:true",
            "hpsdr_key:5000,true,100", "keyer:0,true", "cw_macros:0,CQ", "cw_macros_speed:20", "hpsdr_set:power,10"]
        {
            assert!(transmits(cmd), "{cmd}");
        }
        for cmd in ["trx:0", "drive:0", "vfo:0,0,14074000", "modulation:0,usb", "hpsdr_set:width,2700", "hpsdr_hello:1"] {
            assert!(!transmits(cmd), "{cmd}");
        }
    }

    #[test]
    fn cw_is_cwl_or_cwu() {
        assert_eq!((mode_to_tci(Mode::Cwl), mode_to_tci(Mode::Cwu)), ("cwl", "cwu"));
        assert_eq!(tci_to_mode("CWL", 14_000_000), Some(Mode::Cwl));
        assert_eq!(tci_to_mode("cwu", 7_000_000), Some(Mode::Cwu));
        assert_eq!(tci_to_mode("cw", 7_030_000), Some(Mode::Cwl));
        assert_eq!(tci_to_mode("CW", 14_030_000), Some(Mode::Cwu));
        assert_eq!(tci_to_mode("cwr", 14_030_000), Some(Mode::Cwl));
    }

    /// rx_sensors_enable / tx_sensors_enable, as Thetis: the S-meter
    /// while receiving, mic, power and SWR while transmitting, at the
    /// interval asked for.
    #[test]
    fn a_client_gets_sensors() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mox = Arc::new(AtomicBool::new(false));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::clone(&mox),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-sensors-test.log")),
        )
        .unwrap();
        let display = Arc::new(Mutex::new(SpectrumDisplay {
            spectrum: vec![-120.0, -95.5, -110.0],
            meter_db: -73.0,
            revision: 1,
            ..Default::default()
        }));
        server.set_display(Arc::clone(&display));
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
                        display: &Mutex<SpectrumDisplay>,
                        ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| m.contains("sensors")).map(str::to_string));
                }
                // A fresh reading every 10 ms or so.
                display.lock().unwrap().revision += 1;
            }
            got
        };
        assert!(read_for(&mut ws, &display, 300).is_empty(), "none until asked for");

        ws.send(Message::Text("rx_sensors_enable:true,100;tx_sensors_enable:true,50;".into())).unwrap();
        let got = read_for(&mut ws, &display, 500);
        let rx = got.iter().filter(|m| *m == "rx_sensors:0,-73.0").count();
        assert!((4..=7).contains(&rx), "{rx} rx_sensors in 0.5 s at 100 ms: {got:?}");
        assert!(got.contains(&"rx_channel_sensors:0,0,-73.0".to_string()));
        assert!(got.contains(&"rx_channel_sensors_ex:0,0,-73.0,-73.0,-95.5".to_string()));
        assert!(!got.iter().any(|m| m.starts_with("tx_sensors")), "not while receiving");

        mox.store(true, Ordering::Relaxed);
        server.set_tx_info(crate::remote::TxInfo { forward_w: 50.0, swr: 1.2, mic_db: -20.0, ..Default::default() });
        let got = read_for(&mut ws, &display, 500);
        let tx = got.iter().filter(|m| *m == "tx_sensors:0,-20.0,50.0,50.0,1.2").count();
        assert!((8..=12).contains(&tx), "{tx} tx_sensors in 0.5 s at 50 ms: {got:?}");
        assert!(!got.iter().any(|m| m.starts_with("rx_sensors")), "not while transmitting");

        mox.store(false, Ordering::Relaxed);
        ws.send(Message::Text("rx_sensors_enable:false;".into())).unwrap();
        read_for(&mut ws, &display, 100);
        assert!(read_for(&mut ws, &display, 300).is_empty(), "off again");
        server.stop();
    }

    /// TCI's controls, as Thetis takes them: settings change, questions
    /// are answered, and a change is confirmed once LIVE_HOLD is over;
    /// tune and drive are passed on for main.rs.
    #[test]
    fn a_client_sets_the_controls() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let params = Arc::new(Mutex::new(DemodParams { mode: Mode::Lsb, ..DemodParams::default() }));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::clone(&params),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-controls-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo {
            available: true,
            power_w: 10,
            max_power_w: 200,
            tune_power_percent: 20,
            ..Default::default()
        });
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        read_for(&mut ws, 300);

        // Questions.
        ws.send(Message::Text("drive:0;tune_drive:0;tune:0;volume;agc_mode:0;sql_level:0;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        for want in ["drive:0,5", "tune_drive:0,20", "tune:0,false", "volume:-10.5", "agc_mode:0,off", "sql_level:0,-98"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }

        // Settings.
        ws.send(Message::Text(
            "drive:0,40;tune_drive:0,30;tune:0,true;rx_filter_band:0,-2400,-300;volume:-20;\
             agc_mode:0,fast;agc_gain:0,90;sql_enable:0,true;sql_level:0,-70;"
                .into(),
        ))
        .unwrap();
        let soon = read_for(&mut ws, 300);
        assert_eq!(server.take_power_request(), Some(80), "40 % of 200 W");
        let control = server.take_control();
        assert_eq!((control.tune, control.tune_power_percent), (Some(true), Some(30)));
        let p = *params.lock().unwrap();
        assert_eq!(p.width_hz, 2400.0);
        assert_eq!(p.low_cut_hz, Some(300.0), "the edge nearest the carrier too, as Thetis");
        assert_eq!(p.passband(), (-2400.0, -300.0));
        assert!(server.take_filter_changed(), "the TX filter to follow");
        assert!(!server.take_filter_changed());
        assert!((p.gain - 0.1).abs() < 1e-6, "{}", p.gain);
        assert_eq!((p.agc, p.agc_top_db, p.squelch_enabled, p.squelch_level), (Agc::Fast, 90.0, true, 50.0));
        assert!(!soon.iter().any(|m| m.starts_with("agc_mode")), "not echoed at once: {soon:?}");

        // Confirmed once LIVE_HOLD is over -- with what the radio did:
        // here nothing ran main.rs, so tune stays off.
        let later = read_for(&mut ws, 600);
        for want in [
            "agc_mode:0,fast",
            "agc_gain:0,90",
            "sql_enable:0,true",
            "sql_level:0,-70",
            "volume:-20.0",
            "tune:0,false",
            "rx_filter_band:0,-2400,-300",
        ] {
            assert!(later.iter().any(|m| m == want), "no {want} in {later:?}");
        }

        // APF (this receiver's) and TNF (every receiver's), as Thetis's
        // rx_apf_enable/rx_nf_enable: set, asked, and a bad value ignored.
        ws.send(Message::Text("rx_apf_enable:0,true;rx_nf_enable:0,true;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        for want in ["rx_apf_enable:0,true", "rx_nf_enable:0,true"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }
        assert!(params.lock().unwrap().apf && crate::spectrum::tnf());
        ws.send(Message::Text("rx_apf_enable:0,maybe;rx_nf_enable:0,false;rx_apf_enable:0;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        assert!(got.iter().any(|m| m == "rx_nf_enable:0,false"), "{got:?}");
        assert!(got.iter().filter(|m| *m == "rx_apf_enable:0,true").count() == 2, "{got:?}");
        assert!(!crate::spectrum::tnf());

        // Auto AGC: set and asked; setting agc_gain turns it off.
        ws.send(Message::Text("agc_auto_ex:0,true;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        assert!(got.iter().any(|m| m == "agc_auto_ex:0,true"), "{got:?}");
        assert!(params.lock().unwrap().agc_auto);
        ws.send(Message::Text("agc_gain:0,70;agc_auto_ex:0;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        assert!(got.iter().any(|m| m == "agc_auto_ex:0,false"), "{got:?}");
        assert!(!params.lock().unwrap().agc_auto);
        server.stop();
    }

    /// Receiver 1, as Thetis's RX2: the first extra receiver, when there
    /// is one -- its state live, its own frequency and DSP settings, its
    /// audio and S-meter -- and rx_enable:1 saying whether there is.
    #[test]
    fn a_client_uses_receiver_1() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let params0 = Arc::new(Mutex::new(DemodParams { mode: Mode::Lsb, ..DemodParams::default() }));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::clone(&params0),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-rx2-test.log")),
        )
        .unwrap();
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        // Text messages, and receiver 1's audio blocks (their sizes).
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let (mut text, mut audio1) = (Vec::new(), Vec::new());
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                match ws.read() {
                    Ok(Message::Text(t)) => text.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string)),
                    Ok(Message::Binary(b)) => {
                        let (h, payload) = hpsdr_proto::Header::decode(&b).unwrap();
                        if h.msg_type == hpsdr_proto::TYPE_RX_AUDIO && h.receiver == 1 {
                            audio1.push(payload.len() / 8);
                        }
                    }
                    _ => {}
                }
            }
            (text, audio1)
        };
        let (got, _) = read_for(&mut ws, 300);
        assert!(got.contains(&"trx_count:2".to_string()), "{got:?}");
        assert!(got.contains(&"rx_enable:1,false".to_string()), "{got:?}");

        // The client asks for one: passed on to main.rs (which would open
        // it, as Add Receiver does), and not answered at once.
        ws.send(Message::Text("rx_enable:1,true;".into())).unwrap();
        let (got, _) = read_for(&mut ws, 100);
        assert_eq!(server.take_rx2_requests().enable, Some(true));
        assert!(!got.iter().any(|m| m.starts_with("rx_enable:1")), "{got:?}");

        // An extra receiver is opened.
        let taps = Rx2Taps {
            demod_params: Arc::new(Mutex::new(DemodParams { mode: Mode::Usb, ..DemodParams::default() })),
            audio: Arc::new(Mutex::new(VecDeque::new())),
            iq: Arc::new(Mutex::new(VecDeque::new())),
            display: Arc::new(Mutex::new(SpectrumDisplay {
                spectrum: vec![-120.0, -80.0],
                meter_db: -91.0,
                revision: 1,
                ..Default::default()
            })),
        };
        let state =
            Rx2State { sample_rate_hz: 96_000, frequency_hz: 14_200_000, dds_hz: 14_190_000, ..Default::default() };
        server.set_rx2(Some((taps.clone(), state)));
        // Past LIVE_HOLD, since the client's just sent rx_enable.
        let (got, _) = read_for(&mut ws, 700);
        for want in ["rx_enable:1,true", "vfo:1,0,14200000", "dds:1,14190000", "if:1,0,10000", "modulation:1,usb"] {
            assert!(got.contains(&want.to_string()), "no {want} in {got:?}");
        }
        let at = |m: &str| got.iter().position(|g| g == m).unwrap();
        assert!(at("rx_enable:1,true") < at("vfo:1,0,14200000"), "told it's there first: {got:?}");

        // Tuned, its mode and AGC changed, its audio and S-meter asked for.
        ws.send(Message::Text(
            "vfo:1,0,14210000;modulation:1,cwu;agc_mode:1,fast;rx_filter_band:1,350,850;audio_start:1;\
             rx_sensors_enable:true,100;"
                .into(),
        ))
        .unwrap();
        taps.audio.lock().unwrap().extend(std::iter::repeat_n((0.1f32, 0.1f32), 4096 + 100));
        let (got, audio1) = read_for(&mut ws, 300);
        for want in ["vfo:1,0,14210000", "modulation:1,cwu", "audio_start:1", "rx_sensors:1,-91.0"] {
            assert!(got.contains(&want.to_string()), "no {want} in {got:?}");
        }
        assert_eq!(server.take_rx2_requests().frequency_hz, Some(14_210_000));
        let p1 = *taps.demod_params.lock().unwrap();
        assert_eq!((p1.mode, p1.agc), (Mode::Cwu, Agc::Fast));
        assert_eq!(params0.lock().unwrap().mode, Mode::Lsb, "receiver 0 untouched");
        assert_eq!(p1.width_hz, 500.0);
        assert!(!server.take_filter_changed(), "receiver 1's filter isn't the transmitter's");
        assert_eq!(audio1, vec![2048, 2048], "receiver 1's audio, in blocks, receiver 1 in the header");

        // Its IQ: receiver 1 and its own rate in the header, I and Q in
        // TCI's order (as receiver 0's), none of what came before.
        taps.iq.lock().unwrap().extend(std::iter::repeat_n((9.0f32, 9.0f32), 50));
        std::thread::sleep(Duration::from_millis(50));
        ws.send(Message::Text("iq_start:1;".into())).unwrap();
        let (got, _) = read_for(&mut ws, 100);
        assert!(got.contains(&"iq_start:1".to_string()), "{got:?}");
        taps.iq.lock().unwrap().extend(std::iter::repeat_n((0.25f32, 0.5f32), 600));
        let mut iq1 = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            if let Ok(Message::Binary(b)) = ws.read() {
                let (h, payload) = hpsdr_proto::Header::decode(&b).unwrap();
                if h.msg_type == hpsdr_proto::TYPE_IQ {
                    assert_eq!((h.receiver, h.sample_rate), (1, 96_000));
                    iq1.extend(payload.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())));
                }
            }
        }
        assert_eq!(iq1.len(), 1200, "600 pairs");
        assert!(iq1.chunks(2).all(|p| p == [0.5, 0.25]), "swapped as receiver 0's, nothing stale");
        ws.send(Message::Text("iq_stop:1;".into())).unwrap();

        // Closed again -- asked for by the client, done by main.rs.
        ws.send(Message::Text("rx_enable:1,false;".into())).unwrap();
        read_for(&mut ws, 50);
        assert_eq!(server.take_rx2_requests().enable, Some(false));
        server.set_rx2(None);
        let (got, _) = read_for(&mut ws, 700);
        assert!(got.contains(&"rx_enable:1,false".to_string()), "{got:?}");
        server.stop();
    }

    /// Receiver 1's audio and IQ asked for at connect, before it's open
    /// (ThetisLink does): they flow once it opens, and the client's told
    /// its channel is there (rx_channel_enable:1,0,true), as Thetis does.
    #[test]
    fn receiver_1_audio_asked_for_before_it_opens() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let params = Arc::new(Mutex::new(DemodParams::default()));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::clone(&params),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-rx2-early-test.log")),
        )
        .unwrap();
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let (mut text, mut audio1, mut iq1) = (Vec::new(), 0, 0);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                match ws.read() {
                    Ok(Message::Text(t)) => text.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string)),
                    Ok(Message::Binary(b)) => {
                        let (h, _) = hpsdr_proto::Header::decode(&b).unwrap();
                        if h.receiver == 1 && h.msg_type == hpsdr_proto::TYPE_RX_AUDIO {
                            audio1 += 1;
                        }
                        if h.receiver == 1 && h.msg_type == hpsdr_proto::TYPE_IQ {
                            iq1 += 1;
                        }
                    }
                    _ => {}
                }
            }
            (text, audio1, iq1)
        };
        read_for(&mut ws, 300);
        ws.send(Message::Text("audio_start:1;iq_start:1;".into())).unwrap();
        let (got, _, _) = read_for(&mut ws, 100);
        assert!(got.contains(&"audio_start:1".to_string()) && got.contains(&"iq_start:1".to_string()), "{got:?}");
        assert!(!got.iter().any(|m| m.starts_with("rx_channel_enable:1")), "{got:?}");

        let taps = Rx2Taps {
            demod_params: Arc::new(Mutex::new(DemodParams::default())),
            audio: Arc::new(Mutex::new(VecDeque::new())),
            iq: Arc::new(Mutex::new(VecDeque::new())),
            display: Arc::new(Mutex::new(SpectrumDisplay::default())),
        };
        let state = Rx2State { sample_rate_hz: 96_000, frequency_hz: 14_200_000, dds_hz: 14_190_000, ..Default::default() };
        server.set_rx2(Some((taps.clone(), state)));
        let (got, _, _) = read_for(&mut ws, 200);
        assert!(got.contains(&"rx_channel_enable:1,0,true".to_string()), "{got:?}");
        taps.audio.lock().unwrap().extend(std::iter::repeat_n((0.1f32, 0.1f32), 4096 + 100));
        taps.iq.lock().unwrap().extend(std::iter::repeat_n((0.25f32, 0.5f32), 600));
        let (_, audio1, iq1) = read_for(&mut ws, 300);
        assert_eq!(audio1, 2, "receiver 1's audio, without asking again");
        assert!(iq1 > 0, "and its IQ");
        server.stop();
    }

    /// mute/rx_mute, mon_enable, cw_keyer_speed, rx_step_att_ex and
    /// vfo_swap_ex: settings change or go to main.rs, questions are
    /// answered, the attenuator and the program's own name are reported.
    #[test]
    fn a_client_sets_mute_monitor_speed_attenuator_and_swaps_vfos() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let params = Arc::new(Mutex::new(DemodParams::default()));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::clone(&params),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-more-controls-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo {
            available: true,
            cw_speed_wpm: 22,
            rx_att: Some(crate::remote::RxAtt { db: 10, min_db: 0, max_db: 31 }),
            monitor_volume: 0.5,
            ..Default::default()
        });
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        let got = read_for(&mut ws, 300);
        for want in [
            "rx_step_att_ex:0,10",
            "rx_step_att_enabled_ex:0,true",
            "mute:false",
            "rx_mute:0,false",
            "mon_enable:false",
            "cw_keyer_speed:22",
            "mon_volume:-6.0",
            "rx_balance:0,0,0.00",
            APP_MESSAGE.trim_end_matches(';'),
        ] {
            assert!(got.iter().any(|m| m == want), "no {want} at connect in {got:?}");
        }

        ws.send(Message::Text(
            "rx_mute:0;mon_enable;cw_keyer_speed;rx_step_att_ex:0;mon_volume;rx_balance:0,0;rx_balance:0,1;".into(),
        ))
        .unwrap();
        let got = read_for(&mut ws, 200);
        for want in [
            "rx_mute:0,false",
            "mon_enable:false",
            "cw_keyer_speed:22",
            "rx_step_att_ex:0,10",
            "mon_volume:-6.0",
            "rx_balance:0,0,0.00",
            "rx_balance:0,1,0.00",
        ] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }

        ws.send(Message::Text(
            "rx_mute:0,true;mon_enable:true;cw_keyer_speed:30;rx_step_att_ex:0,20;rx_step_att_ex:1,5;vfo_swap_ex;\
             mon_volume:-20;rx_balance:0,0,20;rx_balance:0,1,-40;"
                .into(),
        ))
        .unwrap();
        read_for(&mut ws, 200);
        assert!(params.lock().unwrap().muted);
        // Thetis's sign: +20 is halfway to the left.
        assert_eq!(params.lock().unwrap().audio_pan, -0.5, "channel 1 (no sub-receiver) ignored");
        let control = server.take_control();
        assert_eq!((control.monitor, control.rx_att_db, control.vfo_swap), (Some(true), Some(20), true));
        assert!((control.monitor_volume.unwrap() - 0.1).abs() < 1e-6, "{:?}", control.monitor_volume);
        assert_eq!(server.take_cw().speed_wpm, Some(30));

        // Receiver 0's mute is the main window's, and mute: is it too.
        ws.send(Message::Text("mute:false;".into())).unwrap();
        read_for(&mut ws, 100);
        assert!(!params.lock().unwrap().muted);

        // Live: a change made in hpsdr-rs reaches the client.
        server.set_tx_info(crate::remote::TxInfo {
            monitor: true,
            rx_att: Some(crate::remote::RxAtt { db: 20, min_db: 0, max_db: 31 }),
            cw_speed_wpm: 30,
            monitor_volume: 1.0,
            ..Default::default()
        });
        let got = read_for(&mut ws, 700);
        for want in ["rx_step_att_ex:0,20", "mon_enable:true", "cw_keyer_speed:30", "mon_volume:0.0", "rx_balance:0,0,20.00"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }
        server.stop();
    }

    /// tx_profiles_ex/tx_profile_ex list and choose Settings -> TX's TX
    /// profiles ("Default" with none saved); tx_filter_band_ex reads and
    /// sets the TX filter, live; setting either is refused from a
    /// receive-only client (transmits).
    #[test]
    fn a_client_chooses_a_tx_profile_and_sets_the_tx_filter() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-tx-profile-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo { available: true, tx_filter: (150, 2700), ..Default::default() });
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        let got = read_for(&mut ws, 300);
        for want in ["tx_profiles_ex:Default", "tx_profile_ex:Default", "tx_filter_band_ex:150,2700"] {
            assert!(got.iter().any(|m| m == want), "no {want} at connect in {got:?}");
        }

        // Profiles saved in hpsdr-rs reach the client, the list first.
        server.set_tx_profiles(crate::remote::TxProfiles {
            names: vec!["Rag chew".to_string(), "DX".to_string()],
            current: "DX".to_string(),
        });
        let got = read_for(&mut ws, 700);
        let list = got.iter().position(|m| m == "tx_profiles_ex:Rag chew,DX");
        let current = got.iter().position(|m| m == "tx_profile_ex:DX");
        assert!(list.is_some() && list < current, "{got:?}");

        ws.send(Message::Text("tx_profiles_ex;tx_profile_ex;tx_filter_band_ex;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        for want in ["tx_profiles_ex:Rag chew,DX", "tx_profile_ex:DX", "tx_filter_band_ex:150,2700"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }

        ws.send(Message::Text("tx_profile_ex:Rag chew;tx_filter_band_ex:-2800,-200;".into())).unwrap();
        read_for(&mut ws, 200);
        let control = server.take_control();
        assert_eq!(control.tx_profile.as_deref(), Some("Rag chew"));
        assert_eq!(control.tx_filter, Some((-2800.0, -200.0)));

        // Nonsense edges are a question.
        ws.send(Message::Text("tx_filter_band_ex:3000,100;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        assert!(got.iter().any(|m| m == "tx_filter_band_ex:150,2700"), "{got:?}");
        assert_eq!(server.take_control().tx_filter, None);

        assert!(transmits("tx_profile_ex:DX") && transmits("tx_filter_band_ex:100,2900"));
        assert!(!transmits("tx_profile_ex") && !transmits("tx_filter_band_ex"));

        // Live: the TX filter changing in hpsdr-rs reaches the client.
        server.set_tx_info(crate::remote::TxInfo { available: true, tx_filter: (-2800, -200), ..Default::default() });
        let got = read_for(&mut ws, 700);
        assert!(got.iter().any(|m| m == "tx_filter_band_ex:-2800,-200"), "{got:?}");
        server.stop();
    }

    /// lock, vfo_lock and vfo_sync_ex, as Thetis without RX2: reported at
    /// connect and live, answered, and set through main.rs; vfo_lock on
    /// another receiver or VFO is ignored.
    #[test]
    fn a_client_locks_and_syncs_the_vfos() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-vfo-lock-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo { available: true, vfo_b_lock: true, ..Default::default() });
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        let got = read_for(&mut ws, 300);
        for want in ["lock:0,false", "vfo_lock:0,0,false", "vfo_lock:0,1,true", "vfo_sync_ex:false"] {
            assert!(got.iter().any(|m| m == want), "no {want} at connect in {got:?}");
        }

        ws.send(Message::Text("lock:0;lock:1;vfo_lock:0,1;vfo_sync_ex;".into())).unwrap();
        let got = read_for(&mut ws, 200);
        for want in ["lock:0,false", "lock:1,true", "vfo_lock:0,1,true", "vfo_sync_ex:false"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }

        ws.send(Message::Text("vfo_lock:0,0,true;vfo_lock:1,0,true;vfo_sync_ex:true;".into())).unwrap();
        read_for(&mut ws, 200);
        let control = server.take_control();
        assert_eq!((control.vfo_a_lock, control.vfo_b_lock, control.vfo_sync), (Some(true), None, Some(true)));
        ws.send(Message::Text("lock:1,false;".into())).unwrap();
        read_for(&mut ws, 200);
        assert_eq!(server.take_control().vfo_b_lock, Some(false));

        // Live.
        server.set_tx_info(crate::remote::TxInfo { available: true, vfo_a_lock: true, vfo_sync: false, ..Default::default() });
        let got = read_for(&mut ws, 700);
        for want in ["lock:0,true", "vfo_lock:0,0,true", "vfo_lock:0,1,false"] {
            assert!(got.iter().any(|m| m == want), "no {want} in {got:?}");
        }
        server.stop();
    }

    /// start; and stop;, as Thetis's Power: stop; at connect when the Power
    /// button is off, start/stop from a client asked of main.rs, and the
    /// state reported live.
    #[test]
    fn a_client_powers_the_radio_on_and_off() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::new(crate::radio::VfoBShared::default()),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-power-test.log")),
        )
        .unwrap();
        server.set_tx_info(crate::remote::TxInfo { available: true, power_off: true, ..Default::default() });
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        let got = read_for(&mut ws, 300);
        let ready = got.iter().position(|m| m == "ready").expect("no ready");
        assert!(got[ready..].iter().any(|m| m == "stop"), "no stop; after ready; at connect in {got:?}");

        ws.send(Message::Text("start;".into())).unwrap();
        read_for(&mut ws, 200);
        assert_eq!(server.take_control().power, Some(true));
        ws.send(Message::Text("stop;".into())).unwrap();
        read_for(&mut ws, 200);
        assert_eq!(server.take_control().power, Some(false));

        // Live, once main.rs has done it.
        server.set_tx_info(crate::remote::TxInfo { available: true, power_off: false, ..Default::default() });
        let got = read_for(&mut ws, 700);
        assert!(got.iter().any(|m| m == "start"), "no live start; in {got:?}");
        server.stop();
    }

    /// Where it transmits, as Thetis reports it: tx_frequency and
    /// tx_frequency_ex -- VFO A, or VFO B with Split, plus XIT, the band
    /// Thetis-style -- live; and split_enable from a client.
    #[test]
    fn a_client_hears_the_tx_frequency() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let vfo_b = Arc::new(crate::radio::VfoBShared::default());
        let xit_on = Arc::new(AtomicBool::new(false));
        let xit_hz = Arc::new(AtomicI32::new(500));
        let mut server = TciServer::start(
            &format!("127.0.0.1:{port}"),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU64::new(7_100_000)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicI64::new(0)),
            Arc::clone(&vfo_b),
            Arc::new(AtomicU32::new(192_000)),
            Arc::new(Mutex::new(DemodParams::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(7_100_000)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(1.0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
            Arc::clone(&xit_on),
            Arc::clone(&xit_hz),
            "Test".to_string(),
            Arc::new(crate::radio::CwKeyerAtomics::default()),
            DebugLog::new(std::env::temp_dir().join("hpsdr-rs-tci-txfreq-test.log")),
        )
        .unwrap();
        server.set_bands(vec![hpsdr_proto::bands::BandInfo {
            name: "40m".to_string(),
            low_hz: 7_000_000,
            high_hz: 7_300_000,
        }]);
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        }
        let read_for = |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, ms: u64| {
            let mut got = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                if let Ok(Message::Text(t)) = ws.read() {
                    got.extend(t.split(';').filter(|m| !m.is_empty()).map(str::to_string));
                }
            }
            got
        };
        let got = read_for(&mut ws, 300);
        for want in ["tx_frequency:7100000", "tx_frequency_ex:7100000,b40m,false,false"] {
            assert!(got.contains(&want.to_string()), "no {want} in {got:?}");
        }

        // Split on, VFO B elsewhere in the band, then XIT.
        vfo_b.frequency_hz.store(7_150_000, Ordering::Relaxed);
        server.set_tx_info(crate::remote::TxInfo { split: true, tx_on_vfo_b: true, ..Default::default() });
        let got = read_for(&mut ws, 100);
        for want in ["split_enable:0,true", "tx_frequency:7150000", "tx_frequency_ex:7150000,b40m,false,true"] {
            assert!(got.contains(&want.to_string()), "no {want} in {got:?}");
        }
        xit_on.store(true, Ordering::Relaxed);
        let got = read_for(&mut ws, 100);
        assert!(got.contains(&"tx_frequency:7150500".to_string()), "{got:?}");

        // A client turns split off: passed on to main.rs.
        ws.send(Message::Text("split_enable:0,false;split_enable:0;".into())).unwrap();
        let got = read_for(&mut ws, 100);
        assert_eq!(server.take_control().split, Some(false));
        assert!(got.contains(&"split_enable:0,true".to_string()), "the question answered: {got:?}");
        server.stop();
    }
}
