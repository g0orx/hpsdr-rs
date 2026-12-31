[← Display](16-settings-spectrum.md) | [Index](README.md) | [XVTR →](18-xvtr.md)

# Settings: TX

Open **Settings...** from the main window, then the **TX** tab.

![TX settings tab](images/06-tx-tab.png)

![TX settings tab, scrolled down](images/06-tx-tab-2.png)

> **Transmit is unverified against your radio's actual protocol.**
> Bench-test into a dummy load at reduced drive before ever using a real
> antenna -- see the [top-level README](../../README.md) for what's
> confirmed vs. best-effort in the current build.

## TX Profile

A TX profile is a named set of transmit settings: **Mic gain**, the TX
[equalizer](08-equalizer.md), **Speech Processor** and its
**Compression**, **CESSB** and the **TX Filter** (below) -- e.g. one for
ragchewing and one for contests or DX.

- **TX Profile** -- choose a saved profile to apply it. Once a setting no
  longer matches it, it shows **(changed)**: **Save** stores the changes
  in that profile, and **Delete** removes the profile (leaving the
  settings as they are).
- **New profile name** -- type a name and press **Save As** (or Enter) to
  save the settings as they are now; with the name of an existing
  profile the button says **Replace**.

Profiles are saved per radio. TCI clients can list and choose them too
(`tx_profiles_ex`, `tx_profile_ex`).

## Max TX Power

The ceiling for the **TX Power** slider on the main window, in watts
(1-1000W). Set this to your radio's actual maximum output -- the discovery
protocol reports board *type* (e.g. "Orion2"), not the specific model's
real power rating, so a 100W and a 200W radio of the same board family both
need this set correctly by hand. A sensible per-board default is applied
automatically the first time you connect to a given radio.

## Tune Power

The power, in watts, that **TUNE** and **TWO TONE** transmit at, whatever
**TX Power** is set to -- keep it low for safe antenna and amplifier
tuning. It runs from 1 W to Max TX Power, and can be changed while Tune is
on. A radio new to hpsdr-rs starts at a tenth of Max TX Power (10 W on a
100 W radio, 1 W on a Hermes Lite 2). On a Pluto it's in dB, as its TX
Drive. Saved per radio.

Until 0.17 Tune Power was a percentage of TX Power. A radio set up then
starts at the new default, so check it before tuning.

**Tune on dial frequency** (off by default): Tune's carrier goes out on
the TX dial frequency itself, as on many radios, instead of in the middle
of the TX filter. CW always tunes on its carrier. Saved per radio.

**HL2 ATU Tune support (AH-4)** (Hermes Lite 2 only, off by default):
Tune also asks the HL2 to tune an Icom AH-4 type ATU on its ATU jack. The
HL2 then holds the carrier off for about half a second, and stops it
after about 4 seconds if no ATU answers. Leave it off without such an
ATU, or with an ATU controlled by the IO board: with it on and no ATU,
Tune's power drops to nothing after about 5 seconds. Saved per radio.

## Max SWR

The SWR threshold (1.0-10.0:1, default 3.0:1) above which the main
window's power meter -- shown in place of the S-meter while transmitting
-- turns red, warning of a bad antenna match.

If SWR reaches or exceeds this while actually running more than 35W,
**TX Power** is automatically cut to 10W to protect the PA -- it doesn't
raise itself back up on its own once the match improves, so raise it
back manually when it's safe to.

## TX Tail Delay

Holds MOX/PTT open this many milliseconds (0-1000; 75 ms for a radio
with no saved value) after releasing it -- Tune, Two-Tone, the main
PTT/MOX control, or a remote CAT/rigctl/TCI client. Useful if an external
amplifier or relay needs a moment to settle before the receiver re-opens.

You don't need it to stop the end of a transmission being cut off:
hpsdr-rs keeps the radio keyed after MOX drops until the last of the
audio already in the transmitter has been sent (Tune and Two-Tone stop
at once), and keeps the receiver quiet until then. The tail delay comes
on top of that.

