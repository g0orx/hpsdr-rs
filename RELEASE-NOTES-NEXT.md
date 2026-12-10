**Thank you to everyone who has helped test hpsdr-rs so far**: trying test builds, reporting problems, sending logs and recordings, and checking the fixes on your own radios. Much of what works today, on radios I don't have, is down to you.

## Receive

- **Waterfall Auto** (Settings → Spectrum, and in each extra receiver's settings): the waterfall's Low follows the noise floor and High stays a set **Span** above it (20 dB to start with), so signals keep the same contrast on any band, antenna or attenuation, from 160m to QO-100. The floor is the level 20% of the waterfall is below, so a busy band full of strong signals doesn't push the weak ones into the black. It settles over a few seconds, catches up quickly after a band change, and holds while transmitting. On by default for a radio new to hpsdr-rs; a radio already set up keeps its own waterfall levels until you click **Auto**.

- **Spectrum rate and Waterfall rate** (Settings → Spectrum): how many times a second the spectrum trace updates and how many lines a second the waterfall adds, each 1 to 30 (10 as before), set separately, for every receiver and the TX spectrum. The spectrum's frames are now evenly timed at the rate set: before, 10 a second came out as about 9.4.

- **Transverter band edges**: with a transverter selected, the spectrum shows only that transverter's band edges. Before, the HF band its IF sits in showed its edges too (10m's on a 2m transverter with a 28 MHz IF), and without a transverter, every transverter's edges showed on the band holding its IF.

## Transmit

- **Tune Power is now in watts** (Settings → TX), as in Thetis: TUNE and TWO TONE transmit at that power whatever TX Power is set to, instead of a percentage of it. It can be changed while tuning, and TCI's `tune_drive` sets it as a percentage of Max TX Power. A radio starts at a tenth of Max TX Power (10 W on a 100 W radio, 1 W on a Hermes Lite 2); the old percentage isn't carried over, so **check Tune Power before you next tune**. On a Pluto it's in dB, as its TX Drive.

- **CW: the first element is no longer clipped** when a key, paddle or keyer (a Winkeyer, for example) is plugged into the radio's own CW jack, on a Protocol 2 radio (ANAN, or an ANAN G2). The radio starts transmitting as soon as it's keyed, before hpsdr-rs turns on MOX, but until then the PA wasn't enabled and the drive was 0, so the first dot or dash went out short or not at all (TI5 was copied as EI5). The PA and drive are now set in CW whenever transmitting is allowed on that frequency. Thanks to the user who reported it and tested the fix on a G2.

- **Radio Mic Boost (20 dB)** (Settings → TX, under TX audio source): 20 dB more gain, in the radio, on its own mic input, for a mic with a low output, as in piHPSDR. Off to start with and saved per radio; the local mic and TCI audio aren't affected. Turn Mic gain down before switching it on. Not shown for a radio without the setting, such as a Hermes Lite 2.

## Windows

- The installer now allows hpsdr-rs through Windows Firewall, on every network profile, as Thetis's installer does. Before, if the "allow access" prompt the first time hpsdr-rs ran was cancelled, or the cable to the radio counted as a Public network, a Protocol 2 radio such as an ANAN-8000DLE was found but none of its receive data got through. Installing this version over an older one adds the rule (it shows as **hpsdr-rs**, Profile **All**, in Windows Defender Firewall's Inbound Rules); uninstalling removes it. Thanks to the user who reported it and confirmed the cause.

## General

- If a radio is started but nothing arrives from it, **No data from the radio** shows in red below the S-meter after 3 seconds, with what to check, and the log says which of the radio's ports did answer (Protocol 2), so a firewall is easy to tell from a network problem.
- **Light theme easier to read**: its text is now black instead of grey, in Ubuntu Medium (built in) instead of egui's thin Ubuntu Light. The Dark theme is unchanged.
- **Stop is beside Power**, and **Settings...** is larger, at the top of the main window.
- **The VFOs' last 3 digits (the Hz) are smaller**, so the MHz and kHz stand out, as on many radios. Scrolling over any digit still steps it.
- **Small screens**: on a narrow screen (an 800-wide one, for example) Settings..., Add Receiver, Power and Stop go on a line of their own under the VFOs, instead of under the S-meter.
- **The window fits the screen**: a main window last left bigger than the screen it opens on (saved on a bigger screen, at another resolution, or on the other of two screens) opens maximized instead of hanging off the edges; an extra receiver window is shrunk to fit.
- **Scroll bars you can see on a touch screen**: in Settings and every other window that scrolls, the scroll bars now show whenever there's more to scroll to, and are wide enough to drag with a finger. Before, they only appeared with a mouse pointer over them, so on a touch screen (a G2 Ultra's, for example) nothing showed that Settings scrolls.
- **Virtual audio devices on Linux** (Settings → Audio, and each extra receiver's Output device): PipeWire's and PulseAudio's own devices are now listed first, under the names pavucontrol shows, including virtual ones you've made and each output's **Monitor of ...** as an input. Before, only ALSA's devices were listed. It needs `libasound2-plugins` and `pulseaudio-utils`, which the .deb recommends, so apt normally installs them with it.

## Manual

- New **Quick Start** chapter: the two ways to set up -- hpsdr-rs on your computer with any radio (an ANAN G2 running p2app included), or on a G2's own Raspberry Pi in place of p2app, not both -- with a diagram of each, and what to check when a radio is found but no signal arrives (Windows Firewall, two network connections on one network, VPN).
- The ANAN G2 chapter and the G2 Ultra front panel now have screenshots.
