[← Diversity](07-diversity.md) | [Index](README.md) | [Firmware Update →](09-firmware-update.md)

# Settings: Equalizer

Open **Settings...** from the main window, then the **Equalizer** tab.

![Equalizer settings tab in 10-band mode](images/10-equalizer-tab.png)

hpsdr-rs offers a graphic equalizer for both received audio and (if TX is
armed) transmitted audio.

## RX vs. TX

If TX is armed, an **RX** / **TX** selector at the top of the tab chooses
which one the rest of the panel edits -- they have entirely independent
settings. If TX isn't armed, only the RX equalizer is shown.

Each independently-added [extra receiver window](03-extra-receivers.md)
has its own equalizer too, in its own Settings window's **EQ** tab (RX
only -- extra receivers never transmit) -- adjusting the main receiver's EQ
doesn't affect them, or each other.

## Controls

- **Enable RX/TX Equalizer** -- turns that side's EQ on or off. Off by
  default (flat response).
- **Bands** -- **3-Band** or **10-Band**:
  - 3-Band: **Low**, **Mid**, **High**.
  - 10-Band: **32Hz, 63Hz, 125Hz, 250Hz, 500Hz, 1kHz, 2kHz, 4kHz, 8kHz,
    16kHz**.
- **Preamp** -- an overall gain applied on top of the individual bands.
- Each band slider: **-12 to 15 dB**.

The Preamp and each band are a column, as on a hi-fi graphic equalizer: a
vertical slider (drag it, or use the scroll wheel, 1 dB a notch), its gain
in dB underneath, then the band's name.

## Level bars

Beside each slider, a bar shows how much audio there is in that band, so
you can see where the audio sits and what each slider acts on. The bar by
**Preamp** is all the audio together. The bars go from -80 dBFS at the
bottom to 0 dBFS (full scale) at the top: green, yellow above -12 dBFS and
red above -3 dBFS. Hover over one for its level. They rise at once and
fall slowly, so speech peaks are easy to read.

What they measure depends on whether you're transmitting, not on which
equalizer (RX or TX) is shown:

- **Receiving**: the received audio, after the RX equalizer and before
  **AF Gain**, so the volume doesn't move them.
- **Transmitting**: the microphone (or whichever TX audio source is in
  use), after **Mic Gain** and the TX equalizer.

Both are measured after the equalizer, so raising a slider raises its
band's bar. A line above the sliders says which you're seeing.

Switching between 3-Band and 10-Band keeps each mode's own dialed-in gains
independently -- flipping back and forth doesn't lose either set.

---

[← Diversity](07-diversity.md) | [Index](README.md) | [Firmware Update →](09-firmware-update.md)
