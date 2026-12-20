[← RX](15-settings-rx.md) | [Index](README.md) | [TX →](17-settings-tx.md)

# Settings: Display

Open **Settings...** from the main window, then the **Display** tab.

![Display settings tab](images/05-spectrum-tab.png)

## UI Scale

**UI Scale** makes the whole interface -- text, buttons, the spectrum and
every window, extra receivers and Settings included -- smaller (**-**) or
larger (**+**) in 10% steps, and **Reset** returns it to 100%. **Ctrl -**,
**Ctrl +** and **Ctrl 0** do the same from any window. It applies on top of
the desktop's own display scale, and is kept for next time on this computer
(whichever radio you connect to).

Use it when text is too big to fit several receivers on the screen, e.g. on
a Raspberry Pi or a large monitor whose desktop scales everything up. If the
interface ever gets too small to use, **Ctrl 0** puts it back to 100%.

## Theme

**Theme** chooses **Dark** (the default), **Light**, or **Follow system**,
which is dark or light as the computer is set and changes when it does
(Windows, macOS, and Linux desktops that publish a dark/light setting, such
as GNOME and KDE; on a Linux desktop that doesn't, it stays dark). It
changes every window -- the main window, extra receivers, Settings and
Discovery -- but the spectrum, waterfall and meters stay dark in both, so
signals look the same.
For easy reading, Light uses black text in a heavier font (Ubuntu Medium,
built in) than Dark's thin one.
Like UI Scale, it's kept for next time on this computer.

## Layout

**Layout** is **Auto** (the default), **Standard** (every control row in
the main window) or **Compact**, for a small screen such as the 7" 800x480
Raspberry Pi display -- see
[Compact layout](02-main-window.md#compact-layout-small-screens). **Auto**
uses Compact on a screen smaller than 1000x600, and Standard otherwise; the
size is in points, so at a UI Scale above 100% a screen counts as smaller.
Next to it, Auto says which it chose and the screen size it went by.
Like UI Scale, it's kept for next time on this computer.

## Fullscreen

**Fullscreen** makes the main window fill the screen, with no title bar --
see the end of
[Compact layout](02-main-window.md#compact-layout-small-screens). **F11**
switches it too, and the checkbox follows. Like UI Scale, it's kept for
next time on this computer, so hpsdr-rs starts fullscreen if you left it
that way; `--fullscreen` starts it fullscreen whatever is saved.

## Window sizes

The main window and each extra receiver window reopen at the size you
left them, for each radio. Their position is restored too, except on a
Wayland desktop (e.g. Raspberry Pi OS, most current Linux desktops), which
doesn't let programs see or choose where their windows go: the desktop places
them. To have positions restored there as well, start hpsdr-rs under X11
with `HPSDR_FORCE_X11=1 hpsdr-rs`.

## Display range

**Low** and **High** sliders (-180.0 to 0.0 dB) set the dB range the
spectrum trace is drawn against -- signals below **Low** sit at the bottom
of the pane, signals at or above **High** clip at the top. A separate pair
of sliders sets the same range for the waterfall.

If a strong or weak station always looks pinned to the top or bottom of the
display, adjust these.

**Auto**, next to the spectrum **Low** slider, continuously tracks the
lowest level currently shown in the trace and sets **Low** from it, so the
noise floor stays pinned near the bottom of the display without manual
re-adjustment as band conditions change (a few bins at each edge of the
trace are excluded from that tracking, and the result is smoothed, so it
doesn't jump on every noise spike or edge artifact). **On by default.**
While **Auto** is on, the **Low** slider is disabled -- turn **Auto** off
to set it manually
again. RX only; the TX range below is unaffected.

**Auto**, next to the waterfall **Low** slider, sets the waterfall's
contrast for you: **Low** follows the noise floor and **High** stays a
fixed **Span** above it, so signals look the same on any band, antenna or
attenuation. The floor is taken as the level 20% of the waterfall's newest line is below
(a few bins at each edge left out), so a busy band full of strong signals
doesn't pull it up, and **Low** sits 4 dB under it, leaving the noise a
dark, textured background. It settles over a few seconds, and in well
under a second after a big change such as a new band. While **Auto** is
on, the **Low** slider shows the level it's following and **High** is
replaced by **Span** (10 to 80 dB, 20 to start with): a smaller span
makes weak signals stand out more, a bigger one keeps strong signals from
all looking the same. **On by default** for a radio new to hpsdr-rs; a
radio set up before it keeps its own levels until you turn it on. It isn't followed while
transmitting, or for a second after, and turning it off leaves the
sliders where it had them. Extra receivers have their own, in their
Settings → Display.

The waterfall is cleared when you change band, by a band button or by
tuning, so the old band's lines aren't drawn with the new band's levels,
with **Auto** on or off. It starts again from the new band. Extra
receivers do the same.

## Update rates

**Spectrum rate** sets how many times a second the spectrum trace is
updated, and **Waterfall rate** how many lines a second the waterfall
adds: each 1 to 30, 10 to start with. They're independent, so you can
have, say, a lively trace at 20 a second over a waterfall that moves
slowly at 5 and shows more time. A faster waterfall scrolls faster, so
it covers less time on screen. Faster rates use more CPU, which matters
most on a Raspberry Pi. They apply to the main receiver, every extra
receiver and the TX spectrum, and are saved per radio. The web client
and hpsdr-remote choose their own rates.

## Waterfall palette

Four color palettes: **Fire, Ocean, Classic, Grayscale**. Pick whichever is
easiest to read for you.

## While transmitting

The spectrum/waterfall panes switch to a separate TX-specific display (fed
from your own transmitted signal, not off-air reception) while MOX is
active, since your TX signal is typically much stronger than anything
you'd receive. A second set of **Low**/**High** sliders (default -180.0 to
40.0 dB -- a wider range than RX, to accommodate that) controls this
separately, so tuning your RX display doesn't also require re-tuning it
every time you key up.

The shaded filter-passband overlay also switches to red/orange while
transmitting (blue for RX) and reflects the actual TX filter -- so it
shows what's really being transmitted, which can land on a different part
of the display than the RX passband once [Split](02-main-window.md#vfo-a--vfo-b--split)
is engaged.

![TX spectrum display](images/05-tx-spectrum.png)

---

[← RX](15-settings-rx.md) | [Index](README.md) | [TX →](17-settings-tx.md)
