<a name="govee2mqtt-govee-to-home-assistant-bridge"></a>

# Govee2MQTT Extended

<a name="what-the-bridge-does"></a>

Home Assistant’s [Govee lights local integration](https://www.home-assistant.io/integrations/govee_light_local/) controls supported [Govee](https://govee.com) lights on your network. For Music Mode, Tap-to-Run shortcuts or fans, air purifiers, humidifiers, heaters and kettles, you need more. Govee2MQTT Extended adds them to [Home Assistant](https://www.home-assistant.io/) over [MQTT](https://www.home-assistant.io/integrations/mqtt/). What you can control or monitor depends on the model and how it connects.

Govee retired the server the bridge used for shortcuts, and [Tap-to-Run stopped loading](https://github.com/florianhorner/govee2mqtt-extended/issues/71). The [December update](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.12.05-11cafa5f) loads them through your regular Govee login. The shortcut fix didn’t require changing your settings, entity IDs or MQTT command topics. That’s the aim each time: the fix goes into the bridge, not into your automations.

<a name="features"></a>

## What this fork adds

- **Fan and purifier controls.** Turn the device on or off from Home Assistant’s fan card. Speed, presets and oscillation depend on the model. If the purifier reports Low and you select High, the card still shows Low until the purifier reports a change. Control uses Govee’s cloud, and discovery needs an API key. Air quality and filter life are separate readings where the model reports them. [December release notes: device controls](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.12.05-11cafa5f).
- **Music Mode.** Set or [clear Music Sensitivity](docs/CONFIG.md#music-mode) for the next `Music:` effect, or choose one fixed color on supported lights. Opt in to **Music Mode Palettes (LAN)** for multicolor palettes over MQTT with LAN Control; the [music guide](docs/MUSIC_MODE.md#supported-devices) distinguishes mapped models from hardware-tested palettes.
- **Scene buttons.** On compatible lights, **Scene Next** and **Scene Previous** cycle through scenes. **Scene Info** shows the scene the bridge has on record, if any; it can’t confirm what’s playing or tell which scene you chose in the Govee app. [How the scene buttons work](docs/FAQ.md#how-do-the-scene-next--previous-buttons-work).
- **Tap-to-Run shortcuts.** Use your Govee shortcuts as Home Assistant scenes. They still need Govee’s cloud to run, even when they’re already listed. See the [December release notes](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.12.05-11cafa5f) for known limits.
- **Two-factor sign-in.** Use an [emailed verification code](docs/CONFIG.md#two-factor-authentication-2fa) when your Govee account requires one.
- **Smaller fixes.** The H60B0 uplighter works over [LAN Control](https://app-h5.govee.com/user-manual/wlan-guide) in this bridge (see the [upstream proposal](https://github.com/wez/govee2mqtt/pull/629)). [LAN polling backs off](docs/CONFIG.md#polling-behavior-on-congested-networks) when a device doesn’t reply, and [effect list settings](docs/CONFIG.md#effects-scenes) can trim long lists for Google Home. The bridge handles some MQTT errors without crashing and reports an unexpected MQTT loop exit as a failure. See the [add-on changelog](addon/CHANGELOG.md) and upstream reports on [error handling](https://github.com/wez/govee2mqtt/issues/617) and [exit status](https://github.com/wez/govee2mqtt/issues/618).

## What you’ll need

- A [supported Govee device](docs/SKUS.md). Bluetooth-only devices aren’t supported.
- One MQTT broker for the bridge and Home Assistant’s MQTT integration. On Home Assistant OS, the [Mosquitto broker app](https://github.com/home-assistant/addons/blob/master/mosquitto/DOCS.md) is one option.
- Govee credentials only where needed:
  - **No sign-in:** Supported lights can dim without one after you [turn on LAN Control](https://app-h5.govee.com/user-manual/wlan-guide) for each light in the Govee Home app. Local control doesn’t guarantee an offline restart: if you use a Govee API key and the bridge can’t get your device list or use a saved copy, it can stop before it finds the device.
  - **Account email and password:** Needed for Tap-to-Run and room names.
  - **[Govee API key](https://developer.govee.com/reference/apply-you-govee-api-key):** Enables controls from Govee’s Platform API, such as light effects, music styles and segment colors. The fan and purifier cards need it for discovery. Humidifiers, heaters and kettles have no LAN Control, so they need it too.

## Getting started

The guides show the original bridge by default. Use the repository or image below instead.

- **[Home Assistant OS app](docs/ADDON.md):** Follow the guide for Advanced Mode and MQTT setup. Add `https://github.com/florianhorner/govee2mqtt-extended` as the app repository and install **Govee2MQTT Bridge (Fork)**.
- **[Docker (including Home Assistant Container)](docs/DOCKER.md):** Use `image: ghcr.io/florianhorner/govee2mqtt:latest`. Keep the guide’s host networking and set `GOVEE_MQTT_HOST` to a broker address the container can reach. The guide’s `mqtt` is an example, not a broker the Compose file starts.
- [Configuration](docs/CONFIG.md) · [Check your model](docs/SKUS.md)

<a name="check-your-first-light"></a>

### Check your first device

Once discovery finishes, look for your device in Home Assistant’s MQTT integration, not just the [**Govee to MQTT** bridge](docs/FAQ.md#where-is-the-govee-to-mqtt-device). Try a control the device supports:

- **Fan or purifier:** Change the speed, or try power on a model with no speed control. Check the device itself, then look for its reported state on the card.
- **Light:** Dim the lamp in Home Assistant, then add it to your existing room-button routine and make sure it dims when you press the button.

## Have a question?

If a device doesn’t appear, check that both sides use the same MQTT broker, then look for connection or discovery errors in the bridge logs. If your account has an H66A1 TV Backlight 3 Pro and its light or one of its controls is missing, see [what the bridge does with a control it can’t read](docs/FAQ.md#the-log-says-the-govee-sign-in-failed-or-a-device-list-could-not-be-read) and the [H66A1 report](https://github.com/florianhorner/govee2mqtt-extended/issues/68). If a Tap-to-Run shortcut is listed but won’t run, check the logs for a Govee sign-in error. Don’t use **Purge Caches** to fix a sign-in outage: it clears the saved login and can leave shortcuts listed but unable to run.

- [Is my device supported?](docs/SKUS.md)
- [Frequently asked questions](docs/FAQ.md)
- [LAN troubleshooting](docs/LAN.md)
- [Music Mode with custom palettes](docs/MUSIC_MODE.md)
- [Privacy policy](docs/PRIVACY.md)

<a name="switch-back-to-upstream"></a>

## Moving to the original bridge

If you choose to move, save your MQTT and Govee settings somewhere private first. Stop Govee2MQTT Extended before starting the original bridge on the same MQTT broker. Leave the old install and its data in place while you check the new setup.

- **Home Assistant app:** Add `https://github.com/wez/govee2mqtt` in the app store’s repository list. Install **Govee to MQTT Bridge**. Home Assistant treats it as a separate app, so enter the settings it supports; your settings don’t carry over automatically.
- **Docker Compose:** Keep your current Compose file, `.env`, stopped container and volume. In a separate Compose file, use `ghcr.io/wez/govee2mqtt:latest` with the settings it supports. Use a different Compose project name (the top-level `name:` unless you override it), delete the `container_name:` line so Compose names the new container, and mount a new volume at `/data`. The [original Docker guide](https://github.com/wez/govee2mqtt/blob/main/docs/DOCKER.md) shows the base setup, but its example uses the same project and container names as the Govee2MQTT Extended example.

Check that your devices, scenes and automations still do what you expect before removing anything. Don’t assume entity IDs stay the same. The original bridge doesn’t have two-factor sign-in, fan and purifier cards, scene buttons or music palettes, and its [Tap-to-Run outage](https://github.com/wez/govee2mqtt/issues/737) is still open. To return to Govee2MQTT Extended, stop the original bridge first.

## Credits

Govee2MQTT Extended is based on [govee2mqtt](https://github.com/wez/govee2mqtt) by [@wez](https://github.com/wez) and its contributors. It’s maintained by [@florianhorner](https://github.com/florianhorner). Thanks to @wez for [Govee LAN Control](https://github.com/wez/govee-lan-hass/), [@bwp91](https://github.com/bwp91) for the AWS IoT work in [homebridge-govee](https://github.com/bwp91/homebridge-govee/) and [@theg1nger](https://github.com/wez/govee2mqtt/pull/606) for the UTF-8 fix.

- [@peas](https://github.com/florianhorner/govee2mqtt-extended/releases/tag/2026.09.16-ca472450) built LAN music palettes and IoT work-mode reporting, tested music sensitivity and helped debug [two-factor sign-in](https://github.com/florianhorner/govee2mqtt-extended/issues/36) and [what Purge Caches does to it](https://github.com/florianhorner/govee2mqtt-extended/issues/70). [@VIDIVERSE](https://github.com/florianhorner/govee2mqtt-extended/issues/36#issuecomment-5241777158) reproduced the sign-in problem.
- [@riobabilon](https://github.com/florianhorner/govee2mqtt-extended/issues/71) reported the Tap-to-Run outage. [@UPEngineer](https://github.com/wez/govee2mqtt/pull/739) and the [homebridge-govee project](https://github.com/homebridge-plugins/homebridge-govee) showed the account-login approach used in the fix. [@adaofeliz](https://github.com/wez/govee2mqtt/pull/662) and [@jasonjrowe](https://github.com/wez/govee2mqtt/pull/663) wrote the changes adapted for effect-list filtering and on/off-only light discovery.
- [@PhotonSpheres](https://github.com/florianhorner/govee2mqtt-extended/issues/41) spotted the H60B0 model mix-up, [@Rygar82](https://github.com/florianhorner/govee2mqtt-extended/issues/68) reported the H66A1 startup failure and [@cchip201](https://github.com/florianhorner/govee2mqtt-extended/issues/79) reported device-state mismatches.

Thanks to everyone who contributes code, reports problems or checks what happens on a real device. See the [contributors](https://github.com/florianhorner/govee2mqtt-extended/graphs/contributors), [merged changes](https://github.com/florianhorner/govee2mqtt-extended/pulls?q=is%3Apr+is%3Amerged) and [issue discussions](https://github.com/florianhorner/govee2mqtt-extended/issues?q=is%3Aissue).

## Want to show your support?

Support Wez on [GitHub](https://github.com/sponsors/wez), [Patreon](https://patreon.com/WezFurlong), [Ko-fi](https://ko-fi.com/wezfurlong) or [Liberapay](https://liberapay.com/wez).
