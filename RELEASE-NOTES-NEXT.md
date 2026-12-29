**Thank you to everyone who has helped test hpsdr-rs** and sent feedback: reports, logs, recordings and requests, and checking the fixes on your own radios. Most of what's in this release started there.

## Transmit

- **TX filter on a touch screen**: in **Settings → TX → TX filter**, **Low** and **High** are now sliders, in 10 Hz steps, with finger-sized **-** and **+** buttons either side that move them 50 Hz. Before, they were small boxes you had to drag, which was hard to set on a touch screen. The scroll wheel moves a slider 10 Hz. The two edges stay at least 100 Hz apart: taking High down past Low pushes Low down with it.

## Front-panel controllers

- **Controller 3**: a new choice in **Settings → Controller**, for a Raspberry Pi controller with two encoders with push buttons and five push buttons, all on GPIO lines. The left encoder (GPIO 17/27, push 22) starts as AF Gain, push Band Stack. The right one (GPIO 23/24, push 25) is the VFO knob, push VFO Step Size +. The five buttons, left to right on GPIO 5, 6, 13, 19 and 26, start as MOX, Tune, Band down, Band up and Mode up. All of them can be changed in the tab. Its VFO knob is mechanical, so it's debounced like the other encoders. The [manual](https://github.com/g0orx/hpsdr-rs/blob/master/docs/manual/25-controller.md#controller-3) has the wiring.
- **Controller trace**: starting hpsdr-rs with `HPSDR_CONTROLLER_TRACE=1` logs every edge on the controller's GPIO lines and each encoder's steps, to see what a knob that misbehaves is sending.
