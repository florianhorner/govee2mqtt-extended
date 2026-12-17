# Supported Devices

Govee2MQTT works with Govee devices that have **Wi-Fi** connectivity.
Bluetooth-only devices (no Wi-Fi chip) are not supported yet.

> **How to find your device's SKU:** Look on the device box, in the Govee
> Home app (device settings), or on the device label itself. It looks like
> `H6072`, `H7160`, etc.

## How control works

Govee2MQTT can talk to your devices in three ways. The more methods
available, the better your experience:

| Method | What it means for you |
|--------|----------------------|
| **LAN API** (local) | Control over your home network — fastest, works without internet. You must [enable it](https://app-h5.govee.com/user-manual/wlan-guide) per device in the Govee Home app. |
| **Platform API** (cloud) | Control via Govee's cloud servers — needed for scenes, effects, and devices without LAN support. Requires a [Govee API key](https://developer.govee.com/reference/apply-you-govee-api-key). |
| **Cloud IoT** (cloud) | Real-time status updates — your devices report changes (on/off, color) within seconds. Requires your Govee account email and password. |

Only devices with LAN API support can be controlled locally without
internet. Currently, only lights support the LAN API — appliances like
humidifiers and heaters require cloud access. This is a hardware
limitation, not a Govee2MQTT limitation.

## Device compatibility

|Device type|LAN API|Platform API (cloud)|Cloud IoT|
|-----------|-------|--------------------|---------|
|**Lights / LED Strips**|Newer Wi-Fi models — enable in the Govee Home app for local control of color, brightness, and power|Most Wi-Fi models — required for scenes and effects|Most Wi-Fi models — enables fast status updates|
|**Humidifiers**|Not supported|Most models work, but control may be limited. Some night lights can't be fully controlled due to Govee firmware bugs.|H7160 only (night light control)|
|**Kettles**|Not supported|Tested with H7171, H7173|Not supported|
|**Rice cookers**|Not supported|Not supported — Govee's Platform API does not list them|H7180 only, read-only: the active program (Keep Warm and Standby included), its set temperature (in standby it keeps the last program's value), keep-warm duration and delayed finish. Needs your Govee account email and password, because the H7180 appears only in the account device list.|
|**Fans, Purifiers**|Not supported|Exposed as a Home Assistant `fan` entity. Power always; a speed slider and preset modes where the model's own work-mode metadata reports them; oscillation where the model has it. Speed detection is derived from that metadata rather than a per-SKU list, so untested models are expected to work. Verified against H7111, H7121 and H7124 metadata. H7101 and H7102 (Govee tower fans) were reported working before this fork added the `fan` platform.|Not supported|
|**Heaters**|Not supported|Tested with H7130, H7131, H713A, H7135|Not supported|
|**Plugs**|Not supported|Limited — Govee's API for plugs has known bugs|Not supported|

## My device isn't listed

Govee2MQTT works as a bridge to Govee's APIs — it doesn't contain much
device-specific code. If your device has Wi-Fi and connects to the Govee
Home app, there's a good chance it already works.

If it doesn't, [file an issue](https://github.com/wez/govee2mqtt/issues)
with your device SKU and we can investigate.
