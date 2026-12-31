# Front-panel controllers (Raspberry Pi)

hpsdr-rs can use the front-panel controllers piHPSDR supports, wired to a
Raspberry Pi's GPIO header: rotary encoders (most with a push button), a VFO
knob and push switches -- and the ANAN G2 Ultra's front panel, which
talks over a serial line instead (see [below](#g2-ultra-front-panel)).
Settings → **Controller** chooses which one is fitted:

| Controller | Encoders | Switches |
|---|---|---|
| **Controller 1** | 3 with push buttons, and the VFO knob | 8, on GPIO lines |
| **Controller 2 V1** | 4 with push buttons, and the VFO knob | 16, on an MCP23017 (I2C) |
| **Controller 2 V2** | 4 dual (top and bottom) with push buttons, and the VFO knob | 16, on an MCP23017 (I2C) |
| **Custom (GPIO)** | as many as you wire (up to 8), single or dual, each with or without a push button | as many as you wire (up to 24), on GPIO lines |
| **G2 V1 front panel** | as Controller 2 V2 | 16, on an MCP23017 (I2C) |
| **G2 Ultra front panel (serial)** | 6 dual knobs and the VFO knob | its buttons and keypad, on a serial line |

Choosing one sets its GPIO lines (piHPSDR's, for piHPSDR's controllers) and a default action for each
control; **Restore defaults** puts them back. The setup is kept on this
computer (the controller is wired to it), not per radio, and takes effect
when you start a radio.

![Settings → Controller with Controller 2 V2 chosen](images/25-controller-tab.png)

## What the controls do

Each encoder, push button and switch can do any of the
[MIDI](10-settings-midi.md) actions:

- **Encoders** drive a tuning action (VFO Tune, VFO B Tune, RIT, XIT) or one
  of the knob actions (AF Gain, AGC Gain, Mic Gain, TX Drive, Filter Width,
  CW Speed and so on), which each step moves up or down. Turning fast speeds
  up, as in piHPSDR.
- **VFO Tune** and **VFO B Tune** move by the **VFO step**, chosen next to
  **VFO-A** in the main window (1 Hz to 1 MHz, 100 Hz to start with), and
  land on multiples of it, as in piHPSDR: from 14.074.123 one 1 kHz step up
  is 14.075.000. **VFO Step Size +** and **-** change it from a button.
- A tuning action has a **sensitivity** that multiplies its steps, e.g. x0.5
  for a high-resolution optical VFO knob, to move one VFO step for every two
  of its own. RIT and XIT move 10 Hz a step.
- A tuning encoder also has **clicks/step** (1-20, 1 to start with), before
  its sensitivity: how many clicks of the knob make one step. With a
  touchy knob, 2 or 3 makes a single VFO step easy to hit. Turning back
  the other way starts the count afresh, so the first step back takes the
  same number of clicks.
- **Push buttons and switches** do a button action on press: MOX, Tune,
  Band and Mode up/down, **Band Stack (next)** (the next entry of the band's
  [band stack](02-main-window.md#band-stack)), A>B, CTUN, NB/NR and so on.

piHPSDR actions with no equivalent here start unassigned or as the nearest
one: its second-receiver gains, diversity gain and phase, PureSignal, Two
Tone, Lock and its menu buttons. Controller 1's eight switches, which
piHPSDR ties to its toolbar, start as MOX, Tune, Band down/up, Mode
down/up, NR and NB.

## Custom (GPIO)

For a controller of your own, on the Pi's GPIO lines: you say how many
encoders and switches it has, which lines each is on, and what each does.

- **Encoders** and **Switches** at the top set how many there are (up to
  8 and 24). A new one takes the next GPIO line not already used, with no
  action; set its lines and action in the rows below. Lowering a number
  removes the last ones.
- Each encoder has its A and B lines and action. Tick **Top** for a dual
  encoder (a second knob on the same shaft), and **Push button** for one
  with a push switch; each then has its own line and action.
- **Half step**: a step on each half cycle of the A and B lines, for
  encoders with two detents a cycle. Off (the default), one step a full
  cycle, as most mechanical encoders.
- **No debounce**: the encoder's lines aren't debounced. Tick it for the
  VFO knob: debounced, it misses steps when turned quickly, and the VFO
  slows down instead of speeding up. Also for an optical encoder. Off,
  the lines are debounced (2 ms), which is fine for slower knobs such as
  AF Gain. Encoder 2 starts with it ticked.
- A GPIO line used by more than one input is pointed out in red under
  the switches.

If a knob turns the wrong way, swap its A and B lines.

It starts as G0ORX's own controller, two mechanical encoders with push
buttons and five buttons:

| Control | GPIO (physical pin) | Starts as |
|---|---|---|
| Encoder 1 (left) | A 17 (11), B 27 (13) | AF Gain |
| Encoder 1 push | 22 (15) | Band Stack (next) |
| Encoder 2 (right, VFO) | A 23 (16), B 24 (18) | VFO Tune |
| Encoder 2 push | 25 (22) | VFO Step Size + |
| Switches 1-5, left to right | 5 (29), 6 (31), 13 (33), 19 (35), 26 (37) | MOX, Tune, Band down, Band up, Mode up |

A setup saved as **Controller 3** in an earlier test build opens as
Custom, unchanged, its VFO knob with **No debounce** ticked.

## Wiring and lines

The lines are Broadcom GPIO numbers, as in piHPSDR, and can be changed in
the tab: each encoder's A and B lines, each push button's line, and for the
MCP23017 its I2C device (`/dev/i2c-1`), address (0x20) and the GPIO line its
interrupt output is wired to (15). Inputs use the Pi's pull-ups and are
debounced by the kernel (2 ms for encoders, none for the VFO knob, 50 ms
for buttons and switches). The status line under the controller's name says
whether it's running, on which GPIO chip, or why not.

On a Raspberry Pi 5, GPIO 20 may not be available: piHPSDR's advice is to
rewire that encoder line to GPIO 14, and set it here.

## Setting up the Pi

- Enable I2C (for the MCP23017 controllers): `sudo raspi-config` →
  Interface Options → I2C.
- Your user needs to be in the `gpio` and `i2c` groups, as the first user
  on Raspberry Pi OS is: `groups` lists them; `sudo adduser $USER gpio` and
  `sudo adduser $USER i2c` add them (log out and in again).
- No other program (piHPSDR, say) can be using the same GPIO lines.
- No kernel driver can be using them either: SPI, or a `dtoverlay=` line
  in `/boot/firmware/config.txt` (a display, sound card or 1-Wire overlay,
  say). Controller 1 uses GPIO 7 and 8, SPI's chip selects, so SPI must be
  off (`sudo raspi-config` → Interface Options → SPI → No) and no overlay
  may claim them. If a line is busy, the status line says which one and
  what holds it; `gpioinfo` on the Pi lists every line and its user.
  Remove or change the overlay and reboot.

The controller is only supported on Linux; elsewhere the tab says so.

The CW paddle, straight key and PTT lines piHPSDR also offers on spare GPIO
lines aren't supported yet.

## G2 Ultra front panel

![Settings → Controller with the G2 Ultra front panel, some controls reassigned](images/25-controller-g2-ultra.png)

The ANAN G2 Ultra (G2 MkII) panel has its own microcontroller, connected
to the G2's Raspberry Pi by a serial line, which reports the knobs and
buttons and lights the lamps (ANDROMEDA CAT, ported from piHPSDR). There
are no GPIO lines to set:

- **Serial port** -- leave it empty to use the first of
  `/dev/serial/by-id/g2-front-9600`, `/dev/serial/by-id/g2-front-115200`,
  `/dev/ttyAMA1`, `/dev/ttyS3` and `/dev/ttyS7` that exists, as piHPSDR
  does. A port you type in runs at 9600 baud.
- Your user needs to be in the `dialout` group to open it
  (`sudo adduser $USER dialout`, then log out and in again).

The controls are listed by the names printed on the panel. Each dual knob
is two encoders, inner and outer; the keypad's keys have a function layer
and a band layer, each its own set of buttons. Out of the box:

- **RX1 AF/AGC**: inner AF Gain, outer AGC Gain. **DRIVE/MULTI**: outer
  TX Drive. **RIT/ATTN**: inner RIT, outer RF attenuation (push: RIT
  clear). **MULTI 2**: inner Filter Width. The **VFO** knob tunes VFO A,
  with piHPSDR's speed-up when it's turned fast.
- **TUNE**, **MOX**, **2TONE** (Two Tone), **CTUNE**, **A/B** (swap VFOs)
  and **RIT/XIT** do what they say.
- Keypad, function layer: Mode +/-, Filter +/-, Band +/-, A>B, B>A, Split,
  and F1-F3 as SNB, NB and NR. Band layer: 160m to 6m. MULTI 2's push
  with the panel's shift on: Diversity.
- Left for you to assign: the RX2 knob, the MULTI knob, ATU, LOCK, and 60m
  and LF/HF in the band layer.

The lamps show **MOX**, **TUNE**, **2TONE** (the two-tone test -- piHPSDR
uses this one for PureSignal), **RIT**, **XIT**, **RX1** and **LOCK**.

## With hpsdr-remote

hpsdr-remote, the remote client, works the same controllers: run it on the
Pi the controller is wired to, and click **Controller** beside the
connection status for the same settings, kept in hpsdr-remote's own
`~/.config/hpsdr-remote/controller.json`. Each control does what the
client's own controls do, and the change goes to hpsdr-rs on the other
computer: tuning by the client's step, band, band stack, mode, filter,
AGC gain, NB, NR, SNB, binaural, MOX, Tune, TX power, CW speed, split,
RIT/XIT, and VFO B. Its audio and mic gain are the client's own. A knob
shows its new value over the spectrum for a moment. Actions the client
can't do (CTUN, SAT, the RX equalizer, diversity, RF attenuation and the
CW sidetone and pitch) aren't offered. Only one program can have the GPIO
lines at a time, so not hpsdr-rs on the same Pi as well.
