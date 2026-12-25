# Frequently Asked Questions

## Where is the "Govee to MQTT" device?

When Govee2MQTT starts, it creates a special device called **"Govee to MQTT"**
in Home Assistant (under the MQTT integration in Settings → Devices & Services).
This is the bridge itself — not one of your Govee devices. It contains:

- A **"Purge Caches"** button — forces Govee2MQTT to re-fetch device data from Govee's servers. Use this after adding new Tap-to-Run shortcuts or if devices seem stale. It also drops the saved Govee login, so the bridge signs in again right away. On accounts with two-factor login, Govee can refuse that sign-in until you enter a code; the bridge then asks Govee to email one, which makes any earlier code invalid. If an email arrives, put the newest code in `govee_2fa_code` and restart (steps 2 and 3 of the [2FA steps](CONFIG.md#two-factor-authentication-2fa)), and don't press Purge Caches again until the bridge has restarted with it. Tap-to-Run scenes can't load until five minutes after the failed sign-in; if a new shortcut is still missing after your restart, restart again once those five minutes have passed.
- A **"Version"** sensor — shows which version of Govee2MQTT is running.
- **Tap-to-Run** scenes — if you've set up shortcuts in the Govee Home app, they appear here as Scene entities. Tap-to-Run uses the Govee account login (email and password). If Govee's login fails while the bridge is running, the scenes you already had keep working. If you press Purge Caches while the login is failing, the scenes stop working until the login works again: they may stay listed, but pressing one does nothing, and the add-on log shows the failure. A failed attempt is retried at most once every five minutes. Once the login works, listed scenes work again after those five minutes; to bring back scenes that are missing, restart Home Assistant or the bridge after that.

## What is MQTT?

