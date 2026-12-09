[Index](README.md) | [Getting Started →](01-getting-started.md)

# Quick Start

hpsdr-rs runs on **one** computer: the one you operate from. The radio
needs nothing from hpsdr-rs. There are two ways to set it up:

1. **On your computer** (Windows, Linux, macOS or a Raspberry Pi), with
   any radio on the network. This includes an ANAN G2 or G2 Ultra
   running p2app, as it does out of the box.
2. **On an ANAN G2's own Raspberry Pi**, in place of p2app, with the G2's
   display, front panel, speaker and mic. Nothing else is needed.

Pick one. Don't run hpsdr-rs on your computer *and* on the G2 for the
same radio: only one program at a time can drive a radio.

## On your computer, with any radio

![hpsdr-rs on a computer; radios, including a G2 running p2app, on the network](images/00-quick-start-computer.png)

1. **Install** hpsdr-rs from the
   [release page](https://github.com/g0orx/hpsdr-rs/releases/latest):
   the `.msi` for Windows, the macOS tarball, or for Linux the `.deb`,
   `.rpm` or AppImage (`arm64` on a Raspberry Pi). See
   [Getting Started](01-getting-started.md#installing-and-running).
2. **Connect the radio** to the same network as the computer, by
   Ethernet. A cable from the radio to your router or switch is the
   usual way; Wi-Fi from the computer can work at lower sample rates.
3. **Start hpsdr-rs.** **Discover** lists every radio it hears. Select
   yours and click **Start**.

That's all: there's nothing to install on the radio.

**An ANAN G2 or G2 Ultra** used this way is like any other Protocol 2
radio. Its own Raspberry Pi keeps running **p2app**, which connects the
radio to the network, and Discover lists it as **Saturn**, with its IP
address. Don't run hpsdr-rs on the G2's Pi as well.

## On an ANAN G2's own Raspberry Pi

![hpsdr-rs on the G2's own Pi, talking to the radio over XDMA, with other devices optional over the network](images/00-quick-start-g2.png)

Here the G2 is a complete radio with no computer beside it: hpsdr-rs on
its Raspberry Pi drives the radio directly, through the XDMA (PCIe)
link inside the G2, as piHPSDR can.

1. **Install** the `arm64` `.deb` on the G2's Pi (the `_bullseye_arm64`
   one if the Pi runs Debian 11 Bullseye). See
   [ANAN G2: Installing](26-anan-g2.md#installing-on-the-g2s-pi).
2. **Stop p2app**, and piHPSDR if it's running. If your G2 starts p2app
   when it boots, stop that too. hpsdr-rs takes p2app's place.
3. **Start hpsdr-rs.** Discover lists the G2 as **Saturn**, with
   **XDMA** in place of an IP address. Select it and click **Start**.
4. For the radio's own **speaker, headphones and mic**, tick **Send RX
   audio to radio** and choose **Radio Mic** as the TX audio source. See
   [ANAN G2: Audio](26-anan-g2.md#audio-the-radios-speaker-headphones-and-microphone).
5. For the **front panel**, choose it in Settings → **Controller**: the
   G2 V1 front panel or the G2 Ultra front panel. See
   [Front-panel controllers](25-controller.md).
6. Tick **Autostart** in Discover, and the G2 comes up on the radio the
   next time hpsdr-rs starts.

With p2app stopped, the G2 is no longer on the network as a radio:
another computer's hpsdr-rs, Thetis or piHPSDR won't find it. To use the
G2 from another computer, phone or tablet at the same time, connect to
the hpsdr-rs running on the G2. Nothing else is installed for this:

- The **web client**: a web browser, on a phone, tablet or computer
  ([Settings: Network](11-settings-network.md#web-client)).
- **hpsdr-remote**, the same client as a program of its own.
- **WSJT-X, loggers and other programs**, over TCI, CAT or rigctl
  ([Settings: Network](11-settings-network.md)), with the G2's address.

## Which is which?

| You want to... | Run hpsdr-rs on | The G2's Pi runs |
|---|---|---|
| Use any radio from your computer | your computer | (no G2) |
| Use a G2 from your computer | your computer | p2app |
| Use a G2 on its own, with its display and front panel | the G2's Pi | hpsdr-rs, no p2app |
| Use a G2 on its own, and also from a phone or another computer | the G2's Pi | hpsdr-rs, no p2app; the others use the web client, hpsdr-remote or TCI |

Signs of a mix-up:

- **The G2's Saturn XDMA row says In Use**: p2app (or piHPSDR) still
  has the radio. Stop it, then **Rediscover**.
- **Your computer doesn't find the G2**: hpsdr-rs is running on the
  G2's Pi, which takes p2app's place. Either quit it there and start
  p2app again, or use the G2 through it from your computer, as above.
- **A radio shows In Use**: another program (Thetis, piHPSDR, another
  hpsdr-rs) already has it. Close that one first.

## Found, but no signal

If Discover finds the radio but after **Start** the spectrum stays empty
and there's no sound, the radio's data isn't reaching hpsdr-rs: after a
few seconds **No data from the radio** shows in red under the spectrum,
and the log says which of the radio's ports did answer.
Discovery works with a reply to what hpsdr-rs sent, but a Protocol 2
radio (ANAN, G2 with p2app) sends its receive data from other ports,
which the computer can treat as new incoming traffic and block. Check:

- **Windows Firewall.** The installer allows hpsdr-rs through Windows
  Firewall (from the release after 0.17.0). With an older installer,
  Windows asks the first time hpsdr-rs runs whether to allow it; if that
  was cancelled, it's blocked. In Windows
  Security → **Firewall & network protection** → **Allow an app through
  firewall**, make sure **hpsdr-rs** is ticked for both **Private** and
  **Public**: the cable to the radio is often a network Windows calls
  Public. Other firewall or antivirus programs can block it too.
- **Two network connections on the same network**, such as Ethernet
  and Wi-Fi both connected to the same router: the radio's data can
  arrive on one while hpsdr-rs is listening on the other, or go through
  the router. Turn Wi-Fi off and try again.
- **A VPN**, which can take over the computer's network traffic.
- **Settings → About**, while it's started: if **Packets lost** stays
  at **0 of 0**, nothing is arriving, and it's the network or firewall.
  If packets arrive but some are lost, see
  [Lost packets / Audio gaps](02-main-window.md#s-meter--power-meter).

For a Protocol 2 radio, `HPSDR_P2_DEBUG=1` makes hpsdr-rs log the first
packet from each of the radio's ports. The radio sends its receive data
from port 1035 upwards; if those are missing while 1025 and 1026 arrive,
the receive data is being blocked or lost. On Windows, set it with
`setx HPSDR_P2_DEBUG 1` in a Command Prompt, start hpsdr-rs again, and
read `%APPDATA%\hpsdr-rs\hpsdr-rs.log`; afterwards remove it with
`reg delete HKCU\Environment /v HPSDR_P2_DEBUG /f`.

---

[Index](README.md) | [Getting Started →](01-getting-started.md)
