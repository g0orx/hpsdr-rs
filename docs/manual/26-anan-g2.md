# ANAN G2 (Saturn)

An ANAN G2 can be used in two ways:

- **Over the network**, from any computer, with the G2's own p2app
  running on its Raspberry Pi. hpsdr-rs sees it as a Protocol 2 radio,
  board **Saturn**, like any other.
- **On the G2's own Raspberry Pi**, in place of p2app. hpsdr-rs then
  talks to the radio's FPGA directly through its XDMA (PCIe) driver, as
  piHPSDR does. This is what this page is mostly about.

Run hpsdr-rs in one place or the other, not both: see
[Quick Start](00-quick-start.md) for the two set-ups side by side.

The XDMA support is ported from piHPSDR's Saturn code (Laurence Barker
G8NJJ, Rick Koch N1GP, Christoph van Wüllen DL1YCF). Receive and transmit
have been tried on real G2s with their owners.

## Installing on the G2's Pi

Install the arm64 `.deb` from the release page:

- `hpsdr-rs_<version>-1_arm64.deb` for Raspberry Pi OS Bookworm or
  Trixie.
- `hpsdr-rs_<version>-1_bullseye_arm64.deb` for a Pi still on Debian 11
  Bullseye, as on some G2s. The ordinary package won't install
  there, because Bullseye's system libraries are older.

`cat /etc/os-release` on the Pi says which one it's running.

## Starting it

1. **Stop p2app** (and piHPSDR, if it's running). Only one program can
   use the FPGA at a time.
2. Start hpsdr-rs. In **Discover** the G2 is listed as **Saturn**, with
   **XDMA** in the Interface and IP columns. Select it and **Start**.

![Discover on a G2's own Pi: the Saturn row with XDMA](images/26-g2-discover.png)

If another program still has the FPGA, the row shows **In Use** and
can't be selected; the terminal names the program
(`discover: Saturn XDMA is in use by p2app (pid 1234)`). With FPGA
firmware hpsdr-rs doesn't know, the row says **FPGA firmware not
supported** and can't be started either.

If there's no Saturn row at all, run hpsdr-rs from a terminal: a line
starting `saturn:` says why, usually that `/dev/xdma0_user` couldn't be
opened (permissions). `HPSDR_SATURN_DEBUG=1 hpsdr-rs` also logs the
set-up steps and the receive stream.

**Autostart** in Discover ([Getting Started](01-getting-started.md#discovering-your-radio))
is useful here: the G2's Pi can start straight into the radio.

Running, the title bar shows **Saturn (P2 v2.5) at XDMA** (the version is
the FPGA firmware's):

![hpsdr-rs running on a G2's own Pi](images/26-g2-running.png)

## Audio: the radio's speaker, headphones and microphone

The G2's Pi usually has no audio output of its own that goes anywhere,
so use the radio's:

- **Receive audio**: tick **Send RX audio to radio**
  ([Settings: RX](15-settings-rx.md#send-rx-audio-to-radio)) to hear the
  receiver on the radio's speaker and headphones.
- **Microphone**: Settings → TX → **TX audio source** → **Radio Mic**
  ([Settings: TX](17-settings-tx.md#tx-audio-source)), and **Radio mic
  input** there for the 3.5 mm jack or the XLR socket. The **Radio Mic
  Connector** settings there (PTT on tip or ring, Mic PTT Enabled, Mic
  Bias Enabled) are shown for the G2, as for the other ANAN boards.
- **TX monitor**: with **Monitor TX Audio** and **Send RX audio to
  radio** both on, the monitor plays in the radio's headphones while you
  transmit, taken straight from the radio's own mic samples so it keeps
  up with your voice.

## PTT

The radio's PTT input -- a footswitch, or the mic's PTT button with
**Mic PTT Enabled** -- keys MOX in every mode, not only CW. Releasing it
only unkeys a transmission it keyed itself, and the out-of-band check
applies as for the MOX button.

## Power

The G2's PA gain starts at 53 dB, piHPSDR's figure. For accurate power
across the bands, do a [PA Calibration](13-pa-calibration.md).

## Front panels

Both G2 front panels work as [controllers](25-controller.md):

- The **G2 V1 front panel**, on the Pi's GPIO and an MCP23017.
- The **G2 Ultra front panel** (G2 MkII), which has its own
  microcontroller on a serial line.

---

[← Front-panel controllers](25-controller.md) | [Index](README.md)
