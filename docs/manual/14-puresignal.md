[← PA Calibration](13-pa-calibration.md) | [Index](README.md) | [RX →](15-settings-rx.md)

# Settings: PureSignal

Open **Settings...** from the main window, then the **PureSignal** tab.
PureSignal predistorts your TX signal to linearize your amplifier, reducing
splatter/IMD. It's mutually exclusive with [Diversity](07-diversity.md) --
both reserve extra receiver resources on the radio in incompatible ways, so
only one can be enabled at a time.

The tab is hidden on radios this doesn't support: Metis, the original
Hermes-Lite and the ANAN-10E/100B (their two receivers can't spare the
feedback pair), Hermes-class
boards (Hermes, Hermes II, Atlas -- and radios that report as one, such as
the Brick2) on Protocol 2, and the receive-only USB devices.

![PureSignal settings tab, enabled and Running](images/08-puresignal-tab.png)

## Enabling

Check **Enable PureSignal**. This takes effect immediately -- no
reconnect needed, and it can be toggled on/off freely. Note that on a
PureSignal-capable radio, the two feedback receivers PureSignal needs are
reserved for the whole session as soon as you connect, whether or not
PureSignal is actually enabled -- so [Extra Receivers](03-extra-receivers.md)'
maximum count is 2 lower than the radio's full capacity on any such radio.

## Freeing the feedback receivers

If you don't use PureSignal, uncheck **Reserve receivers for PureSignal**
at the top of the tab and reconnect. The two feedback receivers then
become ordinary receivers you can open with **Add Receiver**, and
**Enable PureSignal** is greyed out for that session. Check it again and
reconnect to get PureSignal back. The setting is saved, so it stays as
you left it on later connects.

On Protocol 1, the reserved receivers run all session at the radio's
sample rate, and at 384 kHz an Angelia or Orion's five receivers need
more than 100 Mbit Ethernet carries (the radio loses sync). So when they
wouldn't fit, the reservation is skipped for that session and this tab
says so: choose a lower sample rate and reconnect to use PureSignal.
While a reservation is in place, the sample rates it can't fit are greyed
out in Settings → RX. Protocol 2 radios have no such limit.

Once enabled (and TX armed), the rest of this tab's controls appear:

- **Running (continuous auto-calibrate)** checkbox.
- **OneShot** -- applies the last good correction table instead of
  continuing to relearn. Calibrate with Two Tone (envelope-rich) first,
  then enable OneShot before running constant-envelope digital modes
  (FT8 etc.) -- their TX envelope can't sweep the full amplitude range a
  correction table needs to keep relearning from, so Running above will
  never settle on that traffic.
- **Calibrate Now** -- runs one manual calibration pass on top of Running
  above, e.g. after changing drive or band.
- **Feedback level** -- a colored readout of the feedback receiver's signal
  strength: red below 90 (too weak), yellow 90-127, green 128-181 (ideal),
  blue 182-256, red above 256 (too strong). Despite the "ideal" range, this
  is a rough guide, not a hard requirement -- calibration has been
  confirmed working well outside it, as long as HW Peak (below) is right.
- **Correcting** -- yes/no, turns green once PureSignal is actively
  applying correction.
- **State** -- WDSP's own live calibration-state-machine value, shown as
  text (`RESET`, `WAIT`, `MOXDELAY`, `SETUP`, `COLLECT`, `MOXCHECK`,
  `CALC`, `DELAY`, `STAYON`, `TURNON`), matching piHPSDR/deskHPSDR's own
  PureSignal dialog. With Running enabled and MOX held, watching this
  cycle through `SETUP`/`COLLECT`/`CALC` on its own (without needing to
  press Calibrate Now) confirms continuous auto-calibrate is genuinely
  retrying rather than stuck.
- **Curve fit status** -- only shown while not Correcting and something's
  nonzero. Five hex codes (rx-scale/magnitude/cos-phase/sin-phase/solution
  check) identifying which stage of the correction-table fit failed. A
  nonzero code often reflects a real limit of the feedback signal itself
  (e.g. too little SNR at low drive for the calibration signal in use)
  rather than a bug -- try adjusting attenuation or drive first.
- **Measured peak TX** -- the actual envelope peak PureSignal is currently
  measuring.
- **Feedback Attenuation** (non-HermesLite boards) -- 0-31 dB, adjust to
  keep Feedback Level in the ideal range. Same underlying value as
  [Settings: TX](17-settings-tx.md)'s **TX ADC0 Attenuation** -- it isn't
  PureSignal-specific, it protects ADC0 from this radio's own TX leakage
  generally, PureSignal or not.
- **Auto Attenuate (Two Tone)** (non-HermesLite boards) -- periodically
  nudges Feedback Attenuation toward a feedback level of ~152, then
  re-calibrates, so you don't have to tune it by hand. Needs Two Tone (or
  other PS-driving TX audio) and MOX active to have anything to act on.
- **HW Peak** -- 0.0-1.0. See below; this is the setting that actually
  matters most.
- **MOX Delay**, **Loop Delay**, **TX Delay** -- advanced timing
  parameters, rarely need changing from their defaults.

The correction table auto-saves the first time calibration succeeds each
session, and auto-restores from disk the next time you enable PureSignal on
the same radio -- there's no manual save/restore step.

## Calibration procedure

**HW Peak** is the one setting that actually matters, and the first thing
to change if calibration won't complete or **Correcting** never turns on.
It has to track the *real* envelope peak your radio produces at whatever
drive level you're actually calibrating at -- it is **not** a fixed
per-board constant to leave alone.

1. Set **Tune Power** (Settings → TX) low -- start around 10-15% of the
   radio's maximum (10-15 W on a 100 W radio).
   PureSignal calibration works best at a low real TX drive level, not a
   normal operating power.
2. Press **TWO TONE** on the main window (not **TUNE** -- a steady tone's
   constant envelope can never fill PureSignal's calibration buckets) and
   watch **Measured peak TX** in this tab for a few seconds.
3. Set **HW Peak** to just above whatever Measured peak TX settled at.
4. Re-engage **TWO TONE**. **Correcting** should turn on within a few
   seconds. If it doesn't:
   - Stuck with Feedback Level at 0 and no progress: HW Peak is likely
     still too far from the true peak -- recheck Measured peak TX and
     adjust again.
   - **Correcting** flickers on/off or never turns on despite Feedback
     Level being nonzero: try nudging Tune Power up or down a little and
     repeat from step 2 -- the exact drive level a clean calibration
     converges at is somewhat radio-dependent.

![PureSignal while transmitting: Feedback level 132, collecting samples to calibrate](images/08-puresignal-correcting.png)

---

[← PA Calibration](13-pa-calibration.md) | [Index](README.md) | [RX →](15-settings-rx.md)
