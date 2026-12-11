## General

- **RX 1, RX 2, ... buttons to find a receiver's window**: while any extra receiver is open, every receiver window has a row of buttons, one per receiver window, RX 1 being the main window: in the main window next to **Add Receiver** (in the compact layout, under **Menu**), and in each extra receiver's window next to its **Settings...**. Press one to bring that window to the front. On a small screen, or with the main window full screen, a receiver's window was easily lost behind the main window. On Linux with Wayland (a Raspberry Pi, for example), where a program can't raise its own windows, a receiver's window is closed and opened again at the same size, and **RX 1** minimizes the extra receivers' windows to uncover the main window.
- **Settings: the Spectrum tab is now Display**, as it has the UI scale, theme and layout as well as the spectrum and waterfall (an extra receiver's Settings too), and the tabs are in alphabetical order (Controller had been out of place).

## Audio

- **Each audio device is listed once** (Settings → Audio, and each extra receiver's Output device). On Linux, ALSA offers each sound card several ways (hw:, plughw:, hdmi:, dmix:, front:, surround..: and more), all under the same name, so a card could be listed a dozen times. Picking one of them used the first with that name, often the raw hw: device, which can't open while PipeWire is using the card, so the audio fell back to the system default. Now each name is listed once, and opens the way most likely to work. Thanks to the user who reported it.
