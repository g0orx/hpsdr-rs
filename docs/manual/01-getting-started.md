[← Quick Start](00-quick-start.md) | [Index](README.md) | [Main Window →](02-main-window.md)

# Getting Started

## Installing and running

See the [top-level README](../../README.md#building) for build requirements
and instructions. Once built:

```sh
cargo run --release
```

### On Windows

Install the `.msi`; hpsdr-rs is then in the Start Menu. The installer
also allows hpsdr-rs through Windows Firewall, on every network profile,
so a radio's receive data isn't blocked; uninstalling removes that rule.
(The 0.17.0 installer and older ones didn't: Windows asked the first
time hpsdr-rs ran, and if that was cancelled a radio was found but sent
no signal. See [Quick Start: Found, but no signal](00-quick-start.md#found-but-no-signal).)

hpsdr-rs has no console window, so everything it would print -- status
lines, warnings, and the reason if it stops -- goes to a log file instead:
`%APPDATA%\hpsdr-rs\hpsdr-rs.log` (type that into the Win+R box to open
the folder). The previous run's log is kept as `hpsdr-rs.prev.log`. The
log only gets its first lines once you connect to a radio, so an empty
one means hpsdr-rs stopped before then.

hpsdr-rs draws with DirectX 12, falling back to OpenGL. If it won't start
at all, look in Event Viewer (Windows Logs, then Application) for an
**Application Error** from `hpsdr-rs.exe`: a faulting module that's a
graphics driver points at that driver. One older Intel driver crashed
just by Vulkan being started (it no longer is), and updating the graphics
driver is the general cure. To choose the graphics API yourself, set
`WGPU_BACKEND` to `dx12`, `vulkan` or `gl` -- e.g. `setx WGPU_BACKEND gl`
in a Command Prompt, which takes effect for programs started afterwards.

### On Linux

The `.deb` and `.rpm` packages add hpsdr-rs (and hpsdr-remote) to the
desktop's menu, under **Ham Radio**, including on Raspberry Pi OS, whose
menu has no Ham Radio section of its own.

Started from the menu, hpsdr-rs writes everything it would print --
status lines, warnings, and the reason if it stops -- to a log file:
`~/.config/hpsdr-rs/hpsdr-rs.log`, with the previous run's kept as
`hpsdr-rs.prev.log`. Its first line names the version. Started from a
terminal, it prints there instead, as before; so does output sent
somewhere on purpose, such as `hpsdr-rs 2> out.txt`. (Before 0.18.1 there
was no log file: from the menu the output went
wherever the desktop sent it: on Raspberry Pi OS to `~/.xsession-errors`,
on Ubuntu to the journal, seen with
`journalctl --user -t hpsdr-rs.desktop -b`.)

On older Intel graphics -- Ivy Bridge, Bay Trail and Haswell (3rd and
4th generation Core, about 2012-2014) -- hpsdr-rs draws with OpenGL:
the Linux Vulkan driver for them is incomplete (it says so itself,
"MESA-INTEL: warning: Haswell Vulkan support is incomplete"), and
hpsdr-rs could stop there without opening its window. To try Vulkan
anyway, start it with `WGPU_BACKEND=vulkan hpsdr-rs`.

### On a Raspberry Pi

Use the `arm64` `.deb`. For a Pi still on Debian 11 Bullseye (as on some
ANAN G2s) there's a separate `..._bullseye_arm64.deb`; on an
ANAN G2, see [ANAN G2 (Saturn)](26-anan-g2.md) for running hpsdr-rs on its
own Pi.

hpsdr-rs draws with OpenGL on a Raspberry Pi: through the Pi's Vulkan
driver its windows can flicker and fill with blocks. To try Vulkan
anyway, start it with `WGPU_BACKEND=vulkan hpsdr-rs`. The first line it
prints says what it's drawing with.

### Command-line options

`hpsdr-rs --help` lists these (on Windows, in the Command Prompt or
PowerShell it was typed into, or a message box). An option it doesn't
know is reported and ignored.

| Option | |
|---|---|
| `--fullscreen` | Fill the screen, with no title bar (see the end of [Compact layout](02-main-window.md#compact-layout-small-screens)). **F11** switches full screen on and off. |
| `-h`, `--help` | List the options and environment variables. |
| `-V`, `--version` | Show the version and the build it came from. |

And these environment variables, set before the command, e.g.
`HPSDR_FORCE_X11=1 hpsdr-rs` on Linux or `$env:HPSDR_LOG="debug"` in
PowerShell before `hpsdr-rs`:

| Variable | |
|---|---|
| `HPSDR_FORCE_X11=1` | Linux: use X11 (through XWayland) instead of native Wayland, e.g. so [window positions](16-settings-spectrum.md#window-sizes) are restored. |
| `WGPU_BACKEND` | The graphics API: `vulkan`, `gl`, `dx12` or `metal`. |
| `HPSDR_PRESENT_MODE` | How frames reach the screen: `novsync` (the default on Linux), `vsync` (elsewhere), `fifo`, `mailbox` or `immediate`. On Linux, unless it's `vsync` or `fifo`, hpsdr-rs also sets Mesa's `vblank_mode=0` (if you haven't set it), so OpenGL, which the Raspberry Pi draws with, doesn't wait for the screen either. |
| `HPSDR_LOG` | Messages from the libraries hpsdr-rs uses, at `error`, `warn`, `info`, `debug` or `trace`, or for one library, e.g. `HPSDR_LOG=eframe=trace`. |
| `HPSDR_MIC_TRACE=1` | The radio's own mic, once a second: how many samples arrived, their peak and average level, whether Mic Boost is on and, on Protocol 2, the mic bits last sent to the radio. Shows whether the radio's mic is reaching hpsdr-rs at all, and whether Mic Boost changes it. |
| `HPSDR_TXEND_TRACE=1` | Transmit timings, for finding a problem there: the end of each transmission, and on Protocol 2 a `tx timing` line every second (packets sent, late sends, and whether the radio ran short). |

These are mostly for tracking down a problem; normally none are needed.

## Discovering your radio

On launch, the **Discover HPSDR Radios** list opens automatically and
immediately starts discovering radios on all the network interfaces (standard
openHPSDR UDP discovery broadcast, port 1024). On Linux under Wayland (the
usual desktop today) it's shown inside the main window; elsewhere it's a
separate window.

![Discovery window](images/01-discovery-window.png)

The window lists every radio that responded, one row per device, with
columns:

| Column | Meaning |
|---|---|
| Device | Board type (e.g. `Orion2`, `Hermes`, `HermesLite2`) |
| Interface | The local network interface the reply was heard on -- name and IP address (e.g. `eth0 (192.168.1.50)`), or just the IP if the interface's name isn't known (a manually-entered IP, see below) |
| IP | The radio's own IP address |
| MAC | The radio's MAC address (also used as the key for its saved settings) |
| Protocol | 1 (Metis/Ozy-style) or 2 (Hermes/Orion-style) |
| Version | Firmware version |
| Status | **Available** or **In Use**, with a warning in red if the radio's address can't be reached (see below) |

Click anywhere on a row to select it -- the whole row highlights. Only
**Available** radios can be selected and started; a radio already **In Use**
(by another client, or another instance of this app) is shown but disabled.
Double-clicking an **Available** row starts it immediately, same as
selecting it and pressing **Start**.

The first **Available** radio in the list is selected automatically as
soon as results land (skipping over any radio already **In Use**), so you
can usually just click **Start** -- or double-click that row.

If the radio's address isn't on the same network as the interface that
heard it, its Status says **no DHCP address** or **different subnet**,
in red; hover over it for details. Discovery is broadcast, so it finds
the radio anyway, but the PC has no way to send to that address and the
radio will sit at **Waiting for samples**. **No DHCP address** means
the radio gave itself a 169.254.x.x address because nothing answered it
at power-up: check its network cable, then power-cycle it with the router
already running, or give it a fixed address on your network.
**Different subnet** means the radio's fixed address is on another
network: change the radio's address or the PC's.

**Autostart**, beside **Cancel**, starts your radio without a click:
when hpsdr-rs starts and discovery finds the radio you last started (by
its MAC address) **Available**, it's selected and started 3 seconds
later -- the line beside the tick box counts down. Useful for a radio
with its own dedicated computer, such as a Raspberry Pi in a front
panel. Ticking it with a radio selected makes that the one; after that,
whichever radio you start is the one used next time. Ticked with no radio
known yet, it starts the radio if discovery finds just one. It only
happens when hpsdr-rs starts, not when you come back here with **Stop**,
and clicking the list, **Rediscover** or unticking it during the
countdown stops it that time. It's kept on this computer, not per radio.

**Start powered off**, next to it, makes **Start** (and a double-click)
open the radio with the main window's [Power](02-main-window.md#power-and-stopping)
off: the main window and the rigctl/TCI/CAT/web servers come up, but the
radio isn't started until you press **Power**, or a TCI client sends
`start`. With it ticked, Autostart is called **Auto select**, since it
opens the radio rather than starting it -- e.g. for a remote station,
whose TCI client turns the radio on when it wants it.

**Rediscover** clears the current list and scans again -- useful if your
radio was slow to respond or you just powered it on.

**Manual IP** lets you connect directly to a known IP address instead of
waiting for a broadcast reply to arrive, which is useful if your radio is on
a different subnet than broadcast discovery can reach (e.g. across a router
that doesn't forward broadcasts). Type the address into the field and click
**Add**; if a radio responds there, it's added to the list the same as a
broadcast-discovered one.

A successfully-reached address is remembered under **Saved manual
addresses**, so you don't have to retype it next time -- every saved address
is automatically retried in the background each time this window opens, and
shows up in the list on its own if the radio responds. Each saved entry also
has its own **Retry** (re-check it right now) and **Forget** (remove it)
buttons.

**Firmware Update...** opens a separate window for updating a radio's FPGA
firmware or changing its IP address while it's in bootloader mode -- see
[Firmware Update](09-firmware-update.md).

**Ozy USB setup** is for the original HPSDR hardware (an Ozy board with
separate Mercury/Penny boards), which connects over USB instead of the
network and needs a one-time driver/firmware setup before it shows up in
this list -- see [Ozy USB](19-ozy-usb.md) for the full walkthrough.

## Connecting

With a radio selected, click **Start**. The app connects, opens the main
window, and restores that radio's last-used settings (frequency, mode,
filter width, calibration, etc.) automatically -- each physical radio (by
MAC address) keeps its own independent saved configuration, so switching
between radios doesn't mix up their settings.

To disconnect, use the **Stop** button beside **Power**, under
**Settings...** and **Add Receiver** at the top of the main window.
This returns you to the discovery window.

If the spectrum stays blank with **Waiting for samples from the
radio...**, hpsdr-rs is connected but no receive data is arriving. The
usual cause is the network: check the cable and its connectors (a
reseated plug has fixed this), and that nothing between the PC and the
radio is dropping traffic. For a Protocol 2 radio, starting hpsdr-rs with
`HPSDR_P2_DEBUG=1` set prints the first packet from each of the radio's
ports: status (1025) and microphone (1026) packets arriving with no IQ
(1035 and up) means the radio hears hpsdr-rs but its receive data isn't
getting back.

---

[← Quick Start](00-quick-start.md) | [Index](README.md) | [Main Window →](02-main-window.md)
