# Changelog

## [2026.12.05-11cafa5f] - 2026-12-05

Tap-to-Run scenes work again. Govee shut down the server the bridge used to load them,
so on 2026.09.16 the scenes stopped working once the saved login expired or you pressed
Purge Caches. Fan, purifier and humidifier cards now show what the device reports instead
of the setting you asked for, so a failed command no longer looks like it worked.

### Before you update

- Fan, purifier and humidifier cards can take a few seconds to show a change. Unless
  the device reports its state over LAN (or, for lights and the H7160, over AWS IoT),
  the bridge reads its state from the Govee cloud about 5 seconds after the command, and
  once more 15 seconds later if the first read shows no change.
- Commands on entity topics (fan, switch, number, select, light and light segment,
  humidifier, target temperature, music sensitivity and the Scene Next and Scene
  Previous buttons) must target a control the device shows in Home Assistant. Other
  device and topic combinations are ignored, and the add-on log names the refused topic.
  Target temperature still accepts either °C or °F. If the bridge cannot work out all of
  a device's controls, it passes the command on as before. The scene select of a device
  that lists scenes or modes accepts commands while its scene list is reloading.
- Entity IDs and command topics stay the same. No configuration changes are needed.
- With two-factor sign-in you may sometimes get two code emails close together, because
  Tap-to-Run and device discovery can sign in at the same moment. Use the newest code;
  the earlier one no longer works.

### Fixes

- Tap-to-Run scenes load with your normal Govee account login. If a later refresh fails,
  the scenes you already have stay available and the bridge tries again at most every
  five minutes. The approach follows UPEngineer's fix in the upstream project.
- Work-mode sliders use the range the device lists (on the H7124 gear mode, 1–3 for Low,
  Medium and High), and values the device does not list are refused before anything is
  sent.
- Appliance nightlights keep their last known state, brightness and colour when an AWS
  IoT update leaves them out, and regular cloud polls refresh them even while IoT
  updates keep arriving.
- When a device's controls change while the add-on is running, Home Assistant gets the
  new settings before the next state update, and controls the device no longer has are
  removed. For devices in the Govee API-key device list, a control is removed only once
  two lists Govee sends in a row leave it out (at least 10 minutes apart), so a single
  incomplete list no longer costs you its name, area or icon. Unchanged settings are
  not resent. If the one-click or work-mode lookup fails, or Govee sends mode names the
  bridge cannot match to their speed values, the existing entities are kept rather than
  removed. A device list an earlier version cached, used while Govee's API fails right
  after the update, never counts toward a removal. A control that appears while the
  add-on runs is marked available without waiting for a restart, and a new Scene Info
  sensor also publishes the scene catalog.
- A failed scene lookup no longer stops a device's other controls and their state from
  updating in Home Assistant, and no longer removes the scene select or empties the
  effect list of a light or nightlight.
- A failed cloud status poll is retried after about 1, 2, 4 and 8 minutes, then at the
  device's regular poll interval (15 minutes for most devices) until it succeeds, instead
  of on every 30-second pass.
- These fix two known issues from 2026.09.16: the fan card showing a speed the device
  didn't accept, and fans keeping an old speed range after their work modes change.
- Updated networking and TLS libraries close most known security advisories; one, in
  the bundled SQLite library, remains.

### Known issues

- Controls that disappeared while the add-on was stopped, including a work-mode slider
  this version no longer creates because the device lists no usable range, stay in
  Home Assistant, and so do the entities of a device Govee no longer lists. Delete them
  in Home Assistant by hand.
- If the scene lookup fails while the add-on starts or Home Assistant restarts, the
  scene select is missing from Home Assistant until the scenes load, and a light or
  appliance nightlight shows no effects for that time. If the one-click lookup fails then,
  one-click scenes are missing until you press Purge Caches or restart Home Assistant or
  the add-on.
- If two Govee device lists in a row leave out a control the device still has, Home
  Assistant removes that entity with its customisations. The scene select of a device
  that has scenes is removed at the next device list after Govee's scene list for it
  comes back empty. That can happen seconds later, without a new scene request. Devices the Govee API key does not list (LAN-only setups, or email and
  password without an API key) and one-click scenes are removed after a single list
  that leaves them out.
- While Govee leaves a control out of its device list, the entity stays in Home
  Assistant but its commands are refused until Govee lists it again. If Home Assistant
  restarts in that time, the entity shows as unavailable instead. If the add-on
  restarts in that time, a control Govee really dropped is never removed and has to be
  deleted in Home Assistant by hand.
- After a command, a fan, purifier or humidifier card can keep its old value until the
  next regular poll (about 15 minutes) when the cloud has not caught up by the second
  read, a read fails, the first read picks up an unrelated change, or a second command
  to the same device within about 5 seconds skips its read.
- When an H7124 is switched off from the Govee app or its button, its nightlight can
  show as on, with its last scene, until the next cloud poll.
- A work-mode slider whose listed values have a gap (for example 1, 2 and 4) still
  offers the missing value. The bridge refuses it and logs the refusal, but Home
  Assistant shows no error.
- With a Govee TV Backlight 3 Pro (H66A1) on the account, the Govee API device list can
  fail to load and the add-on stops at startup. A fix is waiting on test data
  ([#68](https://github.com/florianhorner/govee2mqtt-extended/issues/68)).
- On an account with two-factor sign-in, pressing Purge Caches also drops the saved login,
  so the next restart needs a new code from Govee
  ([#70](https://github.com/florianhorner/govee2mqtt-extended/issues/70)).
- If you press Purge Caches while Govee's login is failing, Tap-to-Run scenes stay
  listed but do nothing until the login works again. Then press Purge Caches once more,
  or wait five minutes and restart. On a first start with a failing login, Tap-to-Run
  scenes stay empty for about five minutes.

### Thanks

[@riobabilon](https://github.com/riobabilon) reported the Tap-to-Run outage, and Paulo Silveira
([@peas](https://github.com/peas)) traced the lost 2FA login to Purge Caches.
[@Rygar82](https://github.com/Rygar82) reported the H66A1 startup failure.
