[← Getting Started](01-getting-started.md) | [Index](README.md) | [Extra Receivers →](03-extra-receivers.md)

# Main Window

![Main window overview: 40m LSB, the spectrum and waterfall across the
band with its edges at 7.000 and 7.300 MHz in orange, the S-meter, and
Settings..., Add Receiver, Power and Stop at the top](images/02-main-window-overview.png)

## Frequency display and tuning

The large number near the top, in its own **VFO-A** box, is the current
main VFO frequency, in MHz to the Hz (e.g. 14.074000), with the last 3
digits (the Hz) smaller so the MHz and kHz stand out -- green normally, red while
that VFO is the one actually transmitting (see
[Split](#vfo-a--vfo-b--split) below). Beside **VFO-A**'s label are the band
and [band stack](#band-stack) entry (e.g. **20m-1**) and the **VFO step**
(100 Hz to start with, 1 Hz to 1 MHz, including the FM channel steps
6.25, 12.5 and 25 kHz): what scrolling the spectrum or waterfall, a
[front-panel controller](25-controller.md)'s VFO knob and MIDI's **VFO
Step Up/Down** tune by, landing on multiples of it; MIDI's **VFO Step
Size +/-** actions change it. Each mode remembers its own step, so FM can
tune by channel while SSB and CW keep a small step. FM starts at 5 kHz
the first time, WFM at 100 kHz; other modes start with the step already in use. You can
tune it several ways:

- **Scroll** over a digit of the frequency display: steps that digit up
  or down -- over the 1 kHz digit it moves 1 kHz, over the 10 Hz digit
  10 Hz, and so on. The digit under the mouse is underlined. A step that
  would go past the radio's tuning range stops at its edge.
- **Scroll** over the spectrum/waterfall panes: steps by the **VFO step**
  per notch, landing on multiples of it -- with a 1 kHz step, one notch up
  from 14.074.123 is 14.075.000. Set a small step (10 or 100 Hz) for CW.
  Holding a key gives a fixed step whatever the VFO step is: **Shift**
  100 Hz, or **Alt** 10 Hz (in any mode -- e.g. for fine-tuning a
  digital modem); in CW mode (**CWL**/**CWU**) Shift is 10 Hz.
  Clicking a signal on the spectrum/waterfall in CW mode also centers it in
  the (narrow) CW filter passband rather than at the dial frequency itself,
  using the *exact* frequency under the cursor rather than rounding to the
  nearest kHz the way every other mode's click does -- a CW signal is
  essentially never sitting exactly on a kHz boundary -- see [CW
  Decode](#cw-decode) below.
- **Ctrl + scroll** (or a pinch/zoom gesture) over the spectrum: steps by
  10 kHz per notch normally, or 1 Hz per notch in CW mode -- egui reports
  this as a distinct "zoom" gesture rather than an ordinary scroll, which
  is why it has its own, coarser-by-default step instead of just adding a
  third tier to the plain-scroll steps above.
- **Click** directly on the spectrum or waterfall: retunes straight to the
  clicked frequency -- rounded to the nearest kHz in every mode except CW,
  which uses the exact clicked frequency (see above). A **right-click**
  opens the [notch menu](#manual-notches-tnf) instead.
- **Click** (or tap) the frequency display (VFO-A or VFO-B): opens a small
  popup with an on-screen numeric keypad (plus normal keyboard digit/
  Backspace/Enter/Escape input) to type an exact frequency directly,
  rather than scrolling or clicking a spot on the spectrum. **Enter**
  takes the number in Hz; **Enter kHz** and **Enter MHz** multiply it by
  1,000 or 1,000,000, so 14.074 then **Enter MHz**, or 14074 then
  **Enter kHz**, tunes to 14.074 MHz. The **.** key adds a decimal point;
  on a keyboard, **K** and **M** do the same as the kHz and MHz buttons.
  It retunes at once, clamped to the radio's own tunable range.
  The keypad opens inside the main window, on top of everything there, so
  it can't get lost behind it; drag it by its title, and close it with
  **Cancel**, Escape or its **x**. Clicking a VFO while it's open
  starts it afresh for that VFO. While it's open the spacebar doesn't
  key the transmitter.
- **Click and drag** across the spectrum or waterfall: retunes by however
  far you've dragged, in whichever direction, rather than jumping straight
  to wherever the cursor ends up. With [CTUN](#ctun-click-to-tune) off,
  this grabs and moves the display itself (drag right to bring lower
  frequencies into view, left for higher). With CTUN on, the spectrum
  itself doesn't move (the radio's real tuned frequency stays fixed) --
  instead this drags the CTUN listen point directly, the same direction as
  your cursor, the same way clicking a spot tunes straight to it.

![The frequency-entry keypad](images/02-frequency-entry.png)

### CTUN (Click to Tune)

The **CTUN** button (in its own row in the **VFO-A** box, below **A<>B**/
**Split**) toggles an alternate tuning mode: instead of retuning
the radio's actual hardware oscillator on every click/scroll, the *listen
point* moves within the currently-received passband, and the radio's real
tuned frequency stays fixed. This is useful for quickly browsing around a
band without the radio re-locking/re-settling each time. The CTUN dial is
clamped so the current mode's filter passband always stays fully within the
visible spectrum span.

While CTUN is on, VFO B's **B>A** and **A<>B** buttons (below) move the
CTUN listen point the same clamped way, rather than retuning the radio's
actual hardware oscillator.

### CW Decode

The **CW Decode** button (next to **CTUN**, only shown while actually in
**CWL**/**CWU**) turns a built-in, single-signal CW (Morse) decoder on or
off -- whatever signal is actually tuned in and audible, not a
multi-signal "skimmer". Turning it off both hides its panel beside the
spectrum/waterfall and stops it decoding, so turning it back on starts
decoding fresh from that point rather than revealing a backlog of
whatever was sent while it was off. Already-decoded text stays visible
until you clear it yourself (the panel's own **Clear** button) or
reconnect. Each extra receiver window has its own independent **CW
Decode** button and panel, next to that receiver's own CTUN.

[Settings: CW](06-settings-cw.md) has a **CW Pitch** slider (300-1000 Hz,
600 Hz by default) -- the audio pitch **CWL**/**CWU** centers on,
affecting the RX filter, click-to-tune centering above, and the TX Tune
tone. It's a single setting shared by the main receiver and every extra
receiver (no per-receiver override), since it's really "what pitch do you
want to hear/zero-beat CW at", not a per-receiver hardware setting. That
same tab also configures the radio's internal CW keyer (speed, weight,
sidetone, break-in) and up to 5 saved CW text messages.

### PSK Beacon (QO-100)

The **PSK Beacon** button (next to **CTUN**, shown once a
[transverter](18-xvtr.md#example-qo-100-with-an-lnb) covers 10489.750
MHz) monitors the QO-100 middle beacon -- the 400 bit/s PSK beacon
AMSAT-DL sends from the DK0SB ground station. It decodes the beacon's
text pages and measures exactly where the beacon is, which **Lock LNB**
uses to cancel your LNB's drift.

![QO-100 with the PSK Beacon panel decoding and Lock LNB on](images/02-psk-beacon.png)

It works on the whole received span, not on what you're listening to,
so the main receiver stays free for normal use. The intended setup:

1. Select the QO-100 transverter and tune to about 10489.750 MHz, so the
   beacon is near the middle of the span.
2. Choose a wide sample rate -- e.g. **768 kHz** on an RTL-SDR,
   MSI.SDR or Pluto, which covers the whole narrowband transponder.
3. Turn **CTUN** on and tune around the transponder with it. The radio
   stays put, so the beacon stays in the span.

The beacon just has to be in the span (not within 12 kHz of its edge);
the mode and filter don't matter. It's searched for within 10 kHz of
where the transverter's **LO Offset** and **LO Error** say it should be.

With a span of 768 kHz or more, it first looks for the transponder's
lower and upper CW beacons (10489.500 and 10490.000 MHz). An LNB error
moves all three beacons together but leaves the CW pair exactly 500
kHz apart with the PSK beacon midway, so finding that pattern shows how
far out the LNB is -- however far, as long as both CW beacons are
inside the span -- and the PSK beacon search starts from there. Tune so
you can see both CW beacons on the spectrum. This takes about 2 seconds
when the monitor starts (turn PSK Beacon off and on to run it again,
e.g. after retuning). With a narrower span, or if the CW beacons aren't
found, an LNB more than 10 kHz out needs LO Error set closer by hand
first. Only a signal with the beacon's PSK shape is accepted, so a
stronger CW carrier nearby won't be mistaken for it. While it's
searching, the panel shows the best candidate it has seen and how it
measured up, which helps if it's never found.

The panel beside the spectrum/waterfall shows:

- How far the beacon is from where it's expected, and how fast it's
  drifting -- i.e. your LNB's error. It's measured four times a second.
- **Lock LNB**: corrects that error continuously. Frequencies shown (and
  reported over CAT/rigctl/TCI) stay right as the LNB drifts, and the
  station you're listening to stays put -- the listening point moves
  with the drift, not the radio. **Correction** shows how much is being
  applied. If the beacon is lost, the last correction is held. The
  correction is saved, so after a restart it starts from where it left
  off until the beacon is found again. Turning the lock (or PSK Beacon)
  off takes the correction back out. With CTUN
  off, the radio itself has to be retuned instead, so it's only
  corrected in 10 Hz steps; use CTUN.
- **Frames**: pages received with a good checksum. A page arrives about
  every 25 seconds; each page letter (K, L, M, N, ...) shows its latest
  version, newest first. **Clear** empties the list.
- **CRC errors** (shown once there are any): pages that arrived but
  failed their checksum. On a signal good enough to decode at all these
  should be rare; many of them point at a weak or interrupted signal --
  the [SNR](#s-meter--power-meter) readout in the S-meter, with the
  beacon in the passband, shows how strong it is.
- **»** (top right) minimizes the panel to a narrow strip, giving the
  spectrum and waterfall their width back. The beacon monitor and Lock
  LNB keep running. The strip's dot is green while the beacon is found;
  hover over it for the offset and correction, and click **«** to show
  the panel again. Whether it's minimized is remembered.

Only the beacon's plain (uncoded) frames are decoded. The beacon also
sends FEC-coded frames between them, which aren't decoded yet. It runs
on the main receiver only. If the CW decoder's panel is showing, it
takes the place of this panel, but the beacon monitor and Lock LNB keep
working.

## VFO A / VFO B / Split

![VFO A and VFO B boxes with buttons between them](images/02-vfo-ab.png)

Next to the **VFO-A** box is a second, independent **VFO-B** box -- a
second remembered frequency with no receiver of its own (this app doesn't
receive on two frequencies at once). You can scroll over a digit of VFO-B,
as on VFO-A, to change its stored value directly, or use the buttons between the two boxes:

- **A>B** -- copies VFO A's current frequency (and transverter) into VFO
  B.
- **B>A** -- retunes VFO A to VFO B's frequency and transverter (moving
  the CTUN listen point instead of the real hardware frequency if CTUN is
  on -- see above).
- **Setups** (next to **B>A**) -- save the way the VFOs are set up under
  a name, and get it back with one click. A setup holds VFO A (its
  frequency, transverter, mode and filter width, and with CTUN on both
  where the receiver is parked and where you're listening), VFO B and its
  transverter, and **CTUN**, **Split**, **SAT**, **Duplex**, **PSK
  Beacon** and **Lock LNB** -- for example everything for QO-100. The
  frequencies come back as they were displayed, even if Lock LNB's
  correction has changed since. Type a name and press **Save** (or
  Enter); saving under a name already used replaces it (the button then
  says **Replace**). Click a setup's name to recall it, or **Delete** to
  remove it. Setups are saved per radio, with its other settings.
- **A<>B** -- swaps VFO A and VFO B, transverters included.
- **Split** -- while enabled, transmit uses VFO B's frequency instead of
  VFO A's, while reception continues on VFO A as normal. The box that's
  actually red while transmitting follows whichever VFO is really in use
  -- VFO A normally, VFO B when Split is on -- so the highlight always
  points at what's really going out over the air. So does the spectrum:
  while transmitting it shows the transmitted signal, and its frequency
  scale, band edges and hover readout are centred on the real transmit
  frequency -- VFO B with Split, and including XIT or an FM repeater
  shift. Each band remembers
  Split and Duplex as you left it there: changing band brings them back
  as they were on the new band, and off on a band you've never used them
  on, so Split left on for a 2m repeater doesn't follow you to 40m. VFO B
  itself isn't moved. To have every band change turn them off instead,
  tick **Split off when changing band** in [Settings:
  TX](17-settings-tx.md#split-off-when-changing-band).
- **SAT** -- satellite mode, for working through a transponder. Click to
  cycle Off → **SAT** → **SATR** → Off; switching it on also turns Split
  on. In **SAT**, tuning VFO A moves VFO B by the same amount in the same
  direction, so your transmit frequency follows your receive frequency.
  **SATR** (reverse) moves VFO B the opposite way, for inverting
  transponders where a higher uplink gives a lower downlink. It works
  both ways: scrolling VFO B (or a MIDI VFO B Tune control) moves VFO A
  the same way in SAT, the opposite way in SATR. Only tuning counts:
  B>A, A<>B, typing a VFO A or VFO B frequency, changing band or
  transverter, and Lock LNB corrections leave the other VFO alone. Set up
  VFO B first (e.g. with A>B and then adjust it), then tune with VFO A.
- **Duplex** (next to **CTUN**) -- keep receiving on VFO A while transmitting on VFO B, for
  setups with separate receive and transmit paths, such as QO-100 (hear
  your own signal come back on the downlink). Switching it on also turns
  Split on; switching Split off turns it off. While transmitting, the
  spectrum, waterfall and speaker audio stay on the receiver, and a small
  **TX** spectrum appears below the audio waveform box, showing the TX
  filter (shaded) plus a little either side. TCI's audio stream is still
  muted while transmitting, so a TCI client can't hear itself. During TX
  the receiver's ADC0 still gets **TX ADC0 Attenuation** ([Settings:
  TX](17-settings-tx.md), 20 dB by default, protecting it from the radio's
  own TX leakage); with a genuinely separate receive path, set that to 0
  so the downlink isn't 20 dB weaker while you transmit.
- **Sync** -- keeps VFO B on VFO A's frequency (and transverter): tuning
  either one tunes both. Turning it on turns **Split**, **Duplex** and
  **SAT** off; turning Split on, or locking either VFO, turns it off. It
  can't be turned on while either VFO is locked.
- **Lock** (beside the VFO step in the **VFO-A** box, and in the
  **VFO-B** box) -- stops anything retuning that VFO or changing its
  band: the spectrum and waterfall, scrolling, the keypad, the band
  buttons, MIDI and a [controller](25-controller.md), CAT, rigctl, TCI
  and the web client. VFO A's Lock also stops the mode buttons (and
  MIDI/controller Mode up/down) changing the mode, as Thetis's does;
  CAT, rigctl and TCI can still change it.

Both Locks and Sync are saved with the radio's settings.

### VFO B's transverter

VFO B has its own [transverter](18-xvtr.md), chosen with the selector
next to the **VFO-B** label (shown once any transverter is set up) or
picked automatically when you type a VFO B frequency inside a
transverter's RF range. So on QO-100, VFO A can be on the downlink
transverter (an LNB, LO Offset 9750 MHz) while VFO B is on an uplink one
(e.g. 2400.000-2400.500 MHz, with your upconverter's offset, or 0 for a
radio transmitting at 2.4 GHz directly). Transmitting on VFO B (Split or
Duplex) uses VFO B's transverter for the TX frequency, its **Disable PA**
setting, and its band's TX [Open Collector](12-open-collector.md) outputs
and TX [antenna](12-open-collector.md#settings-antenna). Choosing a transverter keeps
VFO B's frequency if it's inside the new range, otherwise moves it to the
middle of the range. Lock LNB corrections only move VFO B if it's on the
same transverter as VFO A.

## Minimizing the control rows

The **«** button at the start of the band row folds every row from the
band buttons down to rigctl/TCI/CAT -- bands, modes and filter width, the
gains, the noise/AGC row and the status row -- into a single line, giving
the spectrum and waterfall that room. The line shows what's set (band,
mode, filter width, and the audio gain, or **Audio muted** in red); click
**»** to bring the rows back. Everything keeps working while they're
folded away, including MIDI and rigctl/TCI/CAT, and whether they're
minimized is remembered.

![The control rows folded into one line: » and 20m, USB, 2700 Hz,
Audio 30 dB, with MOX directly below](images/02-controls-minimized.png)

## Compact layout (small screens)

For a small screen such as the 7" 800x480 Raspberry Pi display, the compact
layout keeps the VFOs and meter at the top and gives the rest of the window
to the spectrum and waterfall. It's used by itself on a screen smaller than
1000x600, or always or never with Settings → Display → **Layout**
(**Auto**, **Compact** or **Standard**). On a screen that small the window
opens maximized, and the size saved for each radio isn't applied. The control rows
open one at a time from a toolbar of large buttons under the spectrum:

- **Band** (showing the band and [band stack](#band-stack) entry, e.g.
  **20m-1**) -- the band buttons. Press the selected band again to step its
  band stack.
- **Mode** (showing the mode and filter width) -- the modes and **Filter
  width**.
- **Audio** -- Audio gain, Mute, Pan and SQL, and with transmit enabled Mic gain,
  the FM repeater controls, TCI TX gain and TX Power.
- **DSP** -- NB, NR, SNB, ANF, APF (in CW), TNF and BIN, then on a
  second line AGC, AGC Gain with its Auto button, and RX Attenuation.
- **TX** -- the transmit row: Tune, Two Tone, CW messages, RIT and XIT.
- **Menu** -- **Settings...**, **Add Receiver**, **RX 1**, **RX 2** etc. (to
  bring a receiver's window to the front) and **Stop**, CW Decode, PSK
  Beacon and DATV when they apply, and the rigctl/TCI/CAT/Web status and
  **Record**.
- **MOX**, on the right.

Each opens above the toolbar, over the spectrum; press its button again, or
**×**, to close it. A tap on VFO-A or VFO-B opens the frequency
keypad, and dragging the spectrum tunes.

On a narrow screen, such as the 720x1280 Raspberry Pi Touch Display 2 in
portrait, VFO-B moves under VFO-A with the S-meter beside it. The compact
window can be made as small as 520x400 (at 100% UI Scale), so a 720-wide
screen can take a UI Scale of up to about 135%.

When a front-panel controller's or MIDI knob changes a setting whose
control isn't on screen -- in the compact layout, or with the control rows
folded -- its name, new value and a bar show over the spectrum for a
moment, e.g. **AF Gain -12 dB**. RIT and XIT show their offset the same way.

To fill the screen with no title bar, tick **Fullscreen** in
[Settings → Display](16-settings-spectrum.md#fullscreen) (kept for next
time) or press **F11**, or start hpsdr-rs with `--fullscreen`, e.g. `hpsdr-rs --fullscreen` (with the AppImage,
`./hpsdr-rs-*.AppImage --fullscreen`; the other options are in
[Getting Started](01-getting-started.md#command-line-options)). The window size saved for each radio
isn't applied then. Settings opens in its own window over it, no bigger
than the screen, its tabs scrolling when they don't fit. With no title
bar to close the window, there's a **Quit** button under **Power** and
**Stop** (in the compact layout, in **Menu**) and in the Discovery window, and **F11** or the
**Fullscreen** checkbox leaves fullscreen, or goes back to it.

## Bands and modes

One row of band buttons -- **160m, 80m, 60m, 40m, 30m, 20m, 17m, 15m, 12m,
10m, 6m**, plus **2m, 70cm, 23cm** (and **13cm** on a Pluto) on a VHF/UHF-capable board such as an
[RTL-SDR](21-rtl-sdr.md), [MSI.SDR](22-msi-sdr.md) or
[Pluto](24-pluto.md) -- jumps to that band's remembered frequency, mode, and filter
width (or sensible defaults the first time you visit a band). Each band
remembers its own settings independently as you use the app. A band whose
range the connected radio can't actually tune to doesn't get a button at
all -- e.g. HermesLite2 receives up to 38.4MHz, so **6m**
(50-54MHz) is missing on that board. Same filtering applies to Settings
→ PA Calibration's per-band list and to extra receiver windows' own band
row.

An extra **Gen** button (general coverage) always appears after the ham
bands -- it covers the connected radio's *entire* tunable range, for
listening outside the ham allocations (broadcast, utility, WWV, etc.). It
works exactly like a real band otherwise: it remembers its own last
frequency/mode (defaulting to 10.000.000 Hz/AM, WWV/WWVH, the first time
you use it), and lights up as the selected "band" whenever the dial isn't
actually inside one of the ham bands above. Settings → Open Collector and
Settings → Antenna also treat **Gen** as a real, separately-configurable
band row -- see [Settings: Open Collector](12-open-collector.md).

A configured [transverter](18-xvtr.md) (Settings → **XVTR**) appears as an
extra button alongside the band row, showing the real RF frequency (e.g.
2m) while the radio's actual hardware stays tuned to its true IF
underneath -- see [Settings: XVTR](18-xvtr.md) for how to define one.

### Band stack

Each band, **Gen** and each transverter has a stack of three settings.
Pressing the button of the band you're already on steps to the next one,
and round again to the first. Each keeps its own frequency, mode, display
levels, Split/Duplex, FM repeater setup and squelch (**SQL** on/off and
level) as you left it. The band and
the entry you're on are shown beside **VFO-A**, e.g. **20m-1**, **Gen-2**
or a transverter's **144MHz-3**. With **CTUN** on, stepping to an entry
inside the span shown only moves the CTUN frequency, leaving the spectrum
where it is; one outside it recentres the spectrum on it.

The first time you step to them, the second and third of an HF or 6m band
start in its CW and phone segments, e.g. on 20m 14.074 USB, then 14.025 CWU,
then 14.200 USB. On 30m, which has no phone, and 160m, whose first is
already 1.900 LSB, the third is in DIGU instead: 10.140 (FT4) and 1.840
(FT8). On 2m, 70cm and 23cm the third starts at the FM calling frequency
(145.500, 433.500, 1297.500 MHz). On **Gen** and a transverter they start
where you are. A MIDI band button (Band 20m etc.) and a remote client's band
buttons step the stack the same way.

Below that, a row of mode buttons: **LSB, USB, DSB, CWL, CWU, FM, AM, DIGU,
SPEC, DIGL, SAM, DRM, WFM**.

Next to the mode row, **Filter width** sets the demodulator passband width
in Hz (50-5000 Hz, or up to 8000 Hz in FM). Each mode remembers its own last-used width.

In **USB, LSB, DIGU** and **DIGL**, **Low cut** beside it sets the
filter's other edge, the one nearest the carrier, from 0 Hz up to 100 Hz
below the width: e.g. a width of 3000 and a Low cut of 2000 is a
2000-3000 Hz filter for a digital mode. Unless you set it, **USB** and
**LSB** filters start 150 Hz from the carrier and **DIGU** and **DIGL**
at 0 Hz, using the whole audio passband (e.g. for a high-speed modem);
**Default**, shown once you've moved it, goes back to that. Each mode
remembers its own Low cut, as it does its width, and a TCI client's
`rx_filter_band` sets it too. With
[TX Filter](17-settings-tx.md#tx-filter)'s **Use RX filter**, transmit
uses the same edges.

### WFM (broadcast FM)

**WFM** receives FM broadcast stations (88-108 MHz), in stereo, e.g. with
an [RTL-SDR](21-rtl-sdr.md#broadcast-fm). A station is about 200 kHz
wide, far wider than any other mode's filter, so WFM has its own
demodulator and needs a [Sample rate](15-settings-rx.md#sample-rate) of
**192 kHz or more**; below that it's silent and says **WFM needs 192 kHz
or more** beside the mode buttons. Otherwise that spot shows **STEREO**
while the station's 19 kHz stereo pilot is received, or **MONO** (a mono
station, or one too weak for stereo, which fades smoothly to mono). The
passband drawn is the 200 kHz channel; Filter width has no effect. The
[de-emphasis](15-settings-rx.md#wfm-de-emphasis) is set in Settings → RX.
Transmitting while on WFM sends ordinary FM.

## Audio gain

**Audio gain** controls the speaker/headphone volume for the received
audio (this is WDSP's own output gain stage, not your OS/sound-card
volume). The slider reads 0-100% but moves in dB (-100 to +30 dB; hover
over it for the dB), so each step is an equal relative loudness change
across the whole range rather than the low end being too coarse and the
high end too fine on a plain linear scale. **Mic gain** reads the same
way, over -60 to +40 dB, with its dB written beside it rather than on
hover, so it doesn't cover the **Mic** level meter you watch while
setting it. A quiet USB microphone may need +20 dB or more.

Each mode remembers its own Audio gain, as it does its filter width, so
turning FM down doesn't change USB or CW. FM runs without AGC, so at the
same setting it's usually much louder than SSB with AGC Off; set it once
in FM and it stays there. Extra receivers remember theirs separately.

**Mute**, next to the slider, silences the speakers without moving it,
so unmuting comes back at the same level. It's shown in red while on.
The speakers go quiet, and so does the radio's own speaker or headphones
with [Send RX audio to radio](15-settings-rx.md#send-rx-audio-to-radio);
[Record](#record), TCI's audio stream, the waveform display and the CW
decoder all carry on. Mute is saved, so
hpsdr-rs starts muted if you left it muted. Extra receiver windows have
their own.

**Pan**, after Mute, moves the receiver's audio between the left and
right speakers, from **L100** through the centre (**C**) to **R100**.
Double-click it to centre it again. Only what you hear is panned, on
the speakers and on the radio's headphones with **Send RX audio to
radio**; the CW decoder and the waveform display still get the full
audio. Each receiver keeps its own Pan, so with two receivers you can
put one in each ear.

## Noise/AGC toggles

A row of buttons and two sliders:

- **NB** -- click to choose Off, NB or NB2 from a menu (two
  mutually-exclusive noise blanker stages; the threshold both share is
  in Settings → RX). Highlighted while one is on.
- **NR** -- click to choose Off, NR, NR2 or NNR from a menu (three
  mutually-exclusive noise reduction algorithms; NNR is WDSP's built-in
  neural-net noise reduction). Highlighted while one is on. NNR has Standard and Premium models (Settings → RX); in
  CWL/CWU it switches to WDSP's CW-trained models automatically, since
  the voice models treat CW as noise.
- **SNB** -- toggles the Spectral Noise Blanker on/off, independently of NB
  and NR (it can run alongside either).
- **ANF** -- toggles the Automatic Notch Filter on/off, independently of
  NB/NR/SNB. Targets a steady heterodyne/carrier within the passband, not
  broadband noise.
- **BIN** -- toggles binaural ("phasing") RX audio on/off: when on, the
  left and right audio channels genuinely differ (an intentional SDR
  stereo-listening effect), instead of the usual identical L/R. Needs
  headphones or stereo speakers to hear the effect.
- **APF** (only in **CWL**/**CWU**) -- toggles the CW Audio Peak Filter,
  a narrow audio peak on the CW pitch that lifts the signal you're
  listening to above its neighbours and the noise. Its type, tuning,
  bandwidth and gain are in [Settings: CW](06-settings-cw.md#cw-audio-peak-filter-apf).
- **TNF** -- turns the [manual notches](#manual-notches-tnf) on and off;
  hover over it to see how many are set.
- **AGC** -- click to choose Off, Long, Slow, Medium or Fast from a menu,
  as NB and NR. Attack/decay/hang/top/slope for AGC are tuned in
  Settings → RX.
- **AGC Gain** (0.0-140.0 dB) -- right after the AGC button. The same value
  as Settings → RX's **Top** slider, under the name piHPSDR uses for it --
  raises or lowers the AGC's target output level. With AGC **Off** it
  becomes **Fixed Gain** (-20 to +120 dB, starting at +50), the
  receiver's gain with no AGC: raise it for a weak signal, lower it if a
  strong one distorts. Each is kept, so switching AGC on and off doesn't
  change the other. A MIDI AGC Gain control follows the same rule.
- **Auto** (beside AGC Gain) -- automatic AGC, as Thetis's: hpsdr-rs
  measures the noise floor on the spectrum and keeps setting AGC Gain so
  the AGC starts working a set amount above it -- 20 dB to start with,
  changed with **Auto AGC offset** in [Settings:
  RX](15-settings-rx.md#auto-agc-offset). The background noise then stays
  at about the same level as you change band, antenna or attenuation.
  Moving AGC Gain yourself -- with the slider, MIDI, a controller, TCI or
  the web client -- turns Auto off. It's greyed out while AGC is **Off**.
  The noise floor is measured again when you retune by more than a
  little, and takes about 2 seconds to settle.
- **RX Attenuation / RX Gain / RF Gain** -- right after AGC Gain. The
  radio's front-end level; which one appears depends on the radio:
  - **RX Attenuation** (0-31 dB) on most boards: turn it up if strong
    signals overload the front end, back down if signals seem unusually
    weak.
  - **RX Gain** (-12 to +48 dB) on a HermesLite/HermesLite2 over Protocol
    1, which has no step attenuator: positive values add gain, negative
    values attenuate. Lower it if the spectrum looks garbled/overloaded
    on a strong band. Over Protocol 2 a HermesLite2 shows RX Attenuation
    instead.
  - **RF Gain** on an [RTL-SDR](21-rtl-sdr.md#rf-gain) (0-50 dB),
    [MSI.SDR](22-msi-sdr.md#rf-gain) (0-102 dB) or
    [Pluto](24-pluto.md#rf-gain) (0-71 dB).

  Hover over the label for a reminder of what it does.
- **SQL** and its slider (0-100) -- squelch, next to Audio gain (above
  this row). The button turns it on and off; the slider sets how tight it
  is (0 = fully open).
  Which squelch runs depends on the mode:
  - **FM** -- noise squelch: opens when a carrier quiets the receiver
    noise.
  - **LSB/USB/DSB** -- voice squelch: opens on speech, stays closed on
    noise and steady carriers.
  - **AM/SAM** -- carrier-level squelch.

  CW and the digital modes have no squelch (the button is greyed out),
  since it would chop weak signals a decoder could still use. Settings are
  saved and apply to the main receiver.

![Noise and AGC toggle row](images/02-toggle-row.png)

## rigctl / TCI / CAT / Web status badges

Small colored badges show whether the rigctl, TCI, and CAT control servers
and the web client server (configured in Settings → Network) are running:

- Gray -- not running.
- Green -- listening, no client connected (or a PureSignal-specific state
  for the **PS** badge -- see below).
- Red -- a client is currently connected.

**Web** is red while an hpsdr-remote client is connected -- in a browser or
the native client. Those clients connect through TCI, so **TCI** is red as
well.

Hovering a badge shows its address and current state in a tooltip, and for
**Web**, how many remote clients are connected.

If PureSignal is enabled for the session, a **PS** badge also appears: gray
while enabled but not yet correcting, green while actively correcting, with
the current feedback level shown in the tooltip.

## Record

The **Record** button, next to the status badges, saves the RX audio
you're currently hearing to a WAV file -- exactly what the local speaker
plays, including Audio Gain and any noise reduction/blanker/AGC settings
in effect, muted the same way the speaker itself is during transmit. Click
it again (now labeled **Recording**, in red) to stop. A recording carries
on through a sample rate change, into the same file, with a short gap
while the receiver restarts.

Files land in a `recordings` folder alongside this radio's other saved
settings -- `~/.config/hpsdr-rs/recordings/` (Linux),
`%APPDATA%\hpsdr-rs\recordings\` (Windows), or `~/Library/Application
Support/hpsdr-rs/recordings/` (macOS) -- named by when the recording
started plus which receiver it came from, e.g.
`hpsdr-rs_1788972349_main.wav`. Every [extra receiver
window](03-extra-receivers.md) has its own independent **Record** button
too -- its recordings land in the same folder, suffixed `rxN` instead of
`main` (e.g. `hpsdr-rs_1788972349_rx1.wav`), so simultaneous recordings
from different receivers never collide.

## Transmit controls

This row only appears once TX is armed (Settings → TX → **Enable
Transmit**).

By default, TX refuses to key at all outside the defined ham bands (e.g.
while parked on **Gen**) -- the **MOX** button greys out with an
explanatory tooltip, and the same block applies to **TUNE**, **TWO
TONE**, CW text send, and CAT/rigctl/TCI PTT commands. See [Settings:
TX](17-settings-tx.md#allow-tx-outside-ham-bands) for the override, if
you have your own authorization for out-of-band operation.

The controls themselves:

- **MOX** -- toggles transmit on/off. While active it turns red and reads
  **MOX ON**, and a red **TRANSMITTING** label appears.
- **TUNE** -- transmits a steady test tone, centered in the current filter
  passband (in CW, on the CW transmit frequency -- the dial plus or
  minus the CW pitch, where keyed CW goes), at the **Tune Power** set in Settings → TX, in watts (not
  TX Power) -- for safely tuning an antenna or amplifier.
- **TWO TONE** -- transmits a two-tone test signal instead of a steady
  tone, also at Tune Power. This is required (not just an alternative) for
  PureSignal calibration -- see [PureSignal](14-puresignal.md).
- **RIT** (Receiver Incremental Tuning) -- nudges what you actually hear
  without touching VFO A's displayed or logged frequency, useful for
  zero-beating a station that's drifted slightly off frequency without
  moving your own dial.
- **XIT** (Transmitter Incremental Tuning) -- the TX-side equivalent:
  nudges your actual TX frequency without moving VFO A's (or VFO B's, if
  Split is on) displayed frequency.
- **RIT**/**XIT** both: click to toggle on/off; scroll while hovering to
  adjust the offset (Shift for 10 Hz steps, otherwise 100 Hz, clamped to
  ±9,999 Hz) -- the button's own label shows the current offset once it's
  non-zero (e.g. **RIT +250**); **Clear** zeros it. Independent of each
  other and of CTUN -- any combination can be on at once, and neither RIT
  nor XIT ever moves the CTUN listen point or the displayed VFO
  frequency.
- **Spacebar** is a hold-to-talk shortcut for MOX, active whenever no text
  field has keyboard focus.
- **PA OFF** (amber, next to **MOX**) -- shown when the transverter you
  transmit on has **Disable PA** set ([Settings: XVTR](18-xvtr.md)): the
  radio's PA is off and the power meter reads 0 W. Hover over it to see
  which transverter and VFO.

### FM repeaters

In **FM**, the transmit row also has:

- **Shift** -- **-**, **Simplex** or **+**: transmit below, on, or above
  VFO A by the offset next to it, e.g. **-** with 600 kHz for a 2m
  repeater. The TX frequency is shown alongside, and while transmitting
  VFO A shows it too (in red), as a radio does. Split and Duplex take
  precedence, since VFO B names its own TX frequency.
- **Offset** -- this band's repeater offset, in kHz. It starts at the usual
  European offset (10m 100 kHz, 6m 500 kHz, 2m 600 kHz, 70cm 7.6 MHz, 23cm
  6 MHz; none elsewhere), and a changed value is kept for that band or
  transverter (e.g. 5 MHz for 70cm in the US). Drag it or click to type.
- **CTCSS** -- a sub-audible tone sent while transmitting in FM, chosen
  from the 50 standard tones, or off.

Each band remembers its own Shift and CTCSS tone as you left it there,
like Split.

![A 2m repeater on the 2m transverter band: VFO A on 145.625 MHz, FM,
Shift - with a 600 kHz offset, CTCSS 82.5 Hz and TX 145.025000, with PA OFF
beside MOX](images/02-fm-repeater.png)

With transmit enabled, the **Mic gain**, **TCI TX gain** and **TX Power**
(**TX Drive**, in dB, on a [Pluto](24-pluto.md#transmit)) sliders have
their own row under Audio gain, Mute and SQL. A line beneath them has the
**Mic** level meter, and while transmitting the **ALC** readout beside it.

The **Mic** meter shows the peak level of the transmit audio, from the
[TX audio source](17-settings-tx.md#tx-audio-source), after Mic gain: a
bar from -60 to 0 dB below full scale, green, turning yellow at -12 dB
and red at -3 dB, with the level beside it. It works while receiving
too, so you can speak into the mic and set Mic gain before transmitting.
The peak falls back slowly (20 dB a second) so speech peaks can be read.
The same meter is in Settings → TX, as **Mic level**.

**VOX**, beside **MOX**, turns voice-operated transmit on and off: it
transmits while the Mic level reaches the VOX threshold, the line drawn
on the Mic meter while VOX is on. Click or drag on the meter to move the
line. It's off each time hpsdr-rs starts; see
[Settings → TX](17-settings-tx.md#tx-audio-source) for the threshold,
the hang time, anti-VOX and the details.

**Always bench-test into a dummy load at reduced drive before transmitting
into a real antenna.** See the [top-level README](../../README.md) for the
project's current TX verification status.

![Transmitting on 40m: MOX ON, TUNE ON and TRANSMITTING, VFO A in red,
the power meter in place of the S-meter, and the spectrum showing Tune's
tone in the red TX filter](images/02-tx-active.png)

## Spectrum and waterfall

The spectrum pane shows the live signal trace with a shaded band marking
the current filter passband and a vertical line marking the dial frequency
-- blue while receiving, red/orange while transmitting (see
[Settings: Display](16-settings-spectrum.md#while-transmitting) for what
changes about this while Split is in use). Orange vertical lines mark the
amateur band edges in view, or a transverter's own edges while one is in
use ([XVTR](18-xvtr.md#using-a-configured-transverter)). Ten frequency-axis gridlines
span the pane; the label at the very first and last one is skipped (the
gridline itself still draws) since it would otherwise get clipped or hang
off the edge. The waterfall pane below it shows the same signal scrolling
over time, colored by the selected palette (Settings → Display).

Drag the thin divider between the two panes to adjust how much vertical
space each gets.

### Manual notches (TNF)

Right-click the spectrum or the waterfall for the notch menu, which
removes a steady carrier or heterodyne at a frequency you choose -- for
one that **ANF** doesn't catch, or several at once:

- On an empty spot: **Add notch here (200 Hz)** or **Add narrow notch
  here (100 Hz)**. Adding one also turns **TNF** on, so it takes effect
  at once.
- On a notch: its frequency, its **Width** (25, 50, 100, 200, 400 or 800
  Hz), and **Remove this notch**.
- **Remove all notches**, once there are any, and a **TNF (notches on)**
  tick box, the same as the TNF button.

Notches are shown on the spectrum as shaded bands, orange while TNF is on
and grey while it's off. Each stays on its own RF frequency, so it stays
on the carrier as you tune, and the notches apply to every receiver,
extra receivers included. They're saved with the radio's settings.

![Right-clicking an empty spot on the spectrum: Add notch here (200 Hz),
Add narrow notch here (100 Hz) and TNF (notches on)](images/02-notch-add.png)

![A 200 Hz notch at 14.191 MHz, drawn in orange with TNF on](images/02-notch-shown.png)

![Right-clicking the notch: its frequency, Width 25-800 Hz, Remove this
notch, Remove all notches (1) and TNF (notches on)](images/02-notch-menu.png)

A small waveform display sits in the top-right corner of the spectrum
pane -- a quick visual check that audio is actually flowing, and roughly
what level it's at, without needing an external scope. It shows the
output audio while receiving, and while transmitting switches to whatever
is actually feeding TX right now (local mic, TCI, or the radio's own mic,
whichever is currently selected/active). It traces the RMS loudness
envelope over roughly the last half second (not raw min/max peaks, which
tend to render as a solid block for continuous voice), auto-scaled each
frame to the loudest moment in that window so it stays readable regardless
of the Audio Gain slider or mic input level.

### Zoom and Pan

Below the waterfall, **Zoom** (1x-16x, scroll-adjustable like every other
slider in this app) narrows the visible frequency
window symmetrically around the dial frequency (or, with
[CTUN](#ctun-click-to-tune) on, the CTUN listen frequency instead); **Pan**
then shifts that narrowed window left/right within the full receiver
bandwidth (it has no effect at 1x zoom -- there's nothing to pan to when
the full span is already shown). **Reset** returns to 1x/centered.

This is a real resolution increase, not just a visual stretch of the same
data: zooming in actually grows the underlying FFT size, so the spectrum
trace and waterfall genuinely resolve finer detail the further in you
zoom, the same way piHPSDR and rustyHPSDR's own zoom works. The
frequency-axis ticks and band-edge markers track the current Zoom/Pan
too, and clicking or scrolling to tune still targets the actual frequency
under the cursor/zoomed view, not the underlying full span.

## S-meter / power meter

Anchored in the top-right of the window:

- **Receiving**: a classic analog S-meter, S0-S9 in 6 dB steps, with
  +10..+60 over S9 shown in red. If it reads consistently high or low
  against a known reference signal, see Settings → RX's [S-Meter
  Cal](15-settings-rx.md#s-meter-cal) -- it also corrects the
  spectrum/waterfall's own dB scale, not just this numeric reading.
- **Transmitting**: forward/reverse power and SWR, scaled to your
  configured **Max TX Power** (Settings → TX). The needle is red whenever
  you're transmitting at all, and if SWR reaches or exceeds **Max SWR**
  (Settings → TX) at more than 35W, **TX Power** is automatically cut to
  10W to protect the PA -- see [Settings: TX](17-settings-tx.md#max-swr)
  for the full behavior.

In the meter's readout, the S reading is on the left and the **SNR** on
the right:

- **SNR** -- the signal-to-noise ratio in the receive filter: the power
  across the passband against the noise floor either side of it (the
  median, so nearby stations don't count), in the same bandwidth. Tune a
  steady signal into the passband and peak the number, for example the
  QO-100 beacon while aligning a dish or LNB. It's within about 1 dB
  of the true figure. The filter width changes it: the noise grows with
  the bandwidth, so a signal narrower than the filter reads lower in a
  wider one (QO-100's PSK beacon is about 1 kHz wide, so it reads about
  3 dB higher in a 1.2 kHz filter than in 2.4 kHz). Use the same width
  when comparing. It's blank while transmitting, when the passband
  is under 3 pixels wide on the spectrum (zoom in), or when it's too
  close to the edge of the view to see the noise beside it.

Below the meter:

- **Lost packets / Audio gaps** -- shown in orange for a few seconds
  whenever packets from the radio go missing on the way, or the audio runs
  dry and has to restart, with the totals (hover for details; Settings ->
  [About](04-about.md) has the full figures and a Reset). Either one is heard as stuttering audio. Lost packets also make
  the spectrum and waterfall jump. They point to the network (use a cable
  rather than Wi-Fi) or a computer too busy to keep up (try a lower sample
  rate, fewer receivers, or lighter noise reduction). Audio gaps on their
  own point to the sound card or a busy computer. When the counts go up,
  the log records the totals and the UTC time. On Linux, hpsdr-rs asks for a 1 MB
  network receive buffer, but by default Raspberry Pi OS allows only about
  208 KB (the log says what it got). `sudo sysctl -w
  net.core.rmem_max=1048576` raises that limit until the next reboot.
- **No data from the radio** -- shown in red when a network radio has
  been started but nothing at all has arrived from it for 3 seconds. The
  radio was found, so it's on the network, but its receive data isn't
  getting through. The usual cause is a firewall: a Protocol 2 radio
  (ANAN, a G2 running p2app) sends its receive data from ports that
  hpsdr-rs never sends to, which a firewall treats as new incoming
  traffic. The Windows installer allows hpsdr-rs through Windows Firewall
  for every network profile (from 0.18.0); otherwise, or
  with another firewall, allow hpsdr-rs for both private and public
  networks. Also check for a second network connection on the same
  network, such as Wi-Fi as well as a cable, or a VPN. For a Protocol 2
  radio the log says which of the radio's ports did answer. See
  [Quick Start: Found, but no signal](00-quick-start.md#found-but-no-signal).

  It also shows when data that was coming stops for 3 seconds, for
  example when the network goes (a cable out, Wi-Fi off). hpsdr-rs keeps
  trying, and the radio starts again by itself once the network is back,
  with no need to restart hpsdr-rs: a Protocol 2 radio as soon as the
  packets hpsdr-rs keeps sending reach it, a Protocol 1 radio because
  hpsdr-rs starts it again every 3 seconds until data comes. The log says
  when sending or receiving failed, and when it works again.
- **Settings...** opens the [Settings window](11-settings-network.md).
  When a tab doesn't all fit, scroll bars show at its right or bottom edge;
  on a touch screen, drag them or the page itself.
- **Add Receiver (n/max)** adds another independent receiver window (see
  [Extra Receivers](03-extra-receivers.md)) -- hidden once you've reached
  the radio's maximum receiver count, replaced with **All N receivers
  active**.
- **RX 1**, **RX 2**, ... -- while any extra receiver is open, one for
  each receiver window, RX 1 being this one: brings that window to the
  front, for when it's hidden behind the main window (see
  [Extra Receivers](03-extra-receivers.md#finding-a-receiver-window)).

![S-meter](images/02-s-meter.png)

![TX power/SWR meter](images/02-tx-meter.png)

## Power and Stopping

**Power**, beside **Stop** (in the compact layout, beside **Duplex** under
VFO-A, so it's always on screen), switches
the radio on and off without leaving this window -- as Thetis's Power
button. Green means on, red off. Off:

- The radio is told to stop sending, and nothing more is sent to it;
  anything transmitting (MOX, Tune, Two Tone, CW) stops, and nothing can
  key it until it's on again.
- The window, your settings, extra receiver windows and the rigctl, TCI,
  CAT and web servers all stay, with their clients still connected. The
  waterfall says **Power off**.
- Press **Power** again to start the radio, with everything as it was.

A TCI client can do the same with `start` and `stop` (see [Settings:
Network](11-settings-network.md#tci-transceiver-control-interface)), and
Discover's **Start powered off** opens a radio with Power off. Power isn't
available for an [Ozy](19-ozy-usb.md).

The **Stop** button, beside **Power** under **Settings...** and **Add
Receiver** at the top of the window, disconnects from the radio and
returns to the discovery window.

---

[← Getting Started](01-getting-started.md) | [Index](README.md) | [Extra Receivers →](03-extra-receivers.md)
