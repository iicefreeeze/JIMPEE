# Mixer routing that does what it shows — design

**Why:** several mixer controls are displayed and saved but have no effect. Every visible
control must either work or say clearly that it is inactive.

## Goals
1. The output device picked on Game / Chat / Media / Aux is really used, with or without a virtual cable.
2. The user chooses which channel each virtual cable serves. When the Direct Mic APO already
   handles the microphone, a lone `CABLE Input` serves Chat by default instead of Mic.
3. A channel page without a cable says "inactive" for EQ & effects and explains what to do.
4. An app that starts later gets its channel's volume within a few seconds, tray included.
5. The device list refreshes itself, and a saved headset or mic is used again as soon as it returns.

**Non-goals:** new virtual audio driver, installing more than one cable, UI translation, engine rewrite.
**Must not happen:** audio restarting on every device event; JIMPEE rendering into its own cable;
volumes the user changed in the Windows mixer being overwritten in a loop; an app left silent on a
cable after JIMPEE quits normally.

## Approaches
- **A. One pure routing plan (chosen).** `EnginePlan::resolve(config, devices, apo_installed)` decides
  everything; engine, session worker and UI read it. Testable without Windows, and comparing two
  plans tells whether a device event really needs an engine restart.
- **B. Patch each spot.** Smaller diffs, but the cable/channel/output rules would be duplicated in
  the engine, the drivers page and the session code, which is how they drifted apart.
- **C. Per-app loopback capture instead of cables.** No cable needed, but the original sound would
  still play next to the processed one. Rejected.

## Behaviour
- **Cable → channel:** explicit choice (stored in the existing `virtual_endpoint_id`) first, then
  detection by name. A device used as Master, channel or active stream output is never used as a cable.
- **Output, channel with cable:** the engine renders that channel to its own device.
- **Output, channel without cable:** the channel's apps are moved with Windows' per-app output setting.
  "Follow Master" gives the app back to Windows. JIMPEE only undoes what it set itself
  (`app_output_pins`), so choices made in Windows are kept.
- **Missing device:** falls back to Master / Windows default; the saved choice is kept.
- **Windows default is a virtual cable:** never followed; the first physical device is used.
- **New apps:** each new audio session gets its channel's volume and output once.
- **Quit:** running apps placed on a cable go back to the Windows default output.
