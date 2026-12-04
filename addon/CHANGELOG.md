# Changelog

## Unreleased

Fan, purifier and humidifier power, speed and mode now show what the device reports
instead of the setting you asked for, so a failed command no longer looks like it
worked. Work-mode sliders use the range the device lists (on the H7124 gear mode, 1–3
for Low, Medium and High), and values the device does not list are refused before
anything is sent.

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

### Fixes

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

### Known issues

- Controls that disappeared while the add-on was stopped, including a work-mode slider
  this version no longer creates because the device lists no usable range, stay in
  Home Assistant. Delete them there by hand. So do the entities of a device Govee no
  longer lists at all.
- If the scene lookup fails while the add-on starts or Home Assistant restarts, the
  scene select is missing from Home Assistant until scenes load again, and a light or
  appliance nightlight shows no effects for that time. If the one-click lookup fails then,
  one-click scenes are missing until you press Purge Caches or Home Assistant or the
  add-on restarts again.
- If two Govee device lists in a row leave out a control the device still has, Home
  Assistant removes that entity with its customisations. The scene select of a device
  that has scenes is removed at the next device list after Govee's scene list for it
  comes back empty, which can be seconds later, even if the scene list was not asked
  again. Devices the Govee API key does not list (LAN-only setups, or email and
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

## [2026.09.16-ca472450] - 2026-09-16

Govee fans and air purifiers now show up as fan cards. Lights with music mode get a sensitivity slider, two-factor sign-in emails you the code on its own, and switching an H7124's fan on or off leaves its nightlight alone.

### Before you update

Air Quality and Filter Life on air purifiers now publish a plain number. If a template reads them through `value_json.value`, drop the `.value` part or it will come back empty. Temperature and humidity sensors now show unknown when a reading is missing, instead of holding the last value.

If you have ever posted an add-on log in a GitHub issue or a forum thread, clear it and consider changing your Govee password. All earlier builds of this fork, from 2026.03.16 through 2026.08.06-bf75797f, copied Govee's raw login response into the log when a login failed or came back in a shape the bridge couldn't parse. When that happened to a successful login, the logged response included your account's authentication token. This version keeps it out of the log.

### What's new

- Fans and air purifiers get a fan card with an on/off button, plus a speed slider and preset modes when the device lists them. Your existing entities stay where they are. This needs a Govee API key.
- On an H7124, the fan's power button no longer switches the nightlight too. The nightlight may flicker while the bridge puts it back, and if that fails the error shows up in the add-on log.
- Air Quality moves onto the main device card, and both purifier sensors record long-term statistics.
- Lights with music mode get a Music Sensitivity slider, which applies to the next `Music:` effect you pick. This also needs a Govee API key.
- Turn on `music_palette` to give music mode your own colours over LAN. It's off by default, and nobody has confirmed the palette writes on anything other than an H607C yet.
- If your account uses two-factor authentication, the bridge asks Govee to email you the code. Start without a code, paste it into `govee_2fa_code`, restart, then clear the field.
- Effect and scene lists no longer contain blank entries that failed when picked.
- A device that stops answering on your network gets 3 status queries instead of up to about 29, and one device with broken metadata can no longer stop the others from registering.

### Known issues

- Music Sensitivity goes back to the default when the add-on restarts.
- Without an AWS IoT connection, the fan card can show a speed the device didn't accept.
- If a platform data refresh changes a fan's work modes, Home Assistant keeps the old speed range until you purge caches or restart the add-on.

### Thanks

Paulo Silveira ([@peas](https://github.com/peas)), the first outside contributor to get pull requests merged into this fork, wrote the LAN music palette and the IoT work-mode reporting, and reported the two-factor sign-in trap with a working workaround. [@PhotonSpheres](https://github.com/PhotonSpheres) spotted that the H60B0 is a floor lamp, and [@VIDIVERSE](https://github.com/VIDIVERSE) reproduced the two-factor failure.

The [full release notes](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.09.16-ca472450) list the MQTT topics, entity IDs and template details.
