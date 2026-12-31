# hpsdr-rs User Manual

A guide to using hpsdr-rs, a desktop client for openHPSDR Protocol 1 and
Protocol 2 radios. This manual covers the running application; for building
from source and project status, see the [top-level README](../../README.md).

## Contents

0. [Quick Start](00-quick-start.md) -- the two ways to set up: hpsdr-rs on your computer with any radio (a G2 included), or on an ANAN G2's own Pi; and what to check when a radio is found but sends no signal
1. [Getting Started](01-getting-started.md) -- installing, launching, discovering and connecting to a radio
2. [Main Window](02-main-window.md) -- tuning, VFO A/B and Split, bands/modes, PTT, spectrum/waterfall, S-meter
3. [Extra Receivers](03-extra-receivers.md) -- adding independent receiver windows
4. [Settings: About](04-about.md) -- connected radio details and author info
5. [Audio devices](05-settings-audio.md) -- the RX output device (Settings → RX) and the local mic's input device (Settings → TX)
6. [Settings: CW](06-settings-cw.md) -- CW Pitch, the radio's internal keyer, and saved CW text messages
7. [Settings: Diversity](07-diversity.md) -- 2-ADC diversity reception
8. [Settings: Equalizer](08-equalizer.md) -- RX/TX graphic EQ
9. [Firmware Update](09-firmware-update.md) -- updating FPGA firmware and changing a radio's IP, in bootloader mode or in-application
10. [Settings: MIDI](10-settings-midi.md) -- mapping a MIDI controller's knobs/sliders/buttons to radio actions
11. [Settings: Network](11-settings-network.md) -- rigctl, TCI, and CAT control servers
12. [Settings: Open Collector](12-open-collector.md) -- per-band relay-driver output configuration
13. [Settings: PA Calibration](13-pa-calibration.md) -- per-band power calibration
14. [Settings: PureSignal](14-puresignal.md) -- PA linearization setup and calibration procedure
15. [Settings: RX](15-settings-rx.md) -- sample rate, ADC/antenna, RX attenuation/gain, AGC, noise blanker/reduction
16. [Settings: Display](16-settings-spectrum.md) -- UI scale, theme, layout, display range, waterfall Auto, update rates, palette
17. [Settings: TX](17-settings-tx.md) -- TX power, mic source, safety notes
18. [Settings: XVTR](18-xvtr.md) -- defining transverters (IF-to-RF band conversion)
19. [Ozy USB](19-ozy-usb.md) -- connecting the original Ozy/Mercury/Penny hardware over USB (new, unconfirmed)
20. [RX-888 Mk2](20-rx888-mk2.md) -- receive-only direct-sampling SDR, software DDC, multiple receivers
21. [RTL-SDR](21-rtl-sdr.md) -- receive-only RTL2832U + R820T2 dongles (e.g. NooElec NESDR Smart), VHF/UHF and direct-sampling HF
22. [MSI.SDR](22-msi-sdr.md) -- receive-only Mirics MSi2500 + MSi001 sticks (MSI.SDR, SDRplay RSP1), HF to 2 GHz
23. [DATV](23-datv.md) -- receiving DVB-S2 digital TV (QO-100's wideband transponder) with an RTL-SDR, MSI.SDR or Pluto, and the Pluto's whole-transponder view
24. [ADALM-Pluto](24-pluto.md) -- the Pluto and its clones (AD9363, 325 MHz to 3.8 GHz), over its USB network link or Ethernet; full-duplex transmit, e.g. QO-100's 2400 MHz uplink
25. [Front-panel controllers](25-controller.md) -- piHPSDR's Controller 1, Controller 2 V1/V2 and the G2 front panel, a custom controller of your own, on a Raspberry Pi's GPIO and I2C, and the G2 Ultra's serial front panel
26. [ANAN G2 (Saturn)](26-anan-g2.md) -- running hpsdr-rs on the G2's own Raspberry Pi through XDMA, in place of p2app

**PDF**: this whole manual is also available as a single PDF, useful for
offline/printed reading. It's built automatically by the "Manual PDF"
GitHub Actions workflow on every change here -- grab it from that
workflow's most recent run (Actions tab -> Manual PDF -> latest run ->
Artifacts). To build it yourself instead: `./scripts/build-manual-pdf.sh`
(needs `pandoc` plus a LaTeX toolchain -- see the script's own doc
comment for exact package names).

Every page notes where a screenshot would help; those are marked
`(Screenshot needed: ...)` with a broken image link pointing at
`images/<page>-<name>.png`. Drop a matching PNG into
[`docs/manual/images/`](images/) and it'll start rendering there with no
further edits needed.

## Conventions used in this manual

- **Bold** names match the exact label text shown in the app.
- Sliders in this app respond to mouse-wheel scroll while hovered, not just
  dragging -- every slider mentioned in this manual can be adjusted either way.
- Settings are saved automatically per radio (keyed by its MAC address) under
  `~/.config/hpsdr-rs/` (Linux), `%APPDATA%\hpsdr-rs\` (Windows), or
  `~/Library/Application Support/hpsdr-rs/` (macOS) -- there's no manual
  "Save" step anywhere in the app.