Only delays releasing -- keying up is always immediate. Does **not**
apply to CW keying (break-in and CW text send both have their own
already-tuned timing -- a generic tail here would hold MOX into the start
of the next element at any real WPM) or to disarming **Enable Transmit**
(which always drops MOX immediately, same as it always has).

## TX Delay

After keying, waits this many milliseconds (0-1000; 30 ms for a radio
with no saved value) before sending any RF -- what Thetis calls RF delay. Everything that
switches with PTT -- the radio's own PTT output and T/R relays, and a CAT
serial port's **PTT out** line ([Settings: Network](11-settings-network.md#cat-on-serial-ports))
-- changes over at once, so an amplifier or external relay keyed by them has
time to close before power arrives, instead of switching with RF present
("hot switching").

Nothing is lost: speech, data-mode audio (WSJT-X etc.), Tune and CW sent
by hpsdr-rs all start after the delay, rather than having their start cut
off. The amplifier's manual gives its switching time; 20-50 ms is typical
for a relay. The TX audio is handled in blocks of about 21 ms, so the
delay is rounded up to the next block (100 ms gives about 107 ms). CW from the radio's own internal keyer is made inside the
radio, so it isn't delayed -- use the radio's or amplifier's own settings
for that.

Saved per radio, like TX Tail Delay. **TX Tail Delay** above covers the
other end: keeping the amplifier keyed until the transmission has
finished.

## TX ADC0 Attenuation (standard boards only)

Protects ADC0's front end from this radio's own TX leakage while
transmitting (0-31dB, default 20dB). If you see an **ADC0 Overload**
warning while transmitting, raise this. Not shown on HermesLite/
HermesLite2, which handle RX gain differently. Same underlying value as
[PureSignal](14-puresignal.md)'s **Feedback Attenuation** slider --
adjusting either one changes both.

## Split off when changing band

