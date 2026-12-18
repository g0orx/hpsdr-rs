[← Main Window](02-main-window.md) | [Index](README.md) | [About →](04-about.md)

# Extra Receivers

hpsdr-rs supports multiple simultaneous, independent receivers on radios
that report supporting more than one (Protocol 2 boards, generally, plus
an [RX-888 Mk2](20-rx888-mk2.md) -- up to 8, each an independent software
DDC over the same wideband capture, running in parallel on its own CPU
core). Each extra receiver gets its own window with its own VFO, mode,
filter width, spectrum/waterfall, and settings -- entirely separate from
the main receiver and from each other.

## Adding a receiver

Click **Add Receiver (n/max)**, under **Settings...** at the top of the
main window, to the left of the S-meter. A new
window titled **Receiver N** opens. This button disappears (replaced by
**All N receivers active**) once you've reached the radio's maximum
receiver count.

On a [PureSignal](14-puresignal.md)-capable radio, "max" here is 2 lower
than the radio's full receiver capacity -- PureSignal's two feedback
receivers are reserved for the whole session as soon as you connect,
whether or not PureSignal is actually enabled. If you don't use
PureSignal, uncheck **Reserve receivers for PureSignal** in Settings ->
PureSignal and reconnect to get those two receivers back.

![An extra receiver's own window](images/11-extra-receiver-window.png)

## Finding a receiver window

On a small screen, or with the main window full screen, a receiver's
window can end up hidden behind the main window, or the main window
behind a receiver's. While any extra receiver is open, every receiver
window has a row of buttons, **RX 1** (the main window), **RX 2**,
**RX 3** and so on: in the main window next to **Add Receiver** (in the
compact layout, under **Menu**), and in each extra receiver's window
next to its **Settings...**. The window's own is highlighted. Press
another to bring that window to the front.

On Linux with Wayland (the Raspberry Pi's desktop, and most current Linux
desktops), a program isn't allowed to raise its own windows, so:

- **RX 2**, **RX 3**, ... close that receiver's window and open it again,
  at the same size and with its settings unchanged; it may flicker as it
  does.
- **RX 1** minimizes every extra receiver's window, uncovering the main
  window. Bring each one back with its own button.

On Windows, macOS and X11 the window is simply raised.

## Using an extra receiver window

It behaves like a scaled-down version of the main window: VFO-A/VFO-B
boxes with **A>B**/**B>A**/**A<>B** buttons (same as the main window's own
-- see [Frequency display and tuning](02-main-window.md#frequency-display-and-tuning)
-- but no **Split** button, since extra receivers never transmit; click
either VFO for the frequency keypad, which opens inside this window), with
**CTUN**, **Record** and, while in CW mode, **CW Decode** (see
[CW decoder](02-main-window.md#cw-decode)) in the row underneath, band
and mode rows, **Filter width** (and [**Low cut**](02-main-window.md#bands-and-modes)
in SSB and digital modes) and **Audio gain** sliders (with
[Mute, Pan](02-main-window.md#audio-gain) and
[squelch](02-main-window.md#noiseagc-toggles) next to Audio gain), the
NB/NR/SNB/ANF/APF (in CW)/BIN/AGC/AGC Gain (**Fixed Gain** with AGC
Off) with **Auto**/RIT row -- RIT here
works the same as the
main window's own (see [Transmit controls](02-main-window.md#transmit-controls)),
just always visible rather than tucked into a TX-only row, since it's a
receive-only feature and this window has no XIT (extra receivers never
transmit) -- its own spectrum and waterfall panes with their own
[Zoom/Pan sliders](02-main-window.md#zoom-and-pan) below
the waterfall (click or scroll to tune, same conventions as the main
window, including scrolling over a VFO's digit to step it, though Ctrl+scroll's 10kHz-step tuning gesture isn't available
here), and its own S-meter with a **Settings...** button.

Mute, Pan, APF and Auto AGC are this receiver's own, and saved with it.
The [manual notches](02-main-window.md#manual-notches-tnf) are set from
the main window, and with its **TNF** on they apply to this receiver
too.

Its band buttons have their own [band stack](02-main-window.md#band-stack),
separate from the main window's: press the band it's on to step to the
next of three entries, shown beside its **VFO-A** (e.g. **20m-2**).

Its control rows, from the band row down to the NB/NR/AGC row, fold into
one line with the **«** button at the start of the band row, the same as
the [main window's](02-main-window.md#minimizing-the-control-rows), so
the window can be made shorter; **»** brings them back. Each receiver
remembers its own.

![An extra receiver with its control rows folded: » and 40m, USB, 2700 Hz,
Audio -10 dB under the VFO boxes](images/11-extra-receiver-controls-minimized.png)

**Record** here works exactly like the main window's own [Record
button](02-main-window.md#record) -- its own independent recording of
this receiver's RX audio, landing in the same `recordings` folder,
distinguished from the main receiver's (and any other extra receiver's)
by a `rxN` suffix on the filename (e.g. `hpsdr-rs_<timestamp>_rx1.wav`)
so simultaneous recordings from different receivers never collide.

## Extra receiver Settings

Each extra receiver's **Settings...** opens its own settings window with
three tabs -- **RX**, **Display**, **EQ** -- a subset of the main window's
tabs, since things like Network, Audio (main output only), TX, PA
Calibration, PureSignal, and Diversity are session-wide, not per-receiver:

- **RX** -- sample rate (Protocol 1 boards, and an RX-888, follow the main
  receiver's rate -- see [Settings: RX](15-settings-rx.md#sample-rate)),
  ADC/antenna selection, the same AGC attack/decay/hang/top/slope and
  [S-Meter Cal](15-settings-rx.md#s-meter-cal) and NB threshold controls
  as the main window's RX tab, and its own independent **Output device**
  picker (same device list and fallback behavior as the main window's
  [Output device](05-settings-audio.md) in Settings → RX) -- so this receiver can play to a
  different device than the main receiver. **Send audio to radio** mixes
  this receiver into what the radio plays on its own speaker or
  headphones, with the main receiver's, at this receiver's Audio gain and
  Pan; its Mute silences it there too. It needs **Send RX audio to radio**
  on in the main window's [Settings: RX](15-settings-rx.md#send-rx-audio-to-radio).
- **Display** -- display range and waterfall palette, same as the main
  window's Display tab (no separate TX range here, since extra receivers
  never transmit).
- **EQ** -- its own independent [graphic equalizer](08-equalizer.md),
  RX-only.

![Extra receiver settings window](images/11-extra-receiver-settings.png)

Every extra receiver's settings persist per radio, the same as the main
window's.

---

[← Main Window](02-main-window.md) | [Index](README.md) | [About →](04-about.md)
