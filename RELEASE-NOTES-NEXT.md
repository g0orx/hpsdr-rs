**Thank you to everyone who has helped test hpsdr-rs** and sent feedback: reports, logs, recordings and requests, and checking the fixes on your own radios. Most of what's in this release started there.

## Discovery

- **Radio not on the PC's network**: Discover now shows a radio's Status in red, **no DHCP address** or **different subnet**, when it answers from an address the PC can't send to: a 169.254.x.x address (it didn't get one from DHCP, often a loose cable or the radio booting before the router), or a different subnet from the network interface it was found on. Discovery is broadcast, so it finds such a radio, but Start would get no samples. Hover over it for what to do; the **No data from the radio** warning gives the same advice. See the [manual](https://github.com/g0orx/hpsdr-rs/blob/master/docs/manual/01-getting-started.md).

## Transmit

- **TX filter on a touch screen**: in **Settings → TX → TX filter**, **Low** and **High** are now sliders, in 10 Hz steps, with finger-sized **-** and **+** buttons either side that move them 50 Hz. Before, they were small boxes you had to drag, which was hard to set on a touch screen. The scroll wheel moves a slider 10 Hz. The two edges stay at least 100 Hz apart: taking High down past Low pushes Low down with it.

## Fixes

- **The radio comes back after a network outage**: with the network gone for a while (the cable out and Wi-Fi off, say), hpsdr-rs used to lose the radio for good: the first failed send ended the thread that talks to the radio, the radio's watchdog stopped it, and only restarting hpsdr-rs brought it back, while a TCI client still saw an open connection with nothing coming. Now every stream to and from the radio carries on through network errors, and logs them (the first, then every 10 seconds, and when it works again). A Protocol 2 radio starts again as soon as the packets reach it; a Protocol 1 radio is started again every 3 seconds until data comes. **No data from the radio** now also shows when data stops mid-session, not only when none ever came.
- **Raspberry Pi: hang with Settings open**: in the compact (full-screen) layout, with Settings open, a click on the main window (the spectrum, say) hid Settings behind it and hpsdr-rs froze. Drawing with OpenGL, as the Pi does, each frame waited for the screen to be ready for the hidden Settings window, which never came. hpsdr-rs now sets Mesa's `vblank_mode=0` on Linux, so it doesn't wait (unless you've set `vblank_mode` yourself, or `HPSDR_PRESENT_MODE=vsync`).

## Equalizer

- **Vertical sliders and level bars**: **Settings → Equalizer** now has a column for the Preamp and each band, as on a graphic equalizer: a vertical slider with its gain underneath. Beside each one, a bar shows how much audio there is in that band: the received audio while receiving, the microphone (after Mic Gain) while transmitting. Both are measured after the equalizer, so raising a slider raises its bar. See the [manual](https://github.com/g0orx/hpsdr-rs/blob/master/docs/manual/08-equalizer.md#level-bars).

## Front-panel controllers

- **Custom controller**: a new choice in **Settings → Controller**, **Custom (GPIO)**, for a front panel of your own on a Raspberry Pi's GPIO lines. You set how many encoders (up to 8) and switches (up to 24) it has, and each one's GPIO lines and action. Each encoder can be single or dual (top and bottom knobs), with or without a push button, half-step or full-step, and debounced or not (**No debounce**, for the VFO knob and optical encoders). A new encoder or switch takes the next free GPIO line, and a line used twice is shown in red. It starts as G0ORX's two-encoder, five-button controller: the left encoder (GPIO 17/27, push 22) as AF Gain, push Band Stack; the right one (GPIO 23/24, push 25) as VFO Tune, push VFO Step Size +; and five buttons on GPIO 5, 6, 13, 19 and 26 as MOX, Tune, Band down, Band up and Mode up. See the [manual](https://github.com/g0orx/hpsdr-rs/blob/master/docs/manual/25-controller.md#custom-gpio).
- **Push buttons debounced for 50 ms** (was 25 ms) on every GPIO controller: a button whose contacts bounced on release could act twice from one press.
- **Encoder names**: Settings → Controller now names every encoder by its number (Encoder 1, Encoder 2...), the VFO knob too, rather than calling one of them VFO.
- **Band Up / Band Down** (controller buttons and MIDI) now step through Gen and the transverters too, in the same order as the band buttons, rather than only the ham bands.
- **Controller trace**: starting hpsdr-rs with `HPSDR_CONTROLLER_TRACE=1` logs every edge on the controller's GPIO lines and each encoder's steps, to see what a knob that misbehaves is sending.
