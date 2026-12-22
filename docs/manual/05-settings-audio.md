[← About](04-about.md) | [Index](README.md) | [CW →](06-settings-cw.md)

# Audio devices

Which real or virtual sound device local RX playback and TX capture use
-- independent of your OS's own default device. The **Output device** is
in Settings → [RX](15-settings-rx.md#output-device), next to Send RX
audio to radio, and the local mic's **Input device** is in Settings →
[TX](17-settings-tx.md#microphone-input-device), under Enable Transmit.
(Before v0.19.0 both were in an Audio tab of their own.) This is the same
`cpal`-based device list on every platform (Linux, Windows, macOS).

## RX audio: Output device

In Settings → RX.

Where local RX audio actually plays. **(System Default)** uses whatever
your OS considers the default output device; otherwise pick any listed
device -- for example a virtual cable (VB-Audio Virtual Cable on Windows)
to feed a decoder like WSJT-X, instead of or alongside real speakers.

Changing this restarts local RX playback immediately on the newly selected
device.

**None (radio only)**, at the end of the main receiver's list, plays
nothing on the computer: no sound card is opened, for listening on the
radio's own speaker or headphones with Settings → RX → [Send RX audio to
radio](15-settings-rx.md#send-rx-audio-to-radio). Recording and TCI audio
carry on. A note under the list warns if Send RX audio to radio is off,
as the receiver then isn't heard anywhere. The main window's **Mute**
silences the radio too.

## TX audio: Input device

In Settings → TX, under **Microphone**.

Where TX audio is captured from. **(System Default)** uses your OS's
default microphone; otherwise pick any listed input device -- for example
a virtual cable to feed TX audio in from another application instead of a
real microphone.

On Linux, a USB microphone's own entry goes straight to the hardware and
skips the input level set in the system's sound settings, so it can be
far quieter than the same microphone through **(System Default)** (a
real case: one at 153% gave 2-3 W, and full power from System Default).
If a USB microphone seems too quiet, make it the system's default input
and pick **(System Default)** here.

Changing this restarts mic capture immediately, without needing to
disable/re-enable transmit (Settings → TX).

## Notes

- If a previously-selected device is no longer present on this machine
  (e.g. a saved virtual-cable choice on a machine that doesn't have it
  installed, or a USB mic that has been renamed or unplugged), hpsdr-rs
  falls back to the system default rather than failing to start audio at
  all. The picker then shows the saved name with **(not found)**, and a
  warning under it names the device actually in use. Plug the device back
  in and pick it again to switch back, or pick another one.
- Under each picker, **In use:** names the device actually playing or
  capturing -- useful with (System Default), to see what that is.
- Each [extra receiver](03-extra-receivers.md) has its own, independent
  Output device picker in its own Settings window's **RX** tab -- so, for
  example, the main receiver can go to real speakers while an extra
  receiver feeds a virtual cable for a second decoder, or vice versa.

## Virtual devices on Linux

The sound server's own devices (PipeWire's or PulseAudio's) are at the top
of both lists, under the names pavucontrol shows, including any virtual
ones you've made. To send receive audio to another program, choose a
virtual sink as the Output device and its **Monitor of ...** as that
program's input. A device made while Settings is open appears within a few
seconds. ALSA's own devices follow.

ALSA offers each sound card several ways (`hw:`, `plughw:`, `hdmi:`,
`dmix:` and others), all under the card's name. Each name is listed once,
and opens the way most likely to work alongside other programs: the
card's own default (`sysdefault:`), or `plughw:`, which converts to any
rate and format the card needs. (Before 0.18.1 a card could
be listed many times, and picking it could fall back to the
system default.)

If they're not listed, install ALSA's PulseAudio plugin and `pactl`, then
restart hpsdr-rs:

```
sudo apt install libasound2-plugins pulseaudio-utils
```

## No sound on Linux or a Raspberry Pi

On Linux, **(System Default)** uses PipeWire's ALSA device (`pipewire`)
or PulseAudio's (`pulse`) when ALSA has one, so the audio goes through
the sound server: hpsdr-rs shows in pavucontrol, and you can send it to
any output there. If neither will open, it uses ALSA's own default.

Without either device, ALSA's default is simply the first sound card --
on a Raspberry Pi, the **bcm2835 Headphones** jack -- so a USB headset
or HDMI monitor stays silent, hpsdr-rs doesn't appear in pavucontrol,
and the default microphone is reported as unavailable. Settings → RX
then shows a warning under the Output device. Install the plugin and restart hpsdr-rs:

```
sudo apt install pipewire-alsa
```

---

[← About](04-about.md) | [Index](README.md) | [CW →](06-settings-cw.md)
