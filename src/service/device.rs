use crate::ble::{NotifyHumidifierNightlightParams, NotifyRiceCookerProgramParams};
use crate::commands::serve::POLL_INTERVAL;
use crate::lan_api::{DeviceColor, DeviceStatus as LanDeviceStatus, LanDevice};
use crate::platform_api::{
    DeviceCapability, DeviceCapabilityKind, DeviceCapabilityState, DeviceType, HttpDeviceInfo,
    HttpDeviceState,
};
use crate::service::quirks::{resolve_quirk, Quirk, BULB};
use crate::service::state::SceneCatalogCache;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Instant;

/// A colour or colour temperature the bridge sent over the Platform API or
/// AWS IoT, which the device has not necessarily reported back yet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PendingColor {
    Rgb(DeviceColor),
    Kelvin(u32),
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VideoPowerOff {
    #[default]
    Idle,
    Sending(Instant),
    Retry(Instant),
}

impl VideoPowerOff {
    fn predates(self, requested: Instant) -> bool {
        match self {
            Self::Idle => false,
            Self::Sending(started) | Self::Retry(started) => requested > started,
        }
    }
}

/// The newest of several observation times.
fn newest(times: [Option<DateTime<Utc>>; 3]) -> Option<DateTime<Utc>> {
    times.into_iter().flatten().max()
}

#[derive(Default, Clone, Debug)]
pub struct Device {
    pub sku: String,
    pub id: String,

    /// Probed LAN device information, found either via discovery
    /// or explicit probing by IP address
    pub lan_device: Option<LanDevice>,
    pub last_lan_device_update: Option<DateTime<Utc>>,

    pub lan_device_status: Option<LanDeviceStatus>,
    pub last_lan_device_status_update: Option<DateTime<Utc>>,

    pub http_device_info: Option<HttpDeviceInfo>,
    pub last_http_device_update: Option<DateTime<Utc>>,
    /// When Govee sent the Platform device list that last reported this
    /// device (milliseconds since the Unix epoch). Discovery removes a
    /// control only after two such lists in a row leave it out; a cached
    /// copy of the same list keeps the same time.
    pub http_device_list_fetched_at_ms: Option<u64>,

    pub http_device_state: Option<HttpDeviceState>,
    pub last_http_device_state_update: Option<DateTime<Utc>>,

    pub undoc_device_info: Option<UndocDeviceInfo>,
    pub last_undoc_device_info_update: Option<DateTime<Utc>>,

    pub iot_device_status: Option<LanDeviceStatus>,
    pub last_iot_device_status_update: Option<DateTime<Utc>>,

    /// When an IoT packet last carried an explicit `state.mode`.
    /// `last_iot_device_status_update` is re-stamped by every IoT packet,
    /// including mode-less ones whose merge carries the cached mode
    /// forward, so it cannot serve as the mode observation time.
    /// Stamped by the IoT subscriber merge (see service/iot.rs).
    pub last_iot_mode_update: Option<DateTime<Utc>>,
    /// When an IoT packet last carried the power state itself (`onOff`,
    /// `brightness`, `color` or `colorTemInKelvin`). Every IoT packet
    /// re-stamps `last_iot_device_status_update`, including ones whose merge
    /// carries the cached power state forward, so that stamp cannot say when
    /// power was last observed. Stamped by the IoT subscriber merge.
    pub last_iot_power_update: Option<DateTime<Utc>>,
    /// When an IoT packet last carried the colour (`color` or
    /// `colorTemInKelvin`). Stamped by the IoT subscriber merge.
    pub last_iot_color_update: Option<DateTime<Utc>>,

    pub nightlight_state: Option<NotifyHumidifierNightlightParams>,
    pub target_humidity_percent: Option<u8>,
    pub humidifier_work_mode: Option<u8>,
    pub humidifier_param_by_mode: HashMap<u8, u8>,

    /// Rice cooker (H7180) state decoded from its account-topic
    /// multiSync reports; see the rice cooker codecs in ble.rs.
    /// `rice_cooker_program` is `Some(0)` in standby.
    pub rice_cooker_program: Option<u8>,
    pub rice_cooker_phase: Option<u8>,
    pub rice_cooker_params: Option<NotifyRiceCookerProgramParams>,

    pub last_polled: Option<DateTime<Utc>>,
    /// Consecutive Platform poll attempts without a successful response.
    pub platform_poll_failures: u32,
    /// Earliest time the next Platform poll may start after a failed or
    /// in-flight attempt. Cleared by a successful poll.
    pub platform_poll_retry_at: Option<DateTime<Utc>>,

    /// The scene the bridge last applied to this device. Govee never reports the
    /// live scene, so this is the bridge's own record. Cleared only when the bridge
    /// itself sets a solid color/temperature (see the command paths in state.rs).
    active_scene: Option<String>,
    /// Cached scene catalog to avoid repeated API calls during state notifications
    scene_catalog_cache: Option<SceneCatalogCache>,
    /// Set while Govee's list of DIY scenes cannot be fetched: when to ask again.
    pub diy_scenes_retry_at: Option<DateTime<Utc>>,

    /// Sensitivity applied the next time a `Music:` effect is selected.
    ///
    /// This is a stored preference, not device state. Govee never reports the
    /// live value: the Platform API answers `""` for `musicMode` on lights, and
    /// the `aa 05 13` BLE read-back only tracks values written over BLE or LAN,
    /// not ones set through `music_setting` (measured on H607C, see #39).
    ///
    /// It cannot be pushed on its own either. `musicMode` is `required: true`
    /// in the capability struct, so Govee rejects a sensitivity-only call with
    /// 400 `Missing parameter`, and including the style would switch the light
    /// into music mode and power it on — an unacceptable side effect of moving
    /// a slider. So the value is held here and applied on the next style change.
    music_sensitivity: Option<u8>,

    /// Whether the bridge last put this device into video (camera sync)
    /// mode. Govee reports nothing for it: the Platform API's
    /// `dreamViewToggle` state is empty and the IoT status keeps the last
    /// colour and `mode` (H605C), so this latch is the only
    /// record. `None` until the bridge has sent either direction.
    video_mode: Option<bool>,

