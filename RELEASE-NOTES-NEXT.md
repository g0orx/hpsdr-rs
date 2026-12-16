**Thank you to everyone who has helped test hpsdr-rs** and sent feedback: reports, logs, recordings and requests, and checking the fixes on your own radios. Most of what's in this release started there.

## Audio to the radio

For **Settings → RX → Send RX audio to radio**, which plays received audio on the radio's own speaker or headphones:

- **Stereo, with Audio Pan**: the radio now gets what the PC speakers get, left and right, with Audio Pan and binaural. Before, it got one channel in both ears, so Pan did nothing there.
- **Extra receivers too**: each extra receiver's Settings has **Send audio to radio**, mixing it in with the main receiver at its own Audio gain. Pan the main receiver to one ear and RX2 to the other to hear both at once.
- **Mute** now silences the audio sent to the radio too, each receiver's for its own. Before, it only silenced the PC, so with output **None (radio only)** it did nothing.
- **Swap left and right**: radios don't all play the two channels the same way round. This starts as Thetis does: on for Protocol 2 radios other than Hermes, ANAN-10 and ANAN-100, off for the rest. If Pan comes out reversed in the radio's headphones, change it.

## Hermes Lite 2

- **HL2 clocks** (**Settings → RX**, Hermes Lite 2 on Protocol 1), as in Thetis for the HL2:
  - **CL1: external 10 MHz reference** locks the HL2's clock to a 10 MHz reference connected to its CL1 jack, a GPS-disciplined oscillator for example. Leave it off with nothing connected there: without a reference, the HL2 can't receive.
  - **CL2 output** puts a clock on the CL2 jack, for other equipment, at a frequency you set from 1 to 200 MHz (10 MHz to start with).

  Both are written to the HL2 as soon as they change and are saved with each radio's settings. With both left off, as before, nothing is sent. (Issue #20.)

## Transmit

- **ANAN G2: XLR mic input**: **Settings → TX → Radio mic input: 3.5 mm / XLR** chooses which of the G2's mic sockets it uses, as in Thetis and deskHPSDR. It starts on 3.5 mm and is saved with each radio's settings. It applies when TX input is the radio's mic, with the G2 running p2app or hpsdr-rs on its own Raspberry Pi.

## MIDI

- **VFO tuning follows the VFO step**: a MIDI wheel bound to **VFO Tune** or **VFO B Tune** now moves by the VFO step (the VFO-A step box), landing on multiples of it, as the mouse wheel and a front-panel controller's VFO knob do. Before, it moved a fixed 10 Hz a message whatever the step. **Sensitivity** on these bindings is now VFO steps per message (1.0, one step); below 1, fractions carry over (0.25 is a step every fourth message). If you lowered Sensitivity to tame a jog wheel, you may want a smaller VFO step or a different Sensitivity now.
- **Tuning accelerates when the wheel is turned quickly**: one step a message when turned slowly, rising to 10 steps a message when turned fast, and back to one step after a pause or a change of direction, so landing on a frequency works as before. **Settings → MIDI → Accelerate VFO tuning when turned quickly**, on by default.