Off by default: each band comes back with Split and Duplex as you left
them there (see [VFO A / VFO B / Split](02-main-window.md#vfo-a--vfo-b--split)).
Tick it to have every band change turn Split and Duplex off.

## Allow TX outside ham bands

Off by default. While off, hpsdr-rs refuses to key transmit at all
outside the defined ham band allocations -- e.g. while parked on
[**Gen**](02-main-window.md#bands-and-modes), general coverage -- across
every way to key TX: the main window's **MOX**/**TUNE**/**TWO TONE**
buttons (which grey out with a tooltip explaining why), the Spacebar
shortcut, a mapped MIDI Mox/Tune control, CW text send (including the
Kenwood CAT `KY` and rigctl `send_morse` remote equivalents), and CAT
`TX`/rigctl `\set_ptt`/TCI `trx` PTT commands from a client like WSJT-X.
An already-running transmission can always be stopped regardless of this
setting -- only *starting* one out of band is blocked.

Through a [transverter](18-xvtr.md), the radio's own (IF) frequency
isn't what goes out on the air, so instead the RF frequency must be
inside the transverter's own **RF range** -- set that range to the part
of the band you're allowed to transmit in.

Turn this on only if you have your own explicit authorization for
out-of-band operation (MARS/CAP, testing/development, etc.) -- it
doesn't check any regulatory database, it only removes hpsdr-rs's own
safety check. Takes effect immediately, no reconnect needed.

> **Note:** this can't intercept CW sent by a physical key/paddle wired
> directly into the radio's own hardware KEY jack (break-in keying) --
> the radio's own firmware keys the transmitter on its own, with no
> software PTT decision involved at all. This setting only covers
> transmissions this application itself initiates.

## Speech Processor

WDSP's baseband speech compressor -- the equivalent of an RF speech
clipper, raising average transmitted power. Off by default.

**Compression** (0-20dB, default 3dB) sets the compression level in dB
directly, applied live while the checkbox is on.

## CESSB Overshoot Control

Controlled Envelope SSB (CESSB): reduces the overshoot the Speech
Processor's compression introduces, recovering extra average power with
minimal added distortion. Requires **Speech Processor** to be on --
this checkbox stays visible even while Speech Processor is off, but has
no effect until it's turned on too, and greys out to make that
dependency visible.

## TX Filter

**Use RX filter** (the default) transmits through the same passband as
the receive filter set in the main window. Untick it to give the TX
filter its own edges:

- **Low** (0 Hz up to 100 Hz below High) and **High** (500-8000 Hz) --
  the audio edges for USB and DIGU, mirrored for LSB and DIGL. A narrow
  filter high in the audio passband, e.g. 2000-2100 Hz for a digital
  mode, is fine. The two stay at least 100 Hz apart: taking High down
  past Low pushes Low down with it, and Low stops 100 Hz below High, so
  raise High first to take Low above it. AM, DSB and FM use plus and
  minus **High**. CW always uses the RX filter.

Each is a slider, in 10 Hz steps, with **-** and **+** buttons either
side that move it 50 Hz at a time; on a touch screen the buttons are the
easy way to set it exactly. The scroll wheel over a slider moves it 10 Hz.

The TX passband drawn on the spectrum follows it. TCI clients can read
and set it with `tx_filter_band_ex`.

## Enable Transmit

Arms (or disarms) the whole TX signal path -- microphone input, the TX DSP
chain, and the TX-spectrum display. Disarming forces MOX off immediately if
it was active. The PTT row on the main window only appears while this is
enabled.

A watchdog drops MOX if the transmit processing ever stops while
transmitting (a program fault): after 2 seconds the radio unkeys, rather
than staying on the air sending silence. The terminal says
`tx: watchdog: ...` if it happens.

## Microphone: Input device

Under **Microphone**, after Enable Transmit: which of this computer's sound
inputs is the local mic -- **(System Default)**, a USB microphone, or a
virtual cable feeding TX audio from another program. See [Audio
devices](05-settings-audio.md#tx-audio-input-device) for the details.
(It was in an Audio tab of its own before v0.19.0.)

## TX audio source

Chooses where TX audio comes from:

- **Auto** -- TCI client audio while a client is sending it, otherwise
  this computer's local mic (the TX audio input device above). Auto never
  uses the radio's own mic: for that, choose **Radio Mic**.
- **Radio Mic** -- always use the radio's own mic input, ignoring any TCI
  client audio.
- **Local Mic (ignore TCI audio)** -- always use this computer's local
  microphone, ignoring both the radio's mic input and TCI audio. Useful as
  a workaround if a particular TCI client's audio streaming has problems.

**Mic gain**, below the TX audio source, is the same slider as the main
window's: the gain applied to the TX audio, -60 to +40 dB.

**Mic level**, below it, is the same meter as the main window's **Mic**
(see [the main window](02-main-window.md)): the peak level of the
chosen source after Mic gain, while receiving as well as transmitting.
Use it to check that the radio's mic, or the local one, is reaching
hpsdr-rs, and what Radio Mic Boost changes.

**VOX** (voice-operated transmit) transmits while the Mic level reaches
the **Threshold**, and keeps transmitting for the **Hang** time after it
last did, so it doesn't drop out between words. It works in the voice and
digital modes (LSB, USB, DSB, AM, SAM, FM, DIGL, DIGU), not CW, which has
its own break-in. It's the same as the **VOX** button beside MOX in the
main window.

- **Threshold**: -60 to 0 dB, on the Mic level meter's scale (after Mic
  gain), -20 dB to start with, as Thetis. While VOX is on it's marked
  on the meter by a line, and clicking or dragging on the meter moves
  it. Set it above the level the room's noise reaches and below your
  speech.
- **Hang**: 50 to 2000 ms, 500 ms to start with, as Thetis.
- **Anti-VOX** stops the receiver's own sound from the speakers keying
  VOX, as Thetis's. With it on, the mic has to reach the threshold after
  taking away the speakers' level times the anti-VOX **Gain** (-20 to
  +40 dB, +10 dB to start with, as Thetis). Raise the gain if the
  receiver still keys VOX; lower it if your own voice doesn't key it
  while the receiver is loud. It counts what goes to the PC speakers
  (every receiver's) and, with **Send RX audio to radio** on, what goes
  to the radio's own speaker or headphones, so it isn't needed with
  headphones. Off to start with; it and its gain are saved with the
  radio.
- **Unkey guard**: 0 to 1500 ms, 600 ms to start with. For this long
  after a transmission ends, the mic can't key VOX. A radio's mic can
  pick up the radio's own relay click as it goes back to receive, loud
  enough to key VOX again, so that it keys and unkeys over and over
  after you stop talking. Speech that starts within the guard isn't
  sent until it ends. Saved with the radio.

VOX is off each time hpsdr-rs starts, so nothing transmits until you
turn it on; the threshold and hang are saved with the radio. It keeps the
last 60 ms of mic audio while receiving, so the start of the word that
sets VOX off is transmitted rather than lost; the transmitted audio is
that much later throughout. VOX only ends a transmission it started: it
doesn't end one from the MOX button, the spacebar, Tune, a footswitch or
a CAT/TCI client. With a **TX Tail Delay**, speaking again during the
tail after VOX lets go carries on the same transmission, rather than the
radio unkeying at the end of the tail and keying again.

**Radio Mic Boost (20 dB)** adds 20 dB of gain, in the radio, to its own
mic input, for a mic with a low output. It's off to start with, saved per
radio, and has no effect on the local mic or TCI audio. Turn **Mic gain** down
before switching it on, then set it again. It isn't shown for a radio
without the setting, such as a Hermes Lite 2.

**Radio mic input: 3.5 mm / XLR**, on an [ANAN G2](26-anan-g2.md) only,
chooses which of its mic sockets it uses. It starts on 3.5 mm and is
saved per radio.

## FM deviation

The peak deviation when transmitting FM: **5 kHz (wide)**, the default,
for 25 kHz channels and most 2 m repeaters, or **2.5 kHz (narrow)** for
12.5 kHz channels. The CTCSS tone (set next to the mode buttons in FM) is
a fixed share of it: about 455 Hz at 5 kHz and 230 Hz at 2.5 kHz. That
lower figure is too little for many repeaters to decode, so if a
repeater won't open on its tone, check this first.

## Monitor TX Audio

Shown while transmit is enabled. Plays the audio being fed into the
transmitter -- after the TX audio source is chosen, before any
processing -- through this computer's speakers or headphones, to tell
whether a TX audio problem is already in the source (mic or TCI) or comes
later. **Volume** sets how loud the monitor is, without changing what's
transmitted; it's saved per radio. TCI clients can turn it on and set
its level (`mon_enable`, `mon_volume`).

With **Send RX audio to radio** ([Settings: RX](15-settings-rx.md#send-rx-audio-to-radio))
also on, the monitor plays in the radio's own headphones while you
transmit too -- useful on an [ANAN G2](26-anan-g2.md) run from its own Pi,
whose own audio output usually goes nowhere. With the radio's mic as the
source, that monitor is taken straight from the radio's mic samples, so it
doesn't lag behind your voice.

## Radio Mic Connector (Angelia/Orion/Orion2 and G2)

Settings for boards with a shared PTT/mic/bias connector:

- Connector wiring: **PTT on Ring, Mic/Bias on Tip** or **PTT on Tip, Mic/
  Bias on Ring** -- match this to how your microphone/footswitch is
  actually wired.
- **Mic PTT Enabled** -- whether the radio should accept PTT from that
  connector at all.
- **Mic Bias Enabled** -- whether to supply bias voltage for an electret
  mic element.

On every radio, the radio's own PTT input (a footswitch, or the mic's PTT)
keys MOX in every mode, not just CW, as in piHPSDR. Releasing it only
unkeys a transmission it keyed itself, and transmit outside the ham bands
is refused as for the MOX button.

---

[← Display](16-settings-spectrum.md) | [Index](README.md) | [XVTR →](18-xvtr.md)
