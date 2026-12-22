[← PureSignal](14-puresignal.md) | [Index](README.md) | [Display →](16-settings-spectrum.md)

# Settings: RX

Open **Settings...** from the main window, then the **RX** tab.

![RX settings tab](images/04-rx-tab.png)

## Sample rate

Selectable buttons for the receiver's sample rate. Protocol 2 radios offer
**48, 96, 192, 384, 768, 1536** kHz; Protocol 1 radios offer **48, 96, 192,
384** kHz. An [RX-888 Mk2](20-rx888-mk2.md) offers only **96, 192, 384**
kHz -- see that chapter for why. An [RTL-SDR](21-rtl-sdr.md) or [MSI.SDR](22-msi-sdr.md) stick, or a
[Pluto](24-pluto.md), offers **48, 96, 192, 384, 768, 1536** kHz (up to
768 kHz with the MSI.SDR's or Pluto's **Wide stream**), and these can also
[record raw IQ](21-rtl-sdr.md#recording-raw-iq). Changing this briefly interrupts audio/
spectrum while the demod chain restarts (on an RX-888, this also stops
and restarts USB streaming, so it's a bigger interruption than a real
radio's own live rate change, but still brief).

## WFM de-emphasis

**50 µs** (the default; Europe and most of the world) or **75 µs** (North
and South America, South Korea): the treble cut that undoes a broadcast
FM station's pre-emphasis, for [WFM](02-main-window.md#wfm-broadcast-fm).
The wrong one sounds dull or harsh. It's for every receiver and every
radio, and kept for next time.

## ADC and antenna (Protocol 2 only)

On boards with more than one ADC, **ADC** buttons choose which one the
main receiver listens to. If **ADC0** is selected, an **Antenna** row
appears -- **ANT1, ANT2, ANT3** -- since ADC0's antenna selection is shared
across every receiver using it.

## RX attenuation / RX Gain

The **RX Attenuation** / **RX Gain** / **RF Gain** slider is on the
[main window](02-main-window.md#noiseagc-toggles), next to **AGC
Gain**. On an [RTL-SDR](21-rtl-sdr.md), its **Tuner AGC** and direct
sampling options stay here in Settings → RX.

On an [Ozy](19-ozy-usb.md#atlas-clocks), the **Atlas clocks** section
here picks which boards supply the 122.88 MHz clock and 10 MHz
reference. On a Hermes Lite 2, [HL2 clocks](#hl2-clocks) sets up its
CL1 and CL2 jacks.

## HL2 clocks

Shown for a Hermes Lite 2 on Protocol 1, as Thetis's HL2 options:

- **CL1: external 10 MHz reference** -- locks the HL2's clock to a
  10 MHz reference connected to its CL1 jack, a GPS-disciplined
  oscillator for example, so the radio is exactly on frequency. Leave it
  off with nothing connected there: without a reference, the HL2 has no
  clock and can't receive until it's turned off again.
- **CL2 output** -- a clock on the CL2 jack, for other equipment, at the
  frequency set next to it, 1 to 200 MHz (10 MHz to start with).

Both are written to the HL2 as soon as they change, and saved per radio.
With both off, as they start, nothing is sent and the HL2 runs as it
powers up.

## Output device

Where this computer plays RX audio: **(System Default)**, any sound
device (a virtual cable to feed a decoder, for example), or **None (radio
only)**. See [Audio devices](05-settings-audio.md#rx-audio-output-device)
for the details. (It was in an Audio tab of its own before v0.19.0.)

## Send RX audio to radio

A checkbox that routes the demodulated audio back out through the radio's
own local audio jack, in addition to your computer's speakers -- or
instead of them, with the Output device above set to [**None (radio
only)**](05-settings-audio.md#rx-audio-output-device).

The radio gets what the speakers get, in stereo: Audio gain,
[Mute and Pan](02-main-window.md#audio-gain), and binaural. An extra
receiver can be added to it with **Send audio to radio** in its own
[settings](03-extra-receivers.md#extra-receiver-settings); it's mixed in with the main
receiver at its own Audio gain, so with one panned left and the other
right you hear both, one in each ear.

**Swap left and right**, shown under it, sends the right channel first.
Radios don't all play the two channels the same way round, so this
starts as Thetis does: on for Protocol 2 radios other than Hermes,
ANAN-10 and ANAN-100, off for the rest (and on Protocol 1). If Pan comes
out reversed in the radio's headphones, change it; it's saved per radio.

On a HermesLite2 running Protocol 1 with the **HL2+ Audio Codec** option
below left off (the default), this has no effect -- that board's stock
firmware repurposes the same wire bytes for something else, so nothing is
actually sent. Protocol 2 has no such restriction and always works.

### HL2+ Audio Codec (AK4951 add-on board)

Shown only for a HermesLite2 on Protocol 1. A checkbox declaring that
this radio has a real add-on board installed -- one built around an
AK4951 codec, adding PHONES, MIC, and KEY jacks to emulate a standard
HPSDR radio's local audio I/O -- running that board's own dedicated
firmware build. There's no way to detect this automatically, so it has
to be set explicitly, same as piHPSDR-family apps' own equivalent RADIO
menu setting.

Enabling it does two things: lets **Send RX audio to radio** above
actually reach this board, and permanently sets a bit in the radio
command stream that board's gateware uses to recognize the codec is
present. Leave this off on a stock HermesLite/HermesLite2 with no add-on
board -- there's nothing for it to do there.

## AGC tuning

Five sliders fine-tune the AGC curve (the AGC mode itself -- Off/Long/Slow/
Medium/Fast -- is chosen from the main window's AGC menu, not here):

| Slider | Range | Step |
|---|---|---|
| Attack | 1-10 ms | 1 |
| Decay | 0-2000 ms | 25 |
| Hang | 0-2000 ms | 25 |
| Top | 0.0-140.0 dB | 2.0 |
| Slope | 0-100 dB | 2 |

**Hang** acts only in **Long** and **Slow**: **Medium** and **Fast** have
no hang, whatever it's set to. **Attack** is 1-10 ms, the range WDSP
uses (before, the slider went 0-20 ms, and a saved setting outside 1-10
is brought to the nearer end); WDSP keeps **Decay** at least 1 ms.

**Top** is also available directly on the main window as **AGC Gain**
(piHPSDR's name for the same value) -- both control the identical setting.
Its default (80 dB) matches piHPSDR's own -- if AGC-on audio sounds
clipped/distorted, lower this before assuming anything else is wrong.

## Auto AGC offset

How far above the noise floor the AGC starts working while **Auto** is on
beside the main window's [AGC Gain](02-main-window.md#noiseagc-toggles)
(-60 to +60 dB, +20 dB by default, as Thetis's). Auto keeps setting AGC
Gain from the noise floor it measures on the spectrum; a higher offset
gives less gain and a quieter background, a lower one more gain. It's
shared by the main receiver and extra receivers, and saved per radio.

## S-Meter Cal

**S-Meter Cal** (-20.0 to +20.0 dB, default 0.0) is a flat correction
added to both the numeric S-meter reading (main window and every extra
receiver) and the spectrum/waterfall trace's own dB scale -- two genuinely
separate readouts internally, both corrected by this one control. Key a
known reference signal (a calibrated signal generator at a documented
dBm/S-unit level) and adjust until the displayed reading matches. There's
no good universal default to ship instead -- even piHPSDR's own reference
implementation never settled on one for this. Persists per radio, same as
everything else on this tab.

## Frequency calibration

As Thetis's (Setup → General → Calibration), for the openHPSDR radios
(not the USB dongles or the Pluto). A radio's clock is never exactly
right, so it's tuned a little off what the dial says: a few Hz at 10 MHz
for a good one, more on the higher bands.

- **Correction factor**: every frequency sent to the radio, the
  receivers' and the transmitter's, is multiplied by this. 1.000000000
  (0 ppm) is no correction; the ppm beside it says how far off it is.
  **Calibrate** sets it, or type it in; **Reset** goes back to none. The
  frequencies shown, and reported over CAT and TCI, aren't changed.
- **Known signal** and **Calibrate**: set the frequency of a signal you
  know is exact (10 MHz to start with), such as WWV, WWVH or another
  time-signal station, or a carrier from a GPS-locked signal generator.
  Tune so that it is on the spectrum, within a few kHz of where it should
  be, and click **Calibrate**. hpsdr-rs records about a second of the
  main receiver, finds the signal to a fraction of a Hz, and sets the
  factor so that it lands where it belongs. Unlike Thetis it doesn't
  retune the receiver. With a transverter, give the frequency as the dial
  shows it.

A measurement that finds nothing clearly above the noise within 2.5 kHz,
or that would need more than 200 ppm, changes nothing and says why. A
radio locked to an external 10 MHz reference (an HL2's **CL1**, for
example) is as accurate as the reference, so leave the factor at 1
unless it's still off. The factor and the known signal's frequency are
saved with the radio.

## Noise blanker threshold

**NB Threshold** (0-100) is shared by both blanker stages (NB and NB2,
toggled from the main window) -- there's only one threshold, whichever
stage is active uses it.

## NNR Mask Floor and Premium

These only affect **NNR**, WDSP's neural-net noise reduction (chosen from
the main window's **NR** menu).

- **NNR Mask Floor** (-50 to -10 dB, -25 dB by default) -- how far NNR
  may push down what it decides is noise. Lower removes more noise;
  higher lets more of the real band noise through.
- **Premium** -- switches NNR from its Standard model (about 10% of one
  CPU core) to the Premium one (about 32%, and measurably better). Both
  are built in, and switching is instant. In **CWL**/**CWU**, NNR uses
  the CW versions of whichever model is chosen.

Each extra receiver has its own, in its own RX settings.

---

[← PureSignal](14-puresignal.md) | [Index](README.md) | [Display →](16-settings-spectrum.md)