MQTT is a messaging protocol — think of it as a shared mailbox that
Govee2MQTT and Home Assistant both use to communicate. You need an MQTT
"broker" (server) running for this to work. The easiest option is the
[Mosquitto app](https://www.home-assistant.io/integrations/mqtt/) for
Home Assistant.

## Why can't I turn off a Segment?

Govee's API only supports setting brightness and color for segments — not
power state. However, Home Assistant assumes every light entity has a power
toggle, so one appears in the UI even though it has no effect.

This is a Home Assistant limitation and cannot be removed from the light
entity UI.

## Why is my control over a Segment limited?

Govee2MQTT passes your control requests directly to the Govee device.
What happens after that depends on the device's firmware. Some devices are
more flexible than others — for example, some cannot set segment brightness
to 0, while others tie segment brightness to the main light's brightness.

Govee2MQTT has no way to override this device-specific behavior.

## How do I enable Video Effects for a Light?

Govee's API does not expose video effects directly. To make them available
in Home Assistant:

1. Open the **Govee Home** app and create a **Tap-to-Run** shortcut or a
   saved **Snapshot** that activates the desired video effect.
2. In Home Assistant, go to the **"Govee to MQTT"** device in the MQTT
   integration and click **"Purge Caches"**. On an account with two-factor
   login, read the Purge Caches note above first.

After purging:
* **Tap-to-Run** shortcuts appear as Scene entities in Home Assistant.
* **Snapshots** appear in the Effects list on the device itself.

### TV backlights with a camera (video / "DreamView" mode)

The bridge uses the [Govee API key](CONFIG.md) (`GOVEE_API_KEY`) to discover
which backlights advertise `dreamViewToggle`. Those backlights get a
**Dream View Toggle** switch. For most models the bridge sends the toggle to
the Platform API, as it does for any other toggle, and shows the state the
Platform API reports.

The **H605C** is the exception. Govee's cloud answers the toggle on it with
`400 The device does not has DreamView`, so for that model the bridge drives
the camera sync itself:

* Switching **on** sends the video-mode frame (`33 05 00 01 00 64`: whole
  screen, movie style, full saturation) as a `ptReal` command through the AWS
  IoT session. That needs the Govee account login (`GOVEE_EMAIL` and
  `GOVEE_PASSWORD`). Without the login, or when the account has no entry for
  the device, the command fails with an error and nothing is sent. The frame
  does not go over the LAN even when the device answers there: nobody has
  seen it work that way, and a LAN command gets no reply, so a strip that
  ignored it would still show the switch as on.
* Switching **off** restores the last known colour or colour temperature.
  Without a saved colour it uses 6500 K white. If the light was off, the
  bridge then tries to turn it off again. If that fails, the light stays on
  and another **off** changes nothing, so switch the light itself off.
  Switching Dream View off uses whichever route the device's colour commands
  use (LAN, AWS IoT or the Platform API), so it can still send a colour even
  if switching on failed. If the LAN colour request times out, you can try
  **off** again. Once the bridge has recorded Dream View as off, it ignores
  further off commands.
* The switch shows what the bridge last commanded, not something the device
  confirmed (Govee reports nothing for it). It reads *unknown* until the
  bridge has sent one.
* After a bridge restart the record is unknown, so switching off writes the
  colour even if the sync never ran: it replaces a running scene, and it may
  briefly light a strip that was off, or leave it on when the bridge does not
  know its power state.
* A Tap-to-Run does not wait until Dream View is switched off. If you use one
  right after Dream View **off**, a light that it switches on can go off again,
  and a light that it switches off can come on again. When Govee is slow or
  does not answer, that can happen up to two minutes later, or later still if
  other commands for the light were waiting. Switch the light itself on or off
  then: the bridge sends that after its commands for Dream View. A second
  Tap-to-Run in that time can lose as well.
* The switch does not track sync started in the Govee app. A colour, colour
  temperature or scene command ends sync. If the switch was on, it changes
  to off. An unknown switch stays unknown.
* A brightness or scene command that switches a light on, followed at once by
  Dream View on and off, can switch the light off again. That timing limit is
  tracked in #79.

## My devices appear greyed out / unavailable in Home Assistant

This usually means Home Assistant had trouble registering the device entity
via MQTT. To troubleshoot:

1. Check the **Home Assistant logs** for entries mentioning `gv2mqtt` or
   `mqtt` — these often explain the root cause.
2. Try deleting the affected device(s) from the MQTT integration, then
   clicking **"Purge Caches"** on the "Govee to MQTT" device. On an account
   with two-factor login, read the Purge Caches note above first.

If the issue persists, please [file an issue](https://github.com/wez/govee2mqtt/issues)
with the relevant log entries.

<img src="https://github.com/wez/govee2mqtt/assets/117777/565d8580-f068-4ec3-8c16-11d2808688bf" width="50%">

## Is my device supported?

See [Supported Devices](SKUS.md) for the full list.

## Can you add support for device HXXXX?

Govee2MQTT supports any device that Govee exposes through its APIs — there
is very little device-specific code in the bridge itself. If your device has
Wi-Fi and a Govee API, it should work automatically.

If it doesn't, [file an issue](https://github.com/wez/govee2mqtt/issues) with
your device SKU and we can investigate whether a quirks entry is needed.
See [Supported Devices](SKUS.md) for more details.

## How do the Scene Next / Previous buttons work?

This fork adds **"Scene Next"** and **"Scene Previous"** buttons to
compatible light devices in Home Assistant. These are currently shown for
lights that support **RGB** or **color temperature** control. They let you cycle through all
available scenes for a device without opening the Govee app or picking
from a long list.

A **"Scene Info"** sensor reports the currently active scene. Its state is the
scene name (`None` when no scene is active); its attributes include `category`,
`index`/`total`, and `next_scene`/`prev_scene`, plus render-ready extras for
dashboards: `has_active_scene`, `thumbnail`, `hint`, and `is_on`.

Govee's API never reports which scene is live, so the bridge tracks the scene it
last applied: it keeps that scene through the scene's own color animation and
clears it when the light is turned off or set to a solid color/temperature. A
scene set from the Govee app stays unknown until the light is next changed
through the bridge.

These buttons are only available in [this fork](../README.md#what-this-fork-adds).

## The device MAC addresses in the logs don't match my network MACs

Govee device IDs are **not** network MAC addresses. They are internal
identifiers that may include parts of the BLE MAC but are longer than a
standard MAC address. This is expected behavior.

## "This device should be available via the LAN API, but didn't respond to probing yet"

See [LAN API Troubleshooting](LAN.md) for common causes and solutions.

## "devices not belong you" error in logs

This error comes from Govee's Platform API when it encounters BLE-only
devices with no Wi-Fi support. Please [file an issue](https://github.com/wez/govee2mqtt/issues)
with your device SKU so we can add it to the quirks database.