    /// The last power command the bridge sent that the device has not
    /// necessarily reported back: whether it asked for on, and when. The
    /// Platform API and AWS IoT power commands return before the device's own
    /// report catches up (the bridge polls the Platform API five seconds
    /// later), so for that long the reported state still shows the old power
    /// state. See [`Device::is_powered_off`].
    power_command: Option<(bool, DateTime<Utc>)>,

    /// The last colour or colour temperature the bridge sent, and when. It
    /// is kept for the same reason as `power_command`.
    color_command: Option<(PendingColor, DateTime<Utc>)>,

    pub(super) video_power_off: VideoPowerOff,
}

impl std::fmt::Display for Device {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(fmt, "{} ({} {})", self.name(), self.id, self.sku)
    }
}

/// Represents the device state; synthesized from the various
/// sources of facts that we have in the Device
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceState {
    /// Whether the device is powered on
    pub on: bool,
    /// Whether the light function of the device is powered on
    pub light_on: Option<bool>,

    /// Whether the device is connected to the Govee cloud
    pub online: Option<bool>,

    /// The color temperature in kelvin
    pub kelvin: u32,

    /// The color
    pub color: crate::lan_api::DeviceColor,

    /// The brightness in percent (0-100)
    pub brightness: u8,

    /// The active effect mode, if known
    pub scene: Option<String>,

    /// The active work mode number as reported by the device via
    /// the AWS IoT status message, when known. SKU-specific meaning
    /// (eg: H607C reports 5 for manual color and 4 for music mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<i64>,

    /// When `mode` was learned from the AWS IoT status message. The LAN and
    /// Platform API projections carry the last IoT mode forward, so their
    /// `updated` stamp says nothing about the mode's age; this field keeps
    /// the original observation time so consumers can judge staleness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_updated: Option<DateTime<Utc>>,

    /// Where the information came from
    pub source: &'static str,
    pub updated: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct UndocDeviceInfo {
    pub room_name: Option<String>,
    pub entry: crate::undoc_api::DeviceEntry,
}

impl Device {
    /// Create a new device given just its sku and id.
    /// No other facts are known or reflected by it at this time;
    /// they will need to be added by the caller.
    pub fn new<S: Into<String>, I: Into<String>>(sku: S, id: I) -> Self {
        Self {
            sku: sku.into(),
            id: id.into(),
            ..Self::default()
        }
    }

    /// Returns the device name; either the name defined in the Govee App,
    /// or, if we don't have the information for some reason, then we compute
    /// a name from the SKU and the last couple of bytes from the device id,
    /// similar to the device name that would show up in a BLE scan, or
    /// the default name for the device if not otherwise configured in the
    /// Govee App.
    pub fn name(&self) -> String {
        if let Some(name) = self.govee_name() {
            return name.to_string();
        }
        self.computed_name()
    }

    /// Returns the name defined for the device in the Govee App
    pub fn govee_name(&self) -> Option<&str> {
        if let Some(info) = &self.http_device_info {
            return Some(&info.device_name);
        }
        None
    }

    pub fn room_name(&self) -> Option<&str> {
        if let Some(info) = &self.undoc_device_info {
            return info.room_name.as_deref();
        }
        None
    }

    /// compute a name from the SKU and the last couple of bytes from the
    /// device id, similar to the device name that would show up in a BLE
    /// scan, or the default name for the device if not otherwise configured
    /// in the Govee App.
    pub fn computed_name(&self) -> String {
        // The id is usually "XX:XX:XX:XX:XX:XX:XX:XX" but some devices
        // report it without colons, and in lowercase.  Normalize it.
        let mut id = String::new();
        for c in self.id.chars() {
            if c == ':' {
                continue;
            }
            id.push(c.to_ascii_uppercase());
        }

        // Govee sends the id, so do not assume that its last four bytes
        // start at a character.
        let tail = id.char_indices().rev().nth(3).map_or(0, |(at, _)| at);
        format!("{}_{}", self.sku, &id[tail..])
    }

    pub fn preferred_poll_interval(&self) -> chrono::Duration {
        match self.device_type() {
            // If the kettle is on, read its temperature more frequently
            DeviceType::Kettle => {
                if self.device_state().map(|s| s.on).unwrap_or(false) {
                    chrono::Duration::seconds(60)
                } else {
                    *POLL_INTERVAL
                }
            }
            _ => *POLL_INTERVAL,
        }
    }

    pub fn ip_addr(&self) -> Option<IpAddr> {
        self.lan_device.as_ref().map(|device| device.ip)
    }

    pub fn set_last_polled(&mut self) {
        self.last_polled.replace(Utc::now());
    }

    /// Record a Platform poll attempt before sending it. Until a success
    /// clears it, retries back off from 60 seconds up to the poll interval.
    pub fn note_platform_poll_attempt(&mut self) {
        self.platform_poll_failures = self.platform_poll_failures.saturating_add(1);
        let exponent = self.platform_poll_failures.saturating_sub(1).min(10);
        let delay = (chrono::Duration::seconds(60) * (1i32 << exponent))
            .min(self.preferred_poll_interval());
        self.platform_poll_retry_at = Some(Utc::now() + delay);
    }

    pub fn note_platform_poll_success(&mut self) {
        self.platform_poll_failures = 0;
        self.platform_poll_retry_at = None;
        self.set_last_polled();
    }

    pub fn set_nightlight_state(&mut self, params: NotifyHumidifierNightlightParams) {
        self.nightlight_state.replace(params);
    }

    pub fn set_target_humidity(&mut self, percent: u8) {
        self.target_humidity_percent.replace(percent);
    }

    pub fn set_rice_cooker_program(&mut self, program: u8) {
        if self.rice_cooker_program != Some(program) {
            // A program change invalidates the phase until the next
            // AA 19 report for the new program arrives.
            self.rice_cooker_phase = None;
        }
        self.rice_cooker_program.replace(program);
    }

    pub fn set_rice_cooker_program_phase(&mut self, program: u8, phase: u8) {
        self.rice_cooker_program.replace(program);
        self.rice_cooker_phase.replace(phase);
    }

    pub fn set_rice_cooker_params(&mut self, params: NotifyRiceCookerProgramParams) {
        self.rice_cooker_params.replace(params);
    }

    pub fn set_humidifier_work_mode_and_param(&mut self, mode: u8, param: u8) {
        self.humidifier_work_mode.replace(mode);
        self.humidifier_param_by_mode.insert(mode, param);
    }

    /// Update the LAN device information
    pub fn set_lan_device(&mut self, device: LanDevice) {
        self.lan_device.replace(device);
        self.last_lan_device_update.replace(Utc::now());
    }

    /// Update the LAN device status information
    pub fn set_lan_device_status(&mut self, status: LanDeviceStatus) -> bool {
        self.set_lan_device_status_from_query(status, Instant::now())
    }

    pub(crate) fn set_lan_device_status_from_query(
        &mut self,
        status: LanDeviceStatus,
        requested: Instant,
    ) -> bool {
        if !status.on && self.video_power_off.predates(requested) {
            self.video_power_off = VideoPowerOff::Idle;
        }
        let changed = self
            .lan_device_status
            .as_ref()
            .map(|prior| *prior != status)
            .unwrap_or(true);
        self.lan_device_status.replace(status);
        self.last_lan_device_status_update.replace(Utc::now());
        self.clear_scene_if_light_powered_off(self.compute_lan_device_state());
        changed
    }

    pub fn set_iot_device_status(&mut self, status: LanDeviceStatus) {
        if !status.on && self.last_iot_power_update > self.last_iot_device_status_update {
            self.video_power_off = VideoPowerOff::Idle;
        }
        self.iot_device_status.replace(status);
        self.last_iot_device_status_update.replace(Utc::now());
        // Without a native nightlight report, an appliance IoT packet says
        // nothing about the light: master power is separate, and the nightlight
        // state it carries over from the last Platform poll is not new evidence.
        // Clearing on it would drop a scene the bridge applied after that poll;
        // the next Platform poll clears it if the light is really off.
        let carried_nightlight = self.device_type() != DeviceType::Light
            && self.nightlight_state.is_none()
            && self
                .compute_http_device_state()
                .is_some_and(|state| state.light_on.is_some());
        if !carried_nightlight {
            self.clear_scene_if_light_powered_off(self.compute_iot_device_state());
        }
    }

    pub fn set_http_device_info(&mut self, info: HttpDeviceInfo) {
        self.http_device_info.replace(info);
        self.last_http_device_update.replace(Utc::now());
    }

    #[cfg(test)]
    pub fn set_http_device_state(&mut self, state: HttpDeviceState) {
        self.set_http_device_state_from_poll(state, Instant::now());
    }

    pub(super) fn set_http_device_state_from_poll(
        &mut self,
        state: HttpDeviceState,
        requested: Instant,
    ) {
        if self.video_power_off.predates(requested)
            && state
                .capability_by_instance("powerSwitch")
                .is_some_and(|cap| cap.state["value"] == 0)
        {
            self.video_power_off = VideoPowerOff::Idle;
        }
        self.http_device_state.replace(state);
        self.last_http_device_state_update.replace(Utc::now());
        self.clear_scene_if_light_powered_off(self.compute_http_device_state());
    }

    pub fn set_undoc_device_info(
        &mut self,
        entry: crate::undoc_api::DeviceEntry,
        room_name: Option<&str>,
    ) {
        self.undoc_device_info.replace(UndocDeviceInfo {
            entry,
            room_name: room_name.map(|s| s.to_string()),
        });
        self.last_undoc_device_info_update.replace(Utc::now());
    }

    pub fn compute_iot_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_iot_device_status_update?;
        let status = self.iot_device_status.as_ref()?;

        // Most appliance IoT packets omit their separate nightlight. Keep its
        // last Platform observation (power, brightness and colour) until the
        // next poll; the master's power state says nothing about the light.
        let platform_nightlight =
            if self.device_type() != DeviceType::Light && self.nightlight_state.is_none() {
                self.compute_http_device_state()
                    .filter(|state| state.light_on.is_some())
            } else {
                None
            };

        Some(DeviceState {
            on: status.on,
            light_on: if self.device_type() == DeviceType::Light {
                Some(status.on)
            } else {
                self.nightlight_state
                    .as_ref()
                    .map(|s| s.on)
                    .or_else(|| platform_nightlight.as_ref().and_then(|s| s.light_on))
            },
            online: None,
            brightness: platform_nightlight
                .as_ref()
                .map_or(status.brightness, |s| s.brightness),
            color: platform_nightlight
                .as_ref()
                .map_or(status.color, |s| s.color),
            kelvin: platform_nightlight
                .as_ref()
                .map_or(status.color_temperature_kelvin, |s| s.kelvin),
            scene: self.active_scene.clone(),
            mode: status.mode,
            mode_updated: status.mode.and(self.last_iot_mode_update),
            source: "AWS IoT API",
            updated,
        })
    }

    pub fn compute_lan_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_lan_device_status_update?;
        let status = self.lan_device_status.as_ref()?;

        // The LAN devStatus response doesn't carry a mode field; carry over
        // the last mode learned via AWS IoT, if any. Keep the original IoT
        // observation time in `mode_updated`: this projection's `updated` is
        // the LAN poll time, which would present an hours-old mode as fresh.
        let (mode, mode_updated) = match status.mode {
            Some(mode) => (Some(mode), Some(updated)),
            None => match self.iot_device_status.as_ref().and_then(|s| s.mode) {
                Some(mode) => (Some(mode), self.last_iot_mode_update),
                None => (None, None),
            },
        };

        Some(DeviceState {
            on: status.on,
            light_on: Some(status.on), // assumption: LAN API == light
            online: None,
            brightness: status.brightness,
            color: status.color,
            kelvin: status.color_temperature_kelvin,
            scene: self.active_scene.clone(),
            mode,
            mode_updated,
            source: "LAN API",
            updated,
        })
    }

    pub fn compute_http_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_http_device_state_update?;
        let state = self.http_device_state.as_ref()?;

        let mut online = None;
        let mut on = false;
        let mut light_on = None;
        let mut brightness = 0;
        let mut color = DeviceColor::default();
        let mut kelvin = 0;

        #[derive(serde::Deserialize)]
        struct IntegerValueState {
            value: u32,
        }
        #[derive(serde::Deserialize)]
        struct BoolValueState {
            value: bool,
        }

        let light_instance = self.get_light_power_toggle_instance_name();

        for cap in &state.capabilities {
            if let Ok(value) = serde_json::from_value::<IntegerValueState>(cap.state.clone()) {
                if light_instance
                    .map(|inst| inst == cap.instance.as_str())
                    .unwrap_or(false)
                {
                    light_on.replace(value.value != 0);
                }

                match cap.instance.as_str() {
                    "powerSwitch" => {
                        on = value.value != 0;
                    }
                    "colorRgb" => {
                        color = DeviceColor {
                            r: ((value.value >> 16) & 0xff) as u8,
                            g: ((value.value >> 8) & 0xff) as u8,
                            b: (value.value & 0xff) as u8,
                        };
                    }
                    "brightness" => {
                        brightness = value.value as u8;
                    }
                    "colorTemperatureK" => {
                        kelvin = value.value;
                    }
                    _ => {}
                }
            } else if cap.instance == "online" {
                if let Ok(value) = serde_json::from_value::<BoolValueState>(cap.state.clone()) {
                    online.replace(value.value);
                }
            }
        }

        // The Platform API doesn't report a work mode for lights; carry over
        // the last mode learned via AWS IoT, if any, keeping the original IoT
        // observation time (see compute_lan_device_state).
        let mode = self.iot_device_status.as_ref().and_then(|s| s.mode);
        let mode_updated = mode.and(self.last_iot_mode_update);

        Some(DeviceState {
            on,
            light_on,
            online,
            brightness,
            color,
            kelvin,
            scene: self.active_scene.clone(),
            mode,
            mode_updated,
            source: "PLATFORM API",
            updated,
        })
    }

    /// Returns the most recently received state information
    pub fn device_state(&self) -> Option<DeviceState> {
        let mut candidates = vec![];

        if let Some(state) = self.compute_lan_device_state() {
            candidates.push(state);
        }
        if let Some(state) = self.compute_http_device_state() {
            candidates.push(state);
        }
        if let Some(state) = self.compute_iot_device_state() {
            candidates.push(state);
        }

        candidates.sort_by_key(|a| a.updated);

        candidates.pop()
    }

    /// Returns the active scene name, if any
    pub fn active_scene_name(&self) -> Option<&str> {
        self.active_scene.as_deref()
    }

    /// Returns the full cached scene catalog metadata, if available
    pub fn scene_catalog_cache(&self) -> Option<&SceneCatalogCache> {
        self.scene_catalog_cache.as_ref()
    }

    pub(crate) fn cached_scene_names(&self) -> Vec<String> {
        crate::service::state::sort_and_dedup_scenes(
            self.scene_catalog_cache()
                .into_iter()
                .flat_map(|cache| &cache.categories)
                .flat_map(|category| &category.scenes)
                .filter(|scene| !scene.name.is_empty())
                .map(|scene| scene.name.clone())
                .collect(),
        )
    }

    /// Caches the scene catalog for this device
    pub fn set_scene_catalog(&mut self, catalog: SceneCatalogCache) {
        self.scene_catalog_cache = Some(catalog);
    }

    /// Drops the cached scene catalog so the next request refetches it. Used by the
    /// MQTT cache-purge button, which otherwise only clears the on-disk cache.
    pub fn clear_scene_catalog(&mut self) {
        self.scene_catalog_cache = None;
    }

    /// Whether the cached scene catalog lacks the DIY scenes. A complete catalog
    /// fetched before they failed is kept, with its signature.
    pub fn scene_catalog_lacks_diy(&self) -> bool {
        self.diy_scenes_retry_at.is_some()
            && self
                .scene_catalog_cache
                .as_ref()
                .is_some_and(|catalog| catalog.platform_signature.is_none())
    }

    /// Records the active scene name the bridge just applied, or clears it.
    /// We do NOT clear based on observed color changes: Govee scenes animate their
    /// colors, so a poll-time color diff is not a reliable "scene ended" signal and
    /// caused the bridge to forget scenes it had correctly set. The scene is cleared
    /// by the explicit command paths that move the light to a solid color/temperature,
    /// and by `clear_scene_if_light_powered_off` when the device reports the light off.
    pub fn set_active_scene(&mut self, scene: Option<&str>) {
        self.active_scene = scene.map(|s| s.to_string());
        // Every path that reaches here wrote a colour, temperature or
        // scene, and any of those leaves video mode (there is no off
        // opcode). The video-mode path itself re-latches after this call.
        if self.video_mode == Some(true) {
            self.video_mode = Some(false);
        }
    }

    /// Record that the bridge put the device into, or out of, video mode.
    pub fn set_video_mode(&mut self, on: bool) {
        self.video_mode = Some(on);
    }

    /// The bridge's own record of video mode; `None` until it has sent one.
    pub fn video_mode(&self) -> Option<bool> {
        self.video_mode
    }

    /// Record a power command the device accepted, so that the next command
    /// can tell the light is off before the device has reported it.
    pub fn set_power_command(&mut self, on: bool) {
        self.power_command = Some((on, Utc::now()));
    }

    /// Record a colour or colour temperature command the device accepted. A
    /// colour write also powers a light on, so that counts as a power command.
    pub fn set_color_command(&mut self, color: PendingColor) {
        let now = Utc::now();
        self.color_command = Some((color, now));
        self.power_command = Some((true, now));
    }

    /// Whether the device is off, from whichever is newer: its last explicit
    /// report of power or the last power command the bridge sent it. `None`
    /// when it has neither.
    pub fn is_powered_off(&self) -> Option<bool> {
        let observed = newest([
            self.last_lan_device_status_update,
            self.last_http_device_state_update,
            self.last_iot_power_update,
        ]);
        match self.power_command {
            Some((on, sent)) if observed.is_none_or(|seen| sent >= seen) => Some(!on),
            _ => self.device_state().map(|state| !state.on),
        }
    }

    /// The colour the bridge last sent, unless the device has reported a
    /// colour since. `None` when the reported state is the one to use.
    pub fn pending_color(&self) -> Option<PendingColor> {
        let (color, sent) = self.color_command?;
        let observed = newest([
            self.last_lan_device_status_update,
            self.last_http_device_state_update,
            self.last_iot_color_update,
        ]);
        observed.is_none_or(|seen| sent >= seen).then_some(color)
    }

    /// Sensitivity to apply on the next `Music:` effect selection. The fallback
    /// is the Platform API's own default, so an untouched install sends exactly
    /// what it sent before the preference existed.
    pub fn music_sensitivity(&self) -> u8 {
        self.music_sensitivity
            .unwrap_or(crate::platform_api::DEFAULT_MUSIC_SENSITIVITY)
    }

    /// The user's stored preference, if one has been chosen. Keeping the raw
    /// `Option` separate from [`Self::music_sensitivity`] lets Home Assistant
    /// report "unknown" instead of presenting the fallback as observed state.
    pub fn music_sensitivity_value(&self) -> Option<u8> {
        self.music_sensitivity
    }

    /// Store the sensitivity for the next `Music:` effect selection. Values are
    /// clamped rather than rejected: Govee's own range is 0-100 and HA can send
    /// anything the user types into the number box.
    pub fn set_music_sensitivity(&mut self, value: u8) {
        self.music_sensitivity = Some(value.min(100));
    }

    /// Forget the stored preference, returning the entity to "unknown" and the
    /// next `Music:` effect to the historical default. Driven by the Clear
    /// Music Sensitivity button; Home Assistant cannot reach "unset" through a
    /// number entity, because it reads `payload_reset` on the state topic and
    /// never publishes it to the command topic.
    pub fn clear_music_sensitivity(&mut self) {
        self.music_sensitivity = None;
    }

    /// Clears the remembered scene if the device reports the light powered off.
    /// "Off" is an unambiguous, non-animating signal that no scene is playing, so it
    /// recovers the common case where the light is turned off outside the bridge
    /// (Govee app, physical button, another integration) without the animation
    /// false-positives the old color-diff check produced. Color changes while the
    /// light stays on remain "last applied by the bridge" until a bridge command
    /// moves it off the scene.
    fn clear_scene_if_light_powered_off(&mut self, source_state: Option<DeviceState>) {
        let is_light_off = source_state.map(|s| s.light_on.unwrap_or(s.on)) == Some(false);
        if self.active_scene.is_some() && is_light_off {
            self.active_scene.take();
        }
    }

    pub fn device_type(&self) -> DeviceType {
        if let Some(info) = &self.http_device_info {
            info.device_type.clone()
        } else if let Some(q) = resolve_quirk(&self.sku) {
            q.device_type.clone()
        } else {
            DeviceType::Light
        }
    }

    /// Indicate whether we require the platform API data in order
    /// to correctly report the device
    pub fn needs_platform_poll(&self) -> bool {
        if !self.iot_api_supported() {
            return true;
        }

        let device_type = self.device_type();
        match (device_type, self.sku.as_str()) {
            (_, "H7160") => false,
            (DeviceType::Humidifier, _) => true,
            (DeviceType::Light, _) => false,
            (DeviceType::Kettle, _) => true,
            _ => true,
        }
    }

    pub fn pollable_via_lan(&self) -> bool {
        self.lan_device.is_some()
    }

    /// Whether the device has answered on the LAN lately. `lan_device` is a
    /// discovery record that is never cleared, so on its own it only says
    /// the device was once found there, and a UDP command to a device that
    /// has gone quiet still "succeeds".
    pub fn answers_on_lan(&self) -> bool {
        self.lan_device.is_some()
            && self
                .last_lan_device_update
                .into_iter()
                .chain(self.last_lan_device_status_update)
                .max()
                .is_some_and(|heard| Utc::now() - heard < chrono::Duration::minutes(5))
    }

    pub fn pollable_via_iot(&self) -> bool {
        if !self.iot_api_supported() {
            return false;
        }
        let device_type = self.device_type();
        matches!(
            (device_type, self.sku.as_str()),
            (_, "H7160") | (DeviceType::Light, _)
        )
    }

    pub fn avoid_platform_api(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            if quirk.avoid_platform_api {
                return true;
            }
            if self.lan_device.is_some()
                && !self
                    .http_device_info
                    .as_ref()
                    .map(|info| info.supports_rgb())
                    .unwrap_or(false)
            {
                // Conflicting information:
                // Platform API says that this device isn't
                // a light, but the LAN API support suggests
                // that it is a light!
                // Therefore we will not trust the Platform API
                return true;
            }
        }
        false
    }

    pub fn resolve_quirk(&self) -> Option<Quirk> {
        match resolve_quirk(&self.sku) {
            Some(q) => Some(q.clone()),
            None => {
                // It's an unknown device, but since it showed up via LAN disco,
                // we can assume that it is a light
                if self.lan_device.is_some() {
                    Some(Quirk::light(Cow::Owned(self.sku.to_string()), BULB).with_lan_api())
                } else {
                    None
                }
            }
        }
    }

    pub fn get_capability_by_instance(&self, instance: &str) -> Option<&DeviceCapability> {
        self.http_device_info
            .as_ref()
            .and_then(|info| info.capability_by_instance(instance))
    }

    pub fn get_state_capability_by_instance(
        &self,
        instance: &str,
    ) -> Option<&DeviceCapabilityState> {
        self.http_device_state
            .as_ref()
            .and_then(|info| info.capability_by_instance(instance))
    }

    pub fn get_light_power_toggle_instance_name(&self) -> Option<&'static str> {
        match self.device_type() {
            DeviceType::Light => Some("powerSwitch"),
            _ => {
                // If the device's primary function is not a light,
                // then we need to avoid powering on its other function
                // here.  If it has a nightlight capability, that is
                // probably what we are controlling.
                // We may need to expand this to other power toggles
                // in the future.
                if self
                    .get_capability_by_instance("nightlightToggle")
                    .is_some()
                {
                    Some("nightlightToggle")
                } else {
                    None
                }
            }
        }
    }

    pub fn get_color_temperature_range(&self) -> Option<(u32, u32)> {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.color_temp_range;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return Some((2000, 9000));
        }

        self.http_device_info
            .as_ref()
            .and_then(|info| info.get_color_temperature_range())
    }

    pub fn supports_brightness(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.supports_brightness;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return true;
        }

        self.http_device_info
            .as_ref()
            .map(|info| info.supports_brightness())
            .unwrap_or(false)
    }

    pub fn iot_api_supported(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.iot_api_supported;
        }

        false
    }

    /// Whether the device can have scenes: it lists a scene or mode
    /// capability, or its Platform metadata is unknown.
    pub fn may_have_scenes(&self) -> bool {
        self.http_device_info.as_ref().is_none_or(|info| {
            info.capabilities.iter().any(|cap| {
                // A control whose type could not be read may be one of these.
                let kind = cap.unreadable_category().unwrap_or(Some(cap.kind.clone()));
                matches!(
                    kind,
                    None | Some(
                        DeviceCapabilityKind::DynamicScene
                            | DeviceCapabilityKind::DynamicSetting
                            | DeviceCapabilityKind::Mode
                    )
                )
            })
        })
    }

    pub fn supports_rgb(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.supports_rgb;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return true;
        }

        self.http_device_info
            .as_ref()
            .map(|info| info.supports_rgb())
            .unwrap_or(false)
    }

    pub fn is_ble_only_device(&self) -> Option<bool> {
        if let Some(quirk) = self.resolve_quirk() {
            return Some(quirk.ble_only);
        }

        if self.http_device_info.is_some() {
            // truly BLE-only devices are not returned via the Platform API,
            // unless we have a quirk to say otherwise
            return Some(false);
        }

        self.undoc_device_info
            .as_ref()
            .map(|info| info.entry.device_ext.device_settings.wifi_name.is_none())
    }

    pub fn is_controllable(&self) -> bool {
        !matches!(self.is_ble_only_device(), Some(true))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn purifier_with_nightlight(nightlight_on: Option<bool>) -> Device {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let info: HttpDeviceInfo = serde_json::from_value(fixture["data"][0].clone()).unwrap();
        let mut device = Device::new(&info.sku, &info.device);
        device.set_http_device_info(info);
        if let Some(on) = nightlight_on {
            device.set_http_device_state(HttpDeviceState {
                sku: device.sku.clone(),
                device: device.id.clone(),
                capabilities: vec![DeviceCapabilityState {
                    kind: crate::platform_api::DeviceCapabilityKind::OnOff,
                    instance: "nightlightToggle".to_string(),
                    state: serde_json::json!({"value": i32::from(on)}),
                }],
            });
        }
        device
    }

    #[test]
    fn appliance_iot_preserves_both_platform_nightlight_values() {
        for nightlight_on in [false, true] {
            let mut device = purifier_with_nightlight(Some(nightlight_on));
            let observed = device.last_http_device_state_update.unwrap();
            device.set_iot_device_status(status_with_mode(None));
            device.last_iot_device_status_update = Some(observed + chrono::Duration::seconds(1));

            let state = device.device_state().unwrap();
            assert_eq!(state.source, "AWS IoT API");
            assert_eq!(state.light_on, Some(nightlight_on));
            assert_eq!(device.last_http_device_state_update, Some(observed));
        }
    }

    #[test]
    fn appliance_iot_keeps_platform_nightlight_brightness_and_colour() {
        let mut device = purifier_with_nightlight(Some(true));
        let caps = &mut device.http_device_state.as_mut().unwrap().capabilities;
        caps.push(DeviceCapabilityState {
            kind: crate::platform_api::DeviceCapabilityKind::Range,
            instance: "brightness".to_string(),
            state: serde_json::json!({"value": 40}),
        });
        caps.push(DeviceCapabilityState {
            kind: crate::platform_api::DeviceCapabilityKind::ColorSetting,
            instance: "colorRgb".to_string(),
            state: serde_json::json!({"value": 0x00ff8000}),
        });
        let platform = device.compute_http_device_state().unwrap();
        assert_eq!(platform.brightness, 40);

        // An IoT packet without nightlight fields carries zero brightness
        // and black; the Platform values must win until the next poll.
        device.set_iot_device_status(status_with_mode(None));
        let state = device.compute_iot_device_state().unwrap();
        assert_eq!(state.light_on, Some(true));
        assert_eq!(state.brightness, platform.brightness);
        assert_eq!(state.color, platform.color);
        assert_eq!(state.kelvin, platform.kelvin);
    }

    #[test]
    fn appliance_iot_update_keeps_a_scene_applied_after_the_last_poll() {
        // The last poll saw the nightlight off; a scene applied since then
        // must survive an IoT packet that says nothing about the nightlight.
        let mut device = purifier_with_nightlight(Some(false));
        device.set_active_scene(Some("Aurora"));
        device.set_iot_device_status(status_with_mode(Some(5)));
        assert_eq!(device.active_scene_name(), Some("Aurora"));

        // The next Platform poll that still reports the light off clears it.
        let platform = device.http_device_state.clone().unwrap();
        device.set_http_device_state(platform);
        assert_eq!(device.active_scene_name(), None);
    }

    #[test]
    fn appliance_without_a_nightlight_observation_keeps_it_unknown() {
        let mut device = purifier_with_nightlight(None);
        device.set_iot_device_status(status_with_mode(None));
        assert_eq!(device.compute_iot_device_state().unwrap().light_on, None);
    }

    #[test]
    fn native_humidifier_nightlight_report_overrides_platform_fallback() {
        for native_on in [false, true] {
            let mut device = purifier_with_nightlight(Some(!native_on));
            device.sku = "H7160".to_string();
            device.http_device_info.as_mut().unwrap().device_type = DeviceType::Humidifier;
            device.set_nightlight_state(NotifyHumidifierNightlightParams {
                on: native_on,
                ..Default::default()
            });
            device.set_iot_device_status(status_with_mode(None));
            assert_eq!(
                device.compute_iot_device_state().unwrap().light_on,
                Some(native_on)
            );
        }
    }

    #[test]
    fn light_iot_power_still_overrides_any_platform_or_nightlight_cache() {
        for on in [false, true] {
            let mut device = purifier_with_nightlight(Some(!on));
            device.http_device_info.as_mut().unwrap().device_type = DeviceType::Light;
            device.set_nightlight_state(NotifyHumidifierNightlightParams {
                on: !on,
                ..Default::default()
            });
            let mut status = status_with_mode(None);
            status.on = on;
            device.set_iot_device_status(status);
            assert_eq!(
                device.compute_iot_device_state().unwrap().light_on,
                Some(on)
            );
        }
    }

    #[test]
    fn appliance_master_power_off_preserves_scene_while_nightlight_is_on() {
        let mut device = purifier_with_nightlight(Some(true));
        device.set_active_scene(Some("Aurora"));
        let mut status = status_with_mode(None);
        status.on = false;
        device.set_iot_device_status(status);
        assert_eq!(device.active_scene_name(), Some("Aurora"));
        assert_eq!(
            device.compute_iot_device_state().unwrap().light_on,
            Some(true)
        );

        let mut platform = device.http_device_state.clone().unwrap();
        platform.capabilities[0].state = serde_json::json!({"value": 0});
        device.set_http_device_state(platform);
        assert_eq!(device.active_scene_name(), None);
    }

    #[test]
    fn name_compute() {
        let device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        assert_eq!(device.name(), "H6000_422A");

        let device = Device::new("H6127", "aabbccddeeff001a");
        assert_eq!(device.name(), "H6127_001A");

        let device = Device::new("H6127", "ce");
        assert_eq!(device.name(), "H6127_CE");
    }

    #[test]
    fn an_id_that_is_not_ascii_still_gives_a_name() {
        assert_eq!(Device::new("H6127", "é123").name(), "H6127_é123");
        assert_eq!(Device::new("H6127", "00é123").name(), "H6127_é123");
        assert_eq!(Device::new("H6127", "").name(), "H6127_");
    }

    /// A failed scene lookup is an error for a device that can have scenes. A
    /// scene control this version cannot read says that it can.
    #[test]
    fn a_device_may_have_scenes_it_lists_in_an_unreadable_form() {
        for (control_type, expected) in [
            (None, false),
            (Some("devices.capabilities.dynamic_scene"), true),
            (Some("devices.capabilities.fixture_unknown"), true),
        ] {
            let (_, mut info) =
                crate::platform_api::test::devices_with_an_unreadable_control(control_type);
            info.capabilities.retain(DeviceCapability::is_unreadable);
            let mut device = Device::new(&info.sku, &info.device);
            device.set_http_device_info(info);
            assert_eq!(device.may_have_scenes(), expected, "{control_type:?}");
        }
    }

    #[test]
    fn active_scene_round_trips() {
        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        assert_eq!(device.active_scene_name(), None);
        device.set_active_scene(Some("Aurora"));
        assert_eq!(device.active_scene_name(), Some("Aurora"));
        device.set_active_scene(None);
        assert_eq!(device.active_scene_name(), None);
    }

    /// Govee reports nothing for the video mode, so the bridge's own latch is
    /// the state: unknown until used, and any colour or scene write leaves it.
    #[test]
    fn video_mode_latch_is_cleared_by_a_colour_or_scene_write() {
        let mut device = Device::new("H605C", "AA:BB:CC:DD:EE:FF:42:2A");
        assert_eq!(device.video_mode(), None);

        device.set_video_mode(true);
        assert_eq!(device.video_mode(), Some(true));

        device.set_active_scene(Some("Aurora"));
        assert_eq!(device.video_mode(), Some(false));

        // Leaving video mode explicitly records "off", and a scene write while
        // the mode is already off or unknown does not invent a state.
        device.set_video_mode(false);
        device.set_active_scene(None);
        assert_eq!(device.video_mode(), Some(false));

        let mut fresh = Device::new("H605C", "AA:BB:CC:DD:EE:FF:42:2B");
        fresh.set_active_scene(None);
        assert_eq!(fresh.video_mode(), None);
    }

    /// Regression guard for the self-clear-on-animation bug: a status poll reporting a
    /// different color (every animated Govee scene does this) must NOT make the bridge
    /// forget a scene it set itself. Clearing only happens on explicit command paths.
    #[test]
    fn status_poll_does_not_clear_active_scene() {
        let animated_frame = LanDeviceStatus {
            on: true,
            brightness: 100,
            color: DeviceColor { r: 1, g: 2, b: 3 },
            color_temperature_kelvin: 0,
            mode: None,
        };

        // LAN poll
        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_active_scene(Some("Aurora"));
        device.set_lan_device_status(animated_frame.clone());
        assert_eq!(device.active_scene_name(), Some("Aurora"));

        // IoT poll (primary path for animated-scene devices)
        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_active_scene(Some("Aurora"));
        device.set_iot_device_status(animated_frame);
        assert_eq!(device.active_scene_name(), Some("Aurora"));
    }

    /// A poll reporting the light OFF unambiguously means no scene is playing, so it
    /// must clear the remembered scene (recovers "turned off in the Govee app").
    #[test]
    fn powered_off_poll_clears_active_scene() {
        let off_frame = LanDeviceStatus {
            on: false,
            brightness: 0,
            color: DeviceColor { r: 0, g: 0, b: 0 },
            color_temperature_kelvin: 0,
            mode: None,
        };

        // LAN poll
        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_active_scene(Some("Aurora"));
        device.set_lan_device_status(off_frame.clone());
        assert_eq!(device.active_scene_name(), None);

        // IoT poll
        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_active_scene(Some("Aurora"));
        device.set_iot_device_status(off_frame);
        assert_eq!(device.active_scene_name(), None);
    }

    #[test]
    fn powered_off_poll_clears_active_scene_even_with_newer_cached_source() {
        let on_frame = LanDeviceStatus {
            on: true,
            brightness: 100,
            color: DeviceColor { r: 1, g: 2, b: 3 },
            color_temperature_kelvin: 0,
            mode: None,
        };
        let off_frame = LanDeviceStatus {
            on: false,
            brightness: 0,
            color: DeviceColor { r: 0, g: 0, b: 0 },
            color_temperature_kelvin: 0,
            mode: None,
        };

        let mut device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(on_frame);
        device.last_lan_device_status_update = Some(Utc::now() + chrono::Duration::seconds(5));
        device.set_active_scene(Some("Aurora"));

        device.set_iot_device_status(off_frame);

        assert_eq!(device.active_scene_name(), None);
    }

    fn status_with_mode(mode: Option<i64>) -> LanDeviceStatus {
        LanDeviceStatus {
            on: true,
            brightness: 100,
            color: DeviceColor { r: 255, g: 0, b: 0 },
            color_temperature_kelvin: 0,
            mode,
        }
    }

    /// Regression guard for the mode field itself: a `mode` learned from an
    /// AWS IoT status must survive into the synthesized `DeviceState`,
    /// stamped with the IoT observation time.
    #[test]
    fn iot_status_mode_reaches_device_state() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:42:2A");
        // Mirror the subscriber merge: the status cache and the mode
        // observation are stamped together when the packet carries a mode.
        device.set_iot_device_status(status_with_mode(Some(5)));
        device.last_iot_mode_update = device.last_iot_device_status_update;

        let state = device.device_state().expect("iot state");
        assert_eq!(state.mode, Some(5));
        assert!(state.mode_updated.is_some());
        assert_eq!(state.mode_updated, device.last_iot_mode_update);
    }

    /// The LAN devStatus response has no mode field; the projection carries
    /// the last IoT-learned mode forward even when the LAN state is newer
    /// and wins the source race.
    #[test]
    fn iot_mode_carries_over_into_newer_lan_projection() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_iot_device_status(status_with_mode(Some(4)));
        device.set_lan_device_status(status_with_mode(None));
        device.last_lan_device_status_update = Some(Utc::now() + chrono::Duration::seconds(5));

        let state = device.device_state().expect("lan state");
        assert_eq!(state.source, "LAN API");
        assert_eq!(state.mode, Some(4));
    }

    /// The carry-over must not launder the mode's age. Observed live
    /// (2026-08-13, H607C): a LAN projection re-stamped a 10-hour-old IoT
    /// mode with a seconds-old `updated`. `mode_updated` has to keep the
    /// original IoT observation time so consumers can judge staleness.
    #[test]
    fn lan_carry_over_preserves_iot_mode_observation_time() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_iot_device_status(status_with_mode(Some(4)));
        let aged = Utc::now() - chrono::Duration::hours(10);
        device.last_iot_mode_update = Some(aged);

        device.set_lan_device_status(status_with_mode(None));

        let state = device.device_state().expect("lan state");
        assert_eq!(state.source, "LAN API");
        assert_eq!(state.mode, Some(4));
        assert_eq!(state.mode_updated, Some(aged));
        assert!(state.updated > aged + chrono::Duration::hours(9));
    }

    /// Same guarantee for the Platform API projection, which reports no work
    /// mode for lights either.
    #[test]
    fn platform_projection_preserves_iot_mode_observation_time() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_iot_device_status(status_with_mode(Some(4)));
        let aged = Utc::now() - chrono::Duration::hours(10);
        device.last_iot_mode_update = Some(aged);

        device.set_http_device_state(HttpDeviceState {
            sku: "H607C".to_string(),
            device: "AA:BB:CC:DD:EE:FF:42:2A".to_string(),
            capabilities: vec![],
        });

        let state = device.compute_http_device_state().expect("http state");
        assert_eq!(state.mode, Some(4));
        assert_eq!(state.mode_updated, Some(aged));
    }

    /// Without any IoT report the projections must not invent a mode or an
    /// observation time.
    #[test]
    fn no_iot_report_means_no_mode_and_no_timestamp() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(status_with_mode(None));

        let state = device.device_state().expect("lan state");
        assert_eq!(state.mode, None);
        assert_eq!(state.mode_updated, None);
    }

    #[test]
    fn music_sensitivity_defaults_without_asserting_device_state() {
        let device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:11:22");

        // Unset reads as the historical constant, so an untouched install
        // sends exactly what it sent before the preference existed.
        assert_eq!(device.music_sensitivity(), 100);
        assert_eq!(
            device.music_sensitivity(),
            crate::platform_api::DEFAULT_MUSIC_SENSITIVITY,
            "the fallback must stay tied to the Platform API default"
        );

        // ...but we must not claim to have observed it. The entity keys its
        // "report nothing yet" branch on this.
        assert_eq!(device.music_sensitivity_value(), None);
    }

    #[test]
    fn music_sensitivity_round_trips_and_clamps() {
        let mut device = Device::new("H607C", "AA:BB:CC:DD:EE:FF:11:22");

        device.set_music_sensitivity(55);
        assert_eq!(device.music_sensitivity(), 55);
        assert_eq!(device.music_sensitivity_value(), Some(55));

        // Govee's range is 0-100; HA number boxes accept anything the user
        // types, so out-of-range input is clamped rather than rejected.
        device.set_music_sensitivity(255);
        assert_eq!(device.music_sensitivity(), 100);

        device.set_music_sensitivity(0);
        assert_eq!(device.music_sensitivity(), 0);
        assert_eq!(
            device.music_sensitivity_value(),
            Some(0),
            "zero is a real user choice, not an absent one"
        );
    }
}
