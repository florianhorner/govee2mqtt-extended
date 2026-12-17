# Changelog

## [2026.12.14-2d2f5e01] - 2026-12-17

If your Home Assistant database kept growing, this bridge was likely part of it: each
device's Status sensor changed on every poll, so Home Assistant saved a new copy each
time, about every 30 seconds for devices on your local network. This update stops most
of those copies. Your devices, entities and settings stay as they are.

### Before you update

- One thing goes away: the `updated` time inside the Status sensor's details (`iot`,
  `lan`, `http` and `overall`). If an automation or template reads it, for example
  `state_attr('sensor.<device>_status', 'overall').updated`, it gets nothing after the
  update, so change it first.
- The sensor's state (Available or Missing) is only recalculated when the bridge hears
  from the device, Home Assistant restarts or Govee's device list changes, so a device
  that goes silent can keep showing Available for a long time. The bridge's web UI still
  shows when each device last reported.

### Fixes

- The Status sensor leaves the poll time out of its details, so they no longer change on
  every poll ([#76](https://github.com/florianhorner/govee2mqtt-extended/pull/76)).
  Devices that report a work mode through Govee's cloud still update `mode_updated` with
  each such report, so their details change then.
- The update doesn't delete anything. Home Assistant drops the old rows on its own when
  the recorder purges history, after 10 days by default, and the database file shrinks
  once Home Assistant repacks it, once a month by default.
- The rest of the Status details stays: power, brightness, colour, scene, `mode` and
  `mode_updated`, and the Platform API details.

### Known issues

- An H66A1 TV Backlight 3 Pro on your Govee account can stop the bridge from starting
  ([#68](https://github.com/florianhorner/govee2mqtt-extended/issues/68)).
- Purge Caches also clears the saved Govee login. With two-factor login, the next sign-in
  needs a fresh code. If you press it while Govee's login is down, your Tap-to-Run scenes
  can stay listed but do nothing; once sign-in works again, wait five minutes and restart
  the add-on ([#70](https://github.com/florianhorner/govee2mqtt-extended/issues/70)).
- Two Tap-to-Run scenes with the same name, in groups with the same name, share one Home
  Assistant scene and only one of them runs. Rename one in the Govee app to use both.
- A control that disappeared while the add-on was stopped can leave an old entity behind
  in Home Assistant. You can delete it by hand.
- The other known issues listed for [2026.12.05](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.12.05-11cafa5f)
  still apply. If you're updating from an earlier version, read its "Before you update"
  notes too.

### Thanks

[@cchip201](https://github.com/cchip201) traced the growth to the Status sensor (17 of
them had filled 3.8 GB of a 19 GB database) and wrote the fix.
