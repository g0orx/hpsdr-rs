**Thank you to everyone who has helped test hpsdr-rs** and sent feedback: reports, logs, recordings and requests, and checking the fixes on your own radios. Most of what's in this release started there.

## Transmit

- **ANAN G2: XLR mic input**: **Settings → TX → Radio mic input: 3.5 mm / XLR** chooses which of the G2's mic sockets it uses, as in Thetis and deskHPSDR. It starts on 3.5 mm and is saved with each radio's settings. It applies when TX input is the radio's mic, with the G2 running p2app or hpsdr-rs on its own Raspberry Pi.

## Audio

- **Linux startup crash after choosing a radio**: long PipeWire/PulseAudio device names (including USB monitor sources) no longer overflow older ALSA libraries during device enumeration. The names shown in Settings and saved audio selections are unchanged.

## MIDI

- **VFO tuning follows the VFO step**: a MIDI wheel bound to **VFO Tune** or **VFO B Tune** now moves by the VFO step (the VFO-A step box), landing on multiples of it, as the mouse wheel and a front-panel controller's VFO knob do. Before, it moved a fixed 10 Hz a message whatever the step. **Sensitivity** on these bindings is now VFO steps per message (1.0, one step); below 1, fractions carry over (0.25 is a step every fourth message). If you lowered Sensitivity to tame a jog wheel, you may want a smaller VFO step or a different Sensitivity now.
- **Tuning accelerates when the wheel is turned quickly**: one step a message when turned slowly, rising to 10 steps a message when turned fast, and back to one step after a pause or a change of direction, so landing on a frequency works as before. **Settings → MIDI → Accelerate VFO tuning when turned quickly**, on by default.
