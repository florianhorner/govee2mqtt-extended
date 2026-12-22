use crate::cache::{cache_get, CacheComputeResult, CacheGetOptions};
use crate::hass_mqtt::climate::parse_temperature_constraints;
use crate::opt_env_var;
use crate::sensitive::{
    describe_json_error_with_policy, describe_request_url, describe_sensitive_body_with_policy,
    should_log_sensitive_data,
};
use crate::service::state::sort_and_dedup_scenes;
use crate::service::state::{Control, Dispatch};
use crate::temperature::{TemperatureUnits, TemperatureValue};
use crate::undoc_api::GoveeUndocumentedApi;
use anyhow::Context;
use reqwest::Method;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value as JsonValue};
use std::collections::HashMap;
use std::time::Duration;
use thiserror::Error;

// This file implements the Govee Platform API V1 as described at:
// <https://developer.govee.com/reference/get-you-devices>
//
// It is NOT the same thing as the older, but confusingly versioned
// with a higher number, Govee HTTP API v2 that is described at
// <https://govee.readme.io/reference/getlightdeviceinfo>

const SERVER: &str = "https://openapi.api.govee.com";
pub const ONE_WEEK: Duration = Duration::from_secs(86400 * 7);
pub const FIVE_MINUTES: Duration = Duration::from_secs(5 * 60);

fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(clap::Parser, Debug)]
pub struct GoveeApiArguments {
    /// The Govee API Key. If not passed here, it will be read from
    /// the GOVEE_API_KEY environment variable.
    #[arg(long, global = true)]
    pub api_key: Option<String>,
}

impl GoveeApiArguments {
    pub fn opt_api_key(&self) -> anyhow::Result<Option<String>> {
        match &self.api_key {
            Some(key) => Ok(Some(key.to_string())),
            None => opt_env_var("GOVEE_API_KEY"),
        }
    }

    pub fn api_key(&self) -> anyhow::Result<String> {
        self.opt_api_key()?.ok_or_else(|| {
            anyhow::anyhow!(
                "Please specify the api key either via the \
                --api-key parameter or by setting $GOVEE_API_KEY"
            )
        })
    }

    pub fn api_client(&self) -> anyhow::Result<GoveeApiClient> {
        let key = self.api_key()?;
        Ok(GoveeApiClient::new(key))
    }
}

#[derive(Clone)]
pub struct GoveeApiClient {
    key: String,
    /// Per-client and test-only so an in-process capture server cannot redirect
    /// unrelated Platform API clients running in parallel.
    #[cfg(test)]
    api_base: Option<String>,
}

/// Build the `music_setting` payload for a named style.
///
/// Returns `None` when the capability does not offer that style, which is the
/// signal to fall through to the ordinary scene lookup. Split out from
/// `set_scene_by_name_with_music_settings` so the wire shape is testable against
/// the recorded device fixtures without an HTTP mock.
fn build_music_mode_payload(
    cap: &DeviceCapability,
    music_mode: &str,
    settings: MusicModeSettings,
) -> Option<JsonValue> {
    let value = cap.music_mode_parameter_by_name(music_mode)?;
    let mut payload = serde_json::json!({
        "musicMode": value,
        // Govee's range is a percentage; clamp rather than trust the caller.
        "sensitivity": settings.sensitivity.min(100),
        // Supplying one RGB colour is the Platform API's signal to stop
        // choosing colours automatically. It is not a multi-colour palette.
        "autoColor": if settings.rgb.is_some() { 0 } else { 1 },
    });
    if let Some(rgb) = settings.rgb {
        payload["rgb"] = json!(rgb.min(0x00ff_ffff));
    }
    Some(payload)
}

fn scene_value_from_capabilities<'a>(
    capabilities: &'a [DeviceCapability],
    scene: &str,
) -> Option<(&'a DeviceCapability, JsonValue)> {
    capabilities.iter().find_map(|capability| {
        if !matches!(
            capability.kind,
            DeviceCapabilityKind::DynamicScene
                | DeviceCapabilityKind::DynamicSetting
                | DeviceCapabilityKind::Mode
        ) {
            return None;
        }

        let Some(DeviceParameters::Enum { options }) = &capability.parameters else {
            return None;
        };
        options
            .iter()
            .find(|option| scene.eq_ignore_ascii_case(&option.name))
            .map(|option| (capability, option.value.clone()))
    })
}

/// Sensitivity this bridge sent unconditionally before the preference
/// existed. Kept as the fallback so untouched installs are unchanged.
pub const DEFAULT_MUSIC_SENSITIVITY: u8 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MusicModeSettings {
    pub sensitivity: u8,
    /// One packed `0xRRGGBB` colour. `None` leaves automatic colours enabled.
    pub rgb: Option<u32>,
}

impl Default for MusicModeSettings {
    fn default() -> Self {
        Self {
            sensitivity: DEFAULT_MUSIC_SENSITIVITY,
            rgb: None,
        }
    }
}

impl GoveeApiClient {
    pub fn new<K: Into<String>>(key: K) -> Self {
        Self {
            key: key.into(),
            #[cfg(test)]
            api_base: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test<K: Into<String>, B: Into<String>>(key: K, api_base: B) -> Self {
        Self {
            key: key.into(),
            api_base: Some(api_base.into()),
        }
    }

    fn endpoint(&self, url: &str) -> String {
        #[cfg(test)]
        if let Some(base) = &self.api_base {
            return format!("{base}{url}");
        }
        format!("{SERVER}{url}")
    }

    pub async fn get_devices(&self) -> anyhow::Result<Vec<HttpDeviceInfo>> {
        Ok(self.get_device_list().await?.devices)
    }

    /// The device list with the time Govee sent it. A cached or stale copy
    /// keeps the time of the fetch that produced it.
    pub async fn get_device_list(&self) -> anyhow::Result<DeviceListFetch> {
        or_legacy_device_list(self.fetch_device_list().await, &crate::cache::CACHE.load())
    }

    async fn fetch_device_list(&self) -> anyhow::Result<DeviceListFetch> {
        cache_get(
            CacheGetOptions {
                topic: "http-api",
                key: "device-list-fetch",
                soft_ttl: Duration::from_secs(900),
                hard_ttl: ONE_WEEK,
                negative_ttl: Duration::from_secs(60),
                allow_stale: true,
            },
            async {
                let url = self.endpoint("/router/api/v1/user/devices");
                let resp: GetDevicesResponse = self.get_request_with_json_response(url).await?;
                let fetched_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis() as u64;
                Ok(CacheComputeResult::Value(DeviceListFetch {
                    fetched_at_ms,
                    devices: resp.data,
                }))
            },
        )
        .await
    }

    pub async fn get_device_by_id<I: AsRef<str>>(&self, id: I) -> anyhow::Result<HttpDeviceInfo> {
        let id = id.as_ref();
        let devices = self.get_devices().await?;
        for d in devices {
            if d.device == id {
                return Ok(d);
            }
        }
        anyhow::bail!("device {id} not found");
    }

    pub async fn control_device<V: Into<JsonValue>>(
        &self,
        device: &HttpDeviceInfo,
        capability: &DeviceCapability,
        value: V,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        Dispatch::Untracked
            .bind(self)
            .control_device(device, capability, value)
            .await
    }

    pub async fn set_power_state(
        &self,
        device: &HttpDeviceInfo,
        on: bool,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        Dispatch::Untracked
            .bind(self)
            .set_power_state(device, on)
            .await
    }

    pub async fn set_brightness(
        &self,
        device: &HttpDeviceInfo,
        percent: u8,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        Dispatch::Untracked
            .bind(self)
            .set_brightness(device, percent)
            .await
    }

    pub async fn set_color_temperature(
        &self,
        device: &HttpDeviceInfo,
        kelvin: u32,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        Dispatch::Untracked
            .bind(self)
            .set_color_temperature(device, kelvin)
            .await
    }

    pub async fn get_device_state(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<HttpDeviceState> {
        let url = self.endpoint("/router/api/v1/device/state");
        let request = GetDeviceStateRequest {
            request_id: request_id(),
            payload: GetDeviceStateRequestPayload {
                sku: device.sku.to_string(),
                device: device.device.to_string(),
            },
        };

        let resp: GetDeviceStateResponse = self
            .request_with_json_response(Method::POST, url, &request, Dispatch::Untracked)
            .await?;

        Ok(resp.payload)
    }

    pub async fn get_device_diy_scenes(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<Vec<DeviceCapability>> {
        if !device.supports_dynamic_scenes() {
            return Ok(vec![]);
        }

        let key = format!("scene-list-diy-{}-{}", device.sku, device.device);
        cache_get(
            CacheGetOptions {
                topic: "http-api",
                key: &key,
                soft_ttl: Duration::from_secs(300),
                hard_ttl: ONE_WEEK,
                negative_ttl: FIVE_MINUTES,
                allow_stale: true,
            },
            async {
                let url = self.endpoint("/router/api/v1/device/diy-scenes");
                let request = GetDeviceScenesRequest {
                    request_id: request_id(),
                    payload: GetDeviceScenesPayload {
                        sku: device.sku.to_string(),
                        device: device.device.to_string(),
                    },
                };

                let resp: GetDeviceScenesResponse = self
                    .request_with_json_response(Method::POST, url, &request, Dispatch::Untracked)
                    .await?;

                Ok(CacheComputeResult::Value(resp.payload.capabilities))
            },
        )
        .await
    }

    pub async fn get_device_scenes(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<Vec<DeviceCapability>> {
        if !device.supports_dynamic_scenes() {
            return Ok(vec![]);
        }

        let key = format!("scene-list-{}-{}", device.sku, device.device);
        cache_get(
            CacheGetOptions {
                topic: "http-api",
                key: &key,
                soft_ttl: Duration::from_secs(300),
                hard_ttl: ONE_WEEK,
                negative_ttl: FIVE_MINUTES,
                allow_stale: true,
            },
            async {
                let url = self.endpoint("/router/api/v1/device/scenes");
                let request = GetDeviceScenesRequest {
                    request_id: request_id(),
                    payload: GetDeviceScenesPayload {
                        sku: device.sku.to_string(),
                        device: device.device.to_string(),
                    },
                };

                let resp: GetDeviceScenesResponse = self
                    .request_with_json_response(Method::POST, url, &request, Dispatch::Untracked)
                    .await?;

                Ok(CacheComputeResult::Value(resp.payload.capabilities))
            },
        )
        .await
    }

    pub async fn get_scene_caps(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<Vec<DeviceCapability>> {
        let mut result = vec![];

        let scene_caps = self.get_device_scenes(device).await?;
        let diy_caps = self.get_device_diy_scenes(device).await?;
        let undoc_caps =
            match GoveeUndocumentedApi::synthesize_platform_api_scene_list(&device.sku).await {
                Ok(caps) => caps,
                Err(err) => {
                    log::warn!("synthesize_platform_api_scene_list: {err:#}");
                    vec![]
                }
            };

        for (origin, caps) in [
            ("device.capabilities", &device.capabilities),
            ("scene_caps", &scene_caps),
            ("diy_caps", &diy_caps),
            ("undoc_caps", &undoc_caps),
        ] {
            for cap in caps {
                let is_scene = matches!(
                    cap.kind,
                    DeviceCapabilityKind::DynamicScene
                        | DeviceCapabilityKind::DynamicSetting
                        | DeviceCapabilityKind::Mode
                );
                if !is_scene {
                    continue;
                }

                match &cap.parameters {
                    Some(DeviceParameters::Enum { .. }) => {
                        result.push(cap.clone());
                    }
                    None => {
                        // This device has no scenes, skip it.
                    }
                    _ => {
                        log::warn!(
                            "get_scene_caps(sku={sku} device={id}): \
                            Unexpected cap.parameters in {origin}: {cap:#?}. \
                            Ignoring this entry.",
                            sku = device.sku,
                            id = device.device
                        );
                    }
                }
            }
        }

        Ok(result)
    }

    pub async fn list_scene_names(&self, device: &HttpDeviceInfo) -> anyhow::Result<Vec<String>> {
        let mut result = vec![];

        let caps = self
            .get_scene_caps(device)
            .await
            .context("list_scene_names: get_scene_caps")?;
        for cap in caps {
            match &cap.parameters {
                Some(DeviceParameters::Enum { options }) => {
                    for opt in options {
                        result.push(opt.name.to_string());
                    }
                }
                _ => anyhow::bail!("list_scene_names: unexpected type {cap:#?}"),
            }
        }

        // Add in music modes
        if let Some(cap) = device.capability_by_instance("musicMode") {
            if let Some(DeviceParameters::Struct { fields }) = &cap.parameters {
                for f in fields {
                    if f.field_name == "musicMode" {
                        if let DeviceParameters::Enum { options } = &f.field_type {
                            for opt in options {
                                result.push(format!("Music: {}", opt.name));
                            }
                        }
                    }
                }
            }
        }

        // Empty is a no-scene state, not an executable scene name.
        result.retain(|name| !name.is_empty());

        Ok(sort_and_dedup_scenes(result))
    }

    pub async fn set_scene_by_name(
        &self,
        device: &HttpDeviceInfo,
        scene: &str,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        self.set_scene_by_name_with_music_settings(device, scene, MusicModeSettings::default())
            .await
    }

    /// As [`Self::set_scene_by_name`], but carries the stored sensitivity and
    /// optional single RGB colour exposed by the Platform API. A colour
    /// disables `autoColor`; omitting it preserves the historical automatic
    /// behaviour. Sensitivity cannot be sent on its own, so it rides the style
    /// change that reaches the device.
    pub async fn set_scene_by_name_with_music_settings(
        &self,
        device: &HttpDeviceInfo,
        scene: &str,
        settings: MusicModeSettings,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let (capability, value) = self.resolve_scene(device, scene, settings).await?;
        self.control_device(device, &capability, value).await
    }

    pub(crate) async fn resolve_scene(
        &self,
        device: &HttpDeviceInfo,
        scene: &str,
        settings: MusicModeSettings,
    ) -> anyhow::Result<(DeviceCapability, JsonValue)> {
        if scene.is_empty() {
            // Can't set no scene
            anyhow::bail!("Cannot set scene to no-scene");
        }

        if let Some(music_mode) = scene.strip_prefix("Music: ") {
            if let Some(cap) = device.capability_by_instance("musicMode") {
                if let Some(value) = build_music_mode_payload(cap, music_mode, settings) {
                    return Ok((cap.clone(), value));
                }
            }
        }

        // Device metadata is already one of `get_scene_caps`' sources and is
        // authoritative enough to control directly. Resolve it first so a
        // normal effect command does not need supplemental scene-catalog I/O.
        if let Some((capability, value)) =
            scene_value_from_capabilities(&device.capabilities, scene)
        {
            return Ok((capability.clone(), value));
        }

        let caps = self.get_scene_caps(device).await?;
        if let Some((capability, value)) = scene_value_from_capabilities(&caps, scene) {
            return Ok((capability.clone(), value));
        }
        anyhow::bail!("Scene '{scene}' is not available for this device");
    }
}

impl Control<'_, GoveeApiClient> {
    pub async fn control_device<V: Into<JsonValue>>(
        &self,
        device: &HttpDeviceInfo,
        capability: &DeviceCapability,
        value: V,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let url = self.sender.endpoint("/router/api/v1/device/control");
        let request = ControlDeviceRequest {
            request_id: request_id(),
            payload: ControlDevicePayload {
                sku: device.sku.to_string(),
                device: device.device.to_string(),
                capability: ControlDeviceCapability {
                    kind: capability.kind.clone(),
                    instance: capability.instance.to_string(),
                    value: value.into(),
                },
            },
        };

        let resp: ControlDeviceResponse = self
            .sender
            .request_with_json_response(Method::POST, url, &request, self.dispatch)
            .await?;

        log::info!("control_device result: {resp:?}");

        Ok(resp.capability)
    }

    pub async fn set_target_temperature(
        &self,
        device: &HttpDeviceInfo,
        instance_name: &str,
        target: TemperatureValue,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance(instance_name)
            .ok_or_else(|| anyhow::anyhow!("device has no {instance_name}"))?;

        let constraints = parse_temperature_constraints(cap)?.as_unit(TemperatureUnits::Celsius);

        let min = constraints.min.as_celsius();
        let max = constraints.max.as_celsius();
        let celsius = target.as_celsius().max(min).min(max);
        let clamped = celsius.max(min).min(max);
        if clamped != celsius {
            log::info!(
                "set_target_temperature: constraining requested {celsius} to \
                       {clamped} because min={min} and max={max}"
            );
        }

        let value = json!({
            "temperature": celsius,
            "unit": "Celsius",
        });

        self.control_device(device, cap, value).await
    }

    pub async fn set_work_mode(
        &self,
        device: &HttpDeviceInfo,
        work_mode: i64,
        value: i64,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("workMode")
            .ok_or_else(|| anyhow::anyhow!("device has no workMode"))?;

        let value = json!({
            "workMode": work_mode,
            "modeValue": value
        });

        self.control_device(device, cap, value).await
    }

    pub async fn set_toggle_state(
        &self,
        device: &HttpDeviceInfo,
        instance: &str,
        on: bool,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance(instance)
            .ok_or_else(|| anyhow::anyhow!("device has no {instance}"))?;

        let value = cap
            .enum_parameter_by_name(if on { "on" } else { "off" })
            .ok_or_else(|| anyhow::anyhow!("{instance} has no on/off!?"))?;

        self.control_device(device, cap, value).await
    }

    pub async fn set_power_state(
        &self,
        device: &HttpDeviceInfo,
        on: bool,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        self.set_toggle_state(device, "powerSwitch", on).await
    }

    pub async fn set_brightness(
        &self,
        device: &HttpDeviceInfo,
        percent: u8,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("brightness")
            .ok_or_else(|| anyhow::anyhow!("device has no brightness"))?;
        let value = match &cap.parameters {
            Some(DeviceParameters::Integer {
                range: IntegerRange { min, max, .. },
                ..
            }) => (percent as u32).max(*min).min(*max),
            _ => anyhow::bail!("unexpected parameter type for brightness"),
        };
        self.control_device(device, cap, value).await
    }

    pub async fn set_color_temperature(
        &self,
        device: &HttpDeviceInfo,
        kelvin: u32,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("colorTemperatureK")
            .ok_or_else(|| anyhow::anyhow!("device has no colorTemperatureK"))?;
        let value = match &cap.parameters {
            Some(DeviceParameters::Integer {
                range: IntegerRange { min, max, .. },
                ..
            }) => (kelvin).max(*min).min(*max),
            _ => anyhow::bail!("unexpected parameter type for colorTemperatureK"),
        };
        self.control_device(device, cap, value).await
    }

    pub async fn set_color_rgb(
        &self,
        device: &HttpDeviceInfo,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("colorRgb")
            .ok_or_else(|| anyhow::anyhow!("device has no colorRgb"))?;
        let value = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        self.control_device(device, cap, value).await
    }

    pub async fn set_segment_rgb(
        &self,
        device: &HttpDeviceInfo,
        segment: u32,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("segmentedColorRgb")
            .ok_or_else(|| anyhow::anyhow!("device has no segmentedColorRgb"))?;
        let value = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        self.control_device(
            device,
            cap,
            json!({
                "segment": vec![segment],
                "rgb": value,
            }),
        )
        .await
    }

    pub async fn set_segment_brightness(
        &self,
        device: &HttpDeviceInfo,
        segment: u32,
        percent: u8,
    ) -> anyhow::Result<ControlDeviceResponseCapability> {
        let cap = device
            .capability_by_instance("segmentedBrightness")
            .ok_or_else(|| anyhow::anyhow!("device has no segmentedBrightness"))?;

        let (min, max) = device
            .supports_segmented_brightness()
            .ok_or_else(|| anyhow::anyhow!("device doesnt support segmented brightness"))?;

        let value = (percent as u32).max(min).min(max);

        self.control_device(
            device,
            cap,
            json!({
                "segment": vec![segment],
                "brightness": value,
            }),
        )
        .await
    }
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDeviceScenesResponse {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub code: u32,
    #[serde(rename = "msg")]
    pub message: String,
    pub payload: GetDeviceScenesResponsePayload,
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDeviceScenesResponsePayload {
    pub sku: String,
    pub device: String,
    pub capabilities: Vec<DeviceCapability>,
}

#[derive(Serialize, Debug)]
struct GetDeviceScenesRequest {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub payload: GetDeviceScenesPayload,
}

#[derive(Serialize, Debug)]
struct GetDeviceScenesPayload {
    pub sku: String,
    pub device: String,
}

#[derive(Serialize, Debug)]
struct ControlDeviceRequest {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub payload: ControlDevicePayload,
}

#[derive(Serialize, Debug)]
struct ControlDevicePayload {
    pub sku: String,
    pub device: String,
    pub capability: ControlDeviceCapability,
}

#[derive(Serialize, Debug)]
struct ControlDeviceCapability {
    #[serde(rename = "type")]
    pub kind: DeviceCapabilityKind,
    pub instance: String,
    pub value: JsonValue,
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct ControlDeviceResponse {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub code: u32,
    #[serde(rename = "msg")]
    pub message: String,

    pub capability: ControlDeviceResponseCapability,
}

#[derive(Deserialize, Debug)]
#[allow(unused)]
pub struct ControlDeviceResponseCapability {
    #[serde(rename = "type")]
    pub kind: DeviceCapabilityKind,
    pub instance: String,
    pub value: JsonValue,
    pub state: JsonValue,
}

#[derive(Serialize, Debug)]
struct GetDeviceStateRequest {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub payload: GetDeviceStateRequestPayload,
}

#[derive(Serialize, Debug)]
struct GetDeviceStateRequestPayload {
    pub sku: String,
    pub device: String,
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDeviceStateResponse {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub code: u32,
    #[serde(rename = "msg")]
    pub message: String,
    pub payload: HttpDeviceState,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct HttpDeviceState {
    pub sku: String,
    pub device: String,
    pub capabilities: Vec<DeviceCapabilityState>,
}

impl HttpDeviceState {
    pub fn capability_by_instance(&self, instance: &str) -> Option<&DeviceCapabilityState> {
        self.capabilities
            .iter()
            .find(|c| c.instance.eq_ignore_ascii_case(instance))
    }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "type")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct DeviceCapabilityState {
    #[serde(rename = "type")]
    pub kind: DeviceCapabilityKind,
    pub instance: String,
    pub state: JsonValue,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceListFetch {
    /// When Govee sent this list, in milliseconds since the Unix epoch.
    pub fetched_at_ms: u64,
    pub devices: Vec<HttpDeviceInfo>,
}

/// Versions before the fetch time cached the device list under another key.
/// An add-on updated while Govee's API fails has nothing under the new key
/// yet, so it serves that list, as fetched before any later one.
fn or_legacy_device_list(
    fetched: anyhow::Result<DeviceListFetch>,
    cache: &sqlite_cache::Cache,
) -> anyhow::Result<DeviceListFetch> {
    match fetched {
        Ok(list) => Ok(list),
        Err(err) => match legacy_device_list(cache) {
            Some(list) => {
                log::warn!("{err:#}, will use the device list an earlier version cached");
                Ok(list)
            }
            None => Err(err),
        },
    }
}

/// Fetch time given to a device list an earlier version cached, which has
/// none. It is older than any real fetch, and discovery never counts it as a
/// device list that leaves a control out.
pub const LEGACY_DEVICE_LIST_FETCHED_AT_MS: u64 = 0;

fn legacy_device_list(cache: &sqlite_cache::Cache) -> Option<DeviceListFetch> {
    let devices: Vec<HttpDeviceInfo> =
        crate::cache::read_cached_value(cache, "http-api", "device-list")?;
    Some(DeviceListFetch {
        fetched_at_ms: LEGACY_DEVICE_LIST_FETCHED_AT_MS,
        devices,
    })
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDevicesResponse {
    pub code: u32,
    pub message: String,
    pub data: Vec<HttpDeviceInfo>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct HttpDeviceInfo {
    pub sku: String,
    pub device: String,
    #[serde(default, rename = "deviceName")]
    pub device_name: String,
    #[serde(default, rename = "type")]
    pub device_type: DeviceType,
    pub capabilities: Vec<DeviceCapability>,
}

impl HttpDeviceInfo {
    pub fn capability_by_instance(&self, instance: &str) -> Option<&DeviceCapability> {
        self.capabilities
            .iter()
            .find(|c| c.instance.eq_ignore_ascii_case(instance))
    }

    pub fn supports_rgb(&self) -> bool {
        self.capability_by_instance("colorRgb").is_some()
    }

    pub fn supports_brightness(&self) -> bool {
        self.capability_by_instance("brightness").is_some()
    }

    pub fn supports_dynamic_scenes(&self) -> bool {
        self.capabilities
            .iter()
            .any(|cap| cap.kind == DeviceCapabilityKind::DynamicScene)
    }

    /// If supported, returns the number of segments
    pub fn supports_segmented_rgb(&self) -> Option<std::ops::Range<u32>> {
        let cap = self.capability_by_instance("segmentedColorRgb")?;
        let field = cap.struct_field_by_name("segment")?;
        match field.field_type {
            DeviceParameters::Array {
                size:
                    Some(ArraySize {
                        // These are the display indices. eg: 1-based
                        min: label_min,
                        max: label_max,
                    }),
                element_range:
                    Some(ElementRange {
                        // These are the actual indices. eg: 0-based
                        min: range_min,
                        // We ignore the max here, because the data
                        // reported by Govee can be bogus:
                        // <https://developer.govee.com/discuss/6599afb91cb48d002dbed2b8>
                        max: _,
                    }),
                ..
            } => {
                // This range is an inclusive range, so add 1
                let num_segments = (1 + label_max).saturating_sub(label_min);
                // Return our exclusive range
                Some(range_min..range_min + num_segments)
            }
            _ => None,
        }
    }

    pub fn supports_segmented_brightness(&self) -> Option<(u32, u32)> {
        let cap = self.capability_by_instance("segmentedBrightness")?;
        let field = cap.struct_field_by_name("brightness")?;
        match &field.field_type {
            DeviceParameters::Integer {
                range: IntegerRange { min, max, .. },
                ..
            } => Some((*min, *max)),
            _ => None,
        }
    }

    pub fn get_color_temperature_range(&self) -> Option<(u32, u32)> {
        let cap = self.capability_by_instance("colorTemperatureK")?;

        match cap.parameters {
            Some(DeviceParameters::Integer {
                range: IntegerRange { min, max, .. },
                ..
            }) => Some((min, max)),
            _ => None,
        }
    }
}

/// Helper to generate boilerplate around govee enum string types
macro_rules! enum_string {
    {pub enum $name:ident {
     $($var:ident = $label:literal),* $(,)?
     }
    } => {

#[derive(Debug, Clone, PartialEq, Eq, strum_macros::Display, strum_macros::EnumString)]
pub enum $name {
    $(
        #[strum(serialize = $label)]
        $var,
    )*
        Other(String),
}

impl Default for $name {
    fn default() -> Self {
        Self::Other("NONE".to_string())
    }
}

impl<'de> Deserialize<'de> for $name {
    fn deserialize<D>(d: D) -> Result<Self, <D as Deserializer<'de>>::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(d)?;

        if let Ok(t) = s.parse::<Self>() {
            Ok(t)
        } else {
            Ok(Self::Other(s))
        }
    }
}

impl Serialize for $name {
    fn serialize<S>(&self, serializer: S) -> Result<<S as Serializer>::Ok, <S as Serializer>::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Other(s) => s.serialize(serializer),
            _ => self.to_string().serialize(serializer),
        }
    }
}

    }
}

enum_string! {
pub enum DeviceType {
    Light = "devices.types.light",
    AirPurifier = "devices.types.air_purifier",
    Thermometer = "devices.types.thermometer",
    Socket = "devices.types.socket",
    Sensor = "devices.types.sensor",
    Heater = "devices.types.heater",
    Humidifier = "devices.types.humidifier",
    Dehumidifier = "devices.types.dehumidifier",
    IceMaker = "devices.types.ice_maker",
    AromaDiffuser = "devices.types.aroma_diffuser",
    Fan = "devices.types.fan",
    Kettle = "devices.types.kettle",
}
}

enum_string! {
pub enum DeviceCapabilityKind {
    OnOff = "devices.capabilities.on_off",
    Toggle = "devices.capabilities.toggle",
    Range = "devices.capabilities.range",
    Mode = "devices.capabilities.mode",
    ColorSetting = "devices.capabilities.color_setting",
    SegmentColorSetting = "devices.capabilities.segment_color_setting",
    MusicSetting = "devices.capabilities.music_setting",
    DynamicScene = "devices.capabilities.dynamic_scene",
    WorkMode = "devices.capabilities.work_mode",
    DynamicSetting = "devices.capabilities.dynamic_setting",
    TemperatureSetting = "devices.capabilities.temperature_setting",
    Online = "devices.capabilities.online",
    Property = "devices.capabilities.property",
    Event = "devices.capabilities.event",
}
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct DeviceCapability {
    #[serde(rename = "type")]
    pub kind: DeviceCapabilityKind,
    pub instance: String,
    pub parameters: Option<DeviceParameters>,
    #[serde(rename = "alarmType")]
    pub alarm_type: Option<u32>,
    #[serde(rename = "eventState")]
    pub event_state: Option<JsonValue>,
}

impl DeviceCapability {
    pub fn enum_parameter_by_name(&self, name: &str) -> Option<u32> {
        self.parameters
            .as_ref()
            .and_then(|p| p.enum_parameter_by_name(name))
    }

    pub fn struct_field_by_name(&self, name: &str) -> Option<&StructField> {
        match &self.parameters {
            Some(DeviceParameters::Struct { fields }) => {
                fields.iter().find(|f| f.field_name == name)
            }
            _ => None,
        }
    }

    fn music_mode_options(&self) -> Option<&[EnumOption]> {
        if self.kind != DeviceCapabilityKind::MusicSetting
            || !self.instance.eq_ignore_ascii_case("musicMode")
        {
            return None;
        }

        match &self.struct_field_by_name("musicMode")?.field_type {
            DeviceParameters::Enum { options } => Some(options),
            _ => None,
        }
    }

    /// Whether this capability can produce at least one valid Platform music
    /// payload. Entity discovery and payload construction share this predicate
    /// so incomplete metadata cannot publish a slider that controls nothing.
    pub fn has_music_mode_options(&self) -> bool {
        self.music_mode_options()
            .map(|options| {
                options
                    .iter()
                    .any(|option| enum_option_u32(&option.value).is_some())
            })
            .unwrap_or(false)
    }

    pub fn music_mode_parameter_by_name(&self, name: &str) -> Option<u32> {
        self.music_mode_options()?
            .iter()
            .find(|option| option.name == name)
            .and_then(|option| enum_option_u32(&option.value))
    }
}

/// A Govee enum option's `value` as a `u32`, or `None` when it is absent,
/// non-integral, or outside the range the wire format can carry.
///
/// The unchecked `as u32` this replaces wrapped silently: a `-1` in malformed
/// capability metadata became 4294967295, and 4294967296 became 0. Discovery
/// then published a control that looked actionable and sent a value Govee
/// rejects. `as_u64` rejects negatives before the width check does the rest.
fn enum_option_u32(value: &JsonValue) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "dataType")]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub enum DeviceParameters {
    #[serde(rename = "ENUM")]
    Enum { options: Vec<EnumOption> },
    #[serde(rename = "INTEGER")]
    Integer {
        unit: Option<String>,
        range: IntegerRange,
    },
    #[serde(rename = "STRUCT")]
    Struct { fields: Vec<StructField> },
    #[serde(rename = "Array")]
    Array {
        size: Option<ArraySize>,
        #[serde(rename = "elementRange")]
        element_range: Option<ElementRange>,
        #[serde(rename = "elementType")]
        element_type: Option<String>,
        #[serde(default)]
        options: Vec<ArrayOption>,
    },
}

impl DeviceParameters {
    pub fn enum_parameter_by_name(&self, name: &str) -> Option<u32> {
        match self {
            DeviceParameters::Enum { options } => options
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| enum_option_u32(&e.value)),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
// No deny_unknown_fields here, because we embed via flatten
pub struct StructField {
    #[serde(rename = "fieldName")]
    pub field_name: String,

    #[serde(flatten)]
    pub field_type: DeviceParameters,

    #[serde(rename = "defaultValue")]
    pub default_value: Option<JsonValue>,

    #[serde(default)]
    pub required: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct ElementRange {
    pub min: u32,
    pub max: u32,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct ArraySize {
    pub min: u32,
    pub max: u32,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct IntegerRange {
    pub min: u32,
    pub max: u32,
    pub precision: u32,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct EnumOption {
    #[serde(deserialize_with = "deserialize_option_name")]
    pub name: String,
    #[serde(default)]
    pub value: JsonValue,
    #[serde(flatten)]
    pub extras: HashMap<String, JsonValue>,
}

// H66A1 movieMode names may be translation maps instead of plain strings.
// Keep the internal type unchanged so all existing callers and cache entries work.
fn deserialize_option_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = JsonValue::deserialize(deserializer)?;
    match value {
        JsonValue::String(name) => Ok(name),
        JsonValue::Object(names) => {
            for key in ["key", "en"] {
                if let Some(name) = names
                    .get(key)
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(name.to_owned());
                }
            }
            let mut keys: Vec<_> = names.keys().collect();
            keys.sort();
            keys.into_iter()
                .find_map(|key| names[key].as_str().filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .ok_or_else(|| serde::de::Error::custom("option name has no non-empty translation"))
        }
        _ => Err(serde::de::Error::custom(
            "option name must be text or a translation map",
        )),
    }
}

#[cfg(test)]
mod localized_option_name_tests {
    use super::*;

    #[test]
    fn h66a1_localized_names_keep_values_and_plain_names() {
        let option: EnumOption = serde_json::from_value(json!({
            "name": {"de":"Spiel", "ja":"ゲーム", "en":"Game", "key":"Game"},
            "value": 0
        }))
        .unwrap();
        assert_eq!(option.name, "Game");
        assert_eq!(option.value, json!(0));
        let plain: EnumOption = serde_json::from_value(json!({"name":"Game", "value":0})).unwrap();
        assert_eq!(
            serde_json::to_value(option).unwrap(),
            serde_json::to_value(plain).unwrap()
        );
    }

    #[test]
    fn h66a1_localized_names_have_stable_fallbacks() {
        for (name, expected) in [
            (json!({"de":"Spiel", "key":"Game"}), "Game"),
            (json!({"fr":"Jeu", "de":"Spiel"}), "Spiel"),
        ] {
            let option: EnumOption =
                serde_json::from_value(json!({"name":name,"value":0})).unwrap();
            assert_eq!(option.name, expected);
        }
    }

    #[test]
    fn localized_names_prefer_key_over_en() {
        let option: EnumOption = serde_json::from_value(json!({
            "name": {"key":"on", "en":"On", "de":"An"},
            "value": 1
        }))
        .unwrap();
        assert_eq!(option.name, "on");
    }

    #[test]
    fn h66a1_localized_names_reject_invalid_types() {
        for name in [
            json!(null),
            json!(42),
            json!([]),
            json!({}),
            json!({"en":42}),
        ] {
            assert!(serde_json::from_value::<EnumOption>(json!({"name":name,"value":0})).is_err());
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
pub struct ArrayOption {
    pub value: u32,
}

pub fn from_json<T: serde::de::DeserializeOwned, S: AsRef<[u8]>>(text: S) -> anyhow::Result<T> {
    from_json_with_policy(text, should_log_sensitive_data())
}

pub(crate) fn from_json_with_policy<T: serde::de::DeserializeOwned, S: AsRef<[u8]>>(
    text: S,
    allow_sensitive: bool,
) -> anyhow::Result<T> {
    let text = text.as_ref();
    serde_json_path_to_error::from_slice(text).map_err(|error| {
        anyhow::anyhow!(
            "{}",
            describe_json_error_with_policy::<T>(&error, text, allow_sensitive)
        )
    })
}

#[derive(Deserialize)]
struct EmbeddedRequestStatus {
    #[serde(rename = "message", alias = "msg")]
    _message: String,
    #[serde(alias = "code")]
    status: u16,
}

fn embedded_http_failure_message_with_policy(
    url: &reqwest::Url,
    status: u16,
    body: &[u8],
    allow_sensitive: bool,
) -> String {
    let url = describe_request_url(url);
    let status = reqwest::StatusCode::from_u16(status)
        .map(|code| format!("code {code}"))
        .unwrap_or_else(|_| format!("status={status}"));
    format!(
        "Request to {url} failed with {status}. {}",
        describe_sensitive_body_with_policy(body, allow_sensitive)
    )
}

fn http_status_failure_message_with_policy(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    body: &[u8],
    allow_sensitive: bool,
) -> String {
    let url = describe_request_url(url);
    format!(
        "request {url} status {}: {}. {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        describe_sensitive_body_with_policy(body, allow_sensitive)
    )
}

fn http_status_failure_with_policy(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    body: &[u8],
    allow_sensitive: bool,
) -> anyhow::Error {
    anyhow::anyhow!(http_status_failure_message_with_policy(
        url,
        status,
        body,
        allow_sensitive
    ))
}

#[derive(Error, Debug)]
#[error("Failed with status {status} {}: {content}", .status.canonical_reason().unwrap_or(""))]
pub struct HttpRequestFailed {
    status: reqwest::StatusCode,
    content: String,
}

impl HttpRequestFailed {
    #[allow(unused)]
    pub fn from_err(err: &anyhow::Error) -> Option<&Self> {
        err.root_cause().downcast_ref::<Self>()
    }
}

fn parse_json_body_with_policy<T: serde::de::DeserializeOwned>(
    url: &reqwest::Url,
    data: &[u8],
    allow_sensitive: bool,
) -> anyhow::Result<T> {
    let diagnostic_url = describe_request_url(url);

    if let Ok(status) = from_json_with_policy::<EmbeddedRequestStatus, _>(data, allow_sensitive) {
        if status.status != reqwest::StatusCode::OK.as_u16() {
            let content = embedded_http_failure_message_with_policy(
                url,
                status.status,
                data,
                allow_sensitive,
            );
            if let Ok(code) = reqwest::StatusCode::from_u16(status.status) {
                return Err(HttpRequestFailed {
                    status: code,
                    content,
                })
                .with_context(|| format!("parsing {diagnostic_url} response"));
            }

            anyhow::bail!(content);
        }
    }

    from_json_with_policy(data, allow_sensitive)
        .with_context(|| format!("parsing {diagnostic_url} response"))
}

pub async fn json_body<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> anyhow::Result<T> {
    let url = response.url().clone();
    let diagnostic_url = describe_request_url(&url);
    let data = response
        .bytes()
        .await
        .with_context(|| format!("read {diagnostic_url} response body"))?;

    parse_json_body_with_policy(&url, &data, should_log_sensitive_data())
}

pub async fn http_response_body<R: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> anyhow::Result<R> {
    let url = response.url().clone();
    let diagnostic_url = describe_request_url(&url);

    let status = response.status();
    if !status.is_success() {
        let body_bytes = response.bytes().await.with_context(|| {
            format!(
                "request {diagnostic_url} status {}: {}, and failed to read response body",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            )
        })?;

        return Err(http_status_failure_with_policy(
            &url,
            status,
            &body_bytes,
            should_log_sensitive_data(),
        ));
    }
    json_body(response).await.with_context(|| {
        format!(
            "request {diagnostic_url} status {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )
    })
}

impl GoveeApiClient {
    async fn get_request_with_json_response<T: reqwest::IntoUrl, R: serde::de::DeserializeOwned>(
        &self,
        url: T,
    ) -> anyhow::Result<R> {
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?
            .request(Method::GET, url)
            .header("Govee-API-Key", &self.key)
            .send()
            .await?;

        http_response_body(response).await
    }

    async fn request_with_json_response<
        T: reqwest::IntoUrl,
        B: serde::Serialize,
        R: serde::de::DeserializeOwned,
    >(
        &self,
        method: Method,
        url: T,
        body: &B,
        dispatch: Dispatch<'_>,
    ) -> anyhow::Result<R> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;
        let request = client
            .request(method, url)
            .header("Govee-API-Key", &self.key)
            .json(body)
            .build()?;
        dispatch.handoff(None).await;
        let response = client.execute(request).await?;

        http_response_body(response).await
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use serde::Deserialize;

    #[tokio::test]
    async fn a_cached_device_list_keeps_the_time_govee_sent_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let received = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                received.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"code":200,"message":"success","data":[]}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });

        let client = GoveeApiClient::new_for_test("key", url);
        let first = client.get_device_list().await.unwrap();
        let replay = client.get_device_list().await.unwrap();
        server.abort();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "the second read is cached"
        );
        assert_eq!(
            replay.fetched_at_ms, first.fetched_at_ms,
            "a cached copy is not a new device list"
        );
    }

    fn fresh_cache() -> sqlite_cache::Cache {
        let connection = sqlite_cache::rusqlite::Connection::open_in_memory()
            .expect("open in-memory SQLite connection");
        sqlite_cache::Cache::new(
            sqlite_cache::CacheConfig {
                flush_gc_ratio: 1024,
                flush_interval: Duration::from_secs(900),
                max_ttl: None,
            },
            connection,
        )
        .expect("create in-memory cache")
    }

    #[tokio::test]
    async fn an_update_during_an_outage_serves_the_earlier_cached_list() {
        let cache = fresh_cache();
        assert!(
            or_legacy_device_list(Err(anyhow::anyhow!("outage")), &cache).is_err(),
            "nothing cached, so the error stands"
        );

        let devices: Vec<HttpDeviceInfo> = serde_json::from_value(
            serde_json::from_str::<JsonValue>(include_str!("../test-data/purifier-h7124.json"))
                .unwrap()["data"]
                .clone(),
        )
        .unwrap();
        // An earlier version cached this list, and its soft TTL has passed.
        crate::cache::cache_get_inner(
            &cache,
            CacheGetOptions {
                topic: "http-api",
                key: "device-list",
                soft_ttl: Duration::from_secs(900),
                hard_ttl: ONE_WEEK,
                negative_ttl: Duration::from_secs(60),
                allow_stale: true,
            },
            async { Ok(CacheComputeResult::WithTtl(devices.clone(), Duration::ZERO)) },
        )
        .await
        .unwrap();

        let list = or_legacy_device_list(Err(anyhow::anyhow!("outage")), &cache)
            .expect("the earlier list");
        assert_eq!(list.fetched_at_ms, 0, "older than any new fetch");
        assert_eq!(list.devices.len(), devices.len());

        let fresh = DeviceListFetch {
            fetched_at_ms: 5,
            devices: vec![],
        };
        assert_eq!(
            or_legacy_device_list(Ok(fresh), &cache)
                .unwrap()
                .fetched_at_ms,
            5,
            "a successful fetch wins over the earlier list"
        );
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct NumericResponse {
        value: u64,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct NestedNumericResponse {
        data: NumericResponse,
    }

    const SCENE_LIST: &str = include_str!("../test-data/scenes.json");

    #[test]
    fn get_device_scenes() {
        let resp: GetDeviceScenesResponse = from_json(&SCENE_LIST).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    const GET_DEVICE_STATE_EXAMPLE: &str = include_str!("../test-data/get_device_state.json");

    #[test]
    fn get_device_state() {
        let resp: GetDeviceStateResponse = from_json(&GET_DEVICE_STATE_EXAMPLE).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    const LIST_DEVICES_EXAMPLE: &str = include_str!("../test-data/list_devices.json");
    const LIST_DEVICES_EXAMPLE2: &str = include_str!("../test-data/list_devices_2.json");

    #[test]
    fn list_devices_issue4() {
        let resp: GetDevicesResponse =
            from_json(&include_str!("../test-data/list_devices_issue4.json")).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn list_devices_2() {
        let resp: GetDevicesResponse = from_json(&LIST_DEVICES_EXAMPLE2).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn list_devices() {
        let resp: GetDevicesResponse = from_json(&LIST_DEVICES_EXAMPLE).unwrap();
        k9::assert_matches_snapshot!(format!("{resp:#?}"));
    }

    #[test]
    fn enum_repr() {
        k9::assert_equal!(
            serde_json::to_string(&DeviceType::Light).unwrap(),
            "\"devices.types.light\""
        );
        k9::assert_equal!(
            serde_json::to_string(&DeviceType::Other("something".to_string())).unwrap(),
            "\"something\""
        );
    }

    #[test]
    fn request_ids_are_unique_uuids() {
        let first = request_id();
        let second = request_id();

        assert_ne!(first, "uuid");
        assert_ne!(first, second);
        uuid::Uuid::parse_str(&first).unwrap();
        uuid::Uuid::parse_str(&second).unwrap();
    }

    #[test]
    fn test_api_base_is_scoped_to_one_client() {
        let ordinary = GoveeApiClient::new("test-key");
        let redirected = GoveeApiClient::new_for_test("test-key", "http://127.0.0.1:12345");

        assert_eq!(
            ordinary.endpoint("/probe"),
            "https://openapi.api.govee.com/probe"
        );
        assert_eq!(
            redirected.endpoint("/probe"),
            "http://127.0.0.1:12345/probe"
        );
    }

    #[test]
    fn from_json_error_withholds_top_level_rejected_value() {
        let body = br#"{"value":"PASSWORD_SENTINEL"}"#;
        let error = from_json_with_policy::<NumericResponse, _>(body, false)
            .expect_err("string must not deserialize as u64");
        let rendered = format!("{error:#}");

        assert!(!rendered.contains("PASSWORD_SENTINEL"), "{rendered}");
        assert!(
            rendered.contains("NumericResponse JSON Data error"),
            "{rendered}"
        );
        assert!(rendered.contains("line 1"), "{rendered}");
        assert!(
            rendered.contains(&format!("Response body withheld ({} bytes)", body.len())),
            "{rendered}"
        );
    }

    #[test]
    fn from_json_error_withholds_nested_rejected_value() {
        let body = br#"{"data":{"value":"TOKEN_SENTINEL"}}"#;
        let error = from_json_with_policy::<NestedNumericResponse, _>(body, false)
            .expect_err("nested string must not deserialize as u64");
        let rendered = format!("{error:#}");

        assert!(!rendered.contains("TOKEN_SENTINEL"), "{rendered}");
        assert!(
            rendered.contains("NestedNumericResponse JSON Data error"),
            "{rendered}"
        );
        assert!(rendered.contains("column "), "{rendered}");
    }

    #[test]
    fn authenticated_http_failure_chains_withhold_body_and_url_secrets() {
        let url = reqwest::Url::parse("https://example.com/path?token=QUERY_SENTINEL")
            .expect("test URL must parse");
        let body = br#"{"message":"BODY_SENTINEL","status":401,"token":"TOKEN_SENTINEL"}"#;

        let embedded = parse_json_body_with_policy::<NumericResponse>(&url, body, false)
            .expect_err("embedded status 401 must fail");
        let status =
            http_status_failure_with_policy(&url, reqwest::StatusCode::UNAUTHORIZED, body, false);

        for error in [&embedded, &status] {
            let rendered = format!("{error:#}");
            for secret in ["QUERY_SENTINEL", "BODY_SENTINEL", "TOKEN_SENTINEL"] {
                assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
            }
            assert!(rendered.contains("https://example.com/path"), "{rendered}");
            assert!(
                rendered.contains(&format!("Response body withheld ({} bytes)", body.len())),
                "{rendered}"
            );
        }
        let embedded = format!("{embedded:#}");
        let status = format!("{status:#}");
        assert!(
            embedded.contains("parsing https://example.com/path response"),
            "{embedded}"
        );
        assert!(embedded.contains("code 401 Unauthorized"), "{embedded}");
        assert!(status.contains("status 401: Unauthorized"), "{status}");
    }

    #[test]
    fn embedded_http_failure_retains_unknown_numeric_status() {
        let url = reqwest::Url::parse("https://example.com/path").expect("test URL must parse");
        let rendered = embedded_http_failure_message_with_policy(
            &url,
            99,
            br#"{"token":"TOKEN_SENTINEL"}"#,
            false,
        );

        assert!(rendered.contains("status=99"), "{rendered}");
        assert!(!rendered.contains("TOKEN_SENTINEL"), "{rendered}");
    }

    /// The recorded H6072 fixture carries a real `musicMode` capability, so
    /// these assert the wire shape against Govee's own schema rather than a
    /// hand-written stub.
    fn music_capability() -> DeviceCapability {
        music_device()
            .capability_by_instance("musicMode")
            .cloned()
            .expect("fixture has a musicMode capability")
    }

    #[test]
    fn music_payload_carries_the_requested_sensitivity() {
        let cap = music_capability();
        let payload = build_music_mode_payload(
            &cap,
            "Rhythm",
            MusicModeSettings {
                sensitivity: 55,
                rgb: None,
            },
        )
        .expect("Rhythm is a style in the fixture");

        assert_eq!(payload["sensitivity"], 55);
        assert_eq!(payload["autoColor"], 1);
        assert!(
            !payload["musicMode"].is_null(),
            "the style must resolve to its enum value: {payload}"
        );
    }

    /// The wire format carries `musicMode` as a u32. The unchecked cast this
    /// replaces turned -1 into 4294967295 and 4294967296 into 0, so malformed
    /// metadata could publish an actionable control that sends a value Govee
    /// rejects. Boundaries are asserted on both sides of the u32 range.
    #[test]
    fn enum_option_values_outside_u32_are_rejected_not_wrapped() {
        use serde_json::json;

        assert_eq!(enum_option_u32(&json!(0)), Some(0));
        assert_eq!(enum_option_u32(&json!(1)), Some(1));
        assert_eq!(enum_option_u32(&json!(4294967295u64)), Some(u32::MAX));

        // -1 wrapped to u32::MAX under `as u32`; 4294967296 wrapped to 0.
        assert_eq!(enum_option_u32(&json!(-1)), None);
        assert_eq!(enum_option_u32(&json!(4294967296u64)), None);

        // Non-integral values were already excluded and must stay excluded.
        assert_eq!(enum_option_u32(&json!("4")), None);
        assert_eq!(enum_option_u32(&json!(1.5)), None);
        assert_eq!(enum_option_u32(&json!(null)), None);
    }

    /// The discovery predicate and the lookup must agree. If `has_music_mode_options`
    /// accepted a value the lookup then rejects, discovery publishes a slider whose
    /// every write fails.
    #[test]
    fn music_mode_predicate_and_lookup_agree_on_out_of_range_values() {
        use serde_json::json;

        let mut cap = test::music_device()
            .capability_by_instance("musicMode")
            .cloned()
            .expect("fixture has a musicMode capability");

        if let Some(DeviceParameters::Struct { fields }) = &mut cap.parameters {
            for field in fields.iter_mut() {
                if field.field_name == "musicMode" {
                    if let DeviceParameters::Enum { options } = &mut field.field_type {
                        for option in options.iter_mut() {
                            option.value = json!(-1);
                        }
                    }
                }
            }
        }

        assert!(
            !cap.has_music_mode_options(),
            "a capability whose only values are out of range offers nothing to select"
        );
    }

    #[test]
    fn music_payload_defaults_match_the_previous_hardcode() {
        let cap = music_capability();
        let payload = build_music_mode_payload(&cap, "Rhythm", MusicModeSettings::default())
            .expect("Rhythm is a style in the fixture");

        // Before the preference existed this call always sent 100/1. An
        // install that never touches the slider must be byte-identical.
        assert_eq!(payload["sensitivity"], 100);
        assert_eq!(payload["autoColor"], 1);
    }

    #[test]
    fn music_payload_clamps_out_of_range_sensitivity() {
        let cap = music_capability();
        let payload = build_music_mode_payload(
            &cap,
            "Rhythm",
            MusicModeSettings {
                sensitivity: 255,
                rgb: None,
            },
        )
        .unwrap();
        assert_eq!(payload["sensitivity"], 100);
    }

    #[test]
    fn music_payload_uses_a_single_rgb_and_disables_auto_color() {
        let cap = music_capability();
        let payload = build_music_mode_payload(
            &cap,
            "Rhythm",
            MusicModeSettings {
                sensitivity: 55,
                rgb: Some(0x123456),
            },
        )
        .expect("Rhythm is a style in the fixture");

        assert_eq!(payload["autoColor"], 0);
        assert_eq!(payload["rgb"], 0x123456);
    }

    #[test]
    fn music_payload_clamps_rgb_to_the_platform_range() {
        let cap = music_capability();
        let payload = build_music_mode_payload(
            &cap,
            "Rhythm",
            MusicModeSettings {
                sensitivity: 55,
                rgb: Some(u32::MAX),
            },
        )
        .expect("Rhythm is a style in the fixture");

        assert_eq!(payload["rgb"], 0x00ff_ffff);
    }

    #[test]
    fn music_payload_omits_rgb_and_keeps_auto_color_by_default() {
        let cap = music_capability();
        let payload = build_music_mode_payload(&cap, "Rhythm", MusicModeSettings::default())
            .expect("Rhythm is a style in the fixture");

        assert_eq!(payload["autoColor"], 1);
        assert!(payload.get("rgb").is_none(), "{payload}");
    }

    #[test]
    fn music_payload_is_none_for_an_unknown_style() {
        let cap = music_capability();
        assert!(
            build_music_mode_payload(
                &cap,
                "NotAStyle",
                MusicModeSettings {
                    sensitivity: 50,
                    rgb: None,
                }
            )
            .is_none(),
            "an unmapped style must fall through to the scene lookup, not \
             send a malformed music_setting call"
        );
    }

    /// A `musicMode` capability whose parameters are absent (or not a struct)
    /// must yield no payload at all. Sending `music_setting` without the
    /// required `musicMode` field is the 400 `Missing parameter` case; falling
    /// through to the ordinary scene lookup is the correct recovery.
    #[test]
    fn music_payload_is_none_when_the_capability_has_no_music_mode_field() {
        let cap = DeviceCapability {
            kind: DeviceCapabilityKind::MusicSetting,
            instance: "musicMode".to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        };

        assert!(
            build_music_mode_payload(
                &cap,
                "Rhythm",
                MusicModeSettings {
                    sensitivity: 50,
                    rgb: None,
                }
            )
            .is_none(),
            "a capability with no musicMode struct field cannot produce a \
             well-formed music_setting call"
        );
    }

    // ---- Live Platform API path, exercised against a real in-process server ----
    //
    // The music payload tests above prove the JSON we *build*. These prove the
    // JSON that actually leaves the process: `set_scene_by_name_with_music_settings`
    // through `control_device`, `request_with_json_response`, reqwest, and back.
    // No new dependency: axum and tokio are already in the tree, and the base URL
    // override is `#[cfg(test)]` so production cannot reach it.

    use std::sync::{Arc, Mutex};

    /// Requests the bridge sent, captured in order.
    pub(crate) type Captured = Arc<Mutex<Vec<JsonValue>>>;

    /// Live-path tests share one capture server, so they assert on request
    /// *position*. Hold this for the duration of each one: without it, a
    /// concurrent test's request lands in between and the count is wrong.
    static LIVE_PATH: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Take the serialization lock, ignoring poisoning. A panic in one live test
    /// should surface as that test's own failure, not as a `PoisonError`
    /// cascade that hides it in every sibling.
    pub(crate) fn live_path_guard() -> std::sync::MutexGuard<'static, ()> {
        LIVE_PATH.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The capture server runs on its own thread with its own runtime and
    /// returns its base URL alongside the request sink.
    ///
    /// Spawning it inside a `#[tokio::test]` looks fine and passes in isolation,
    /// but that runtime is torn down when the test returns, killing the server
    /// for every test that runs after it. A dedicated thread outlives the whole
    /// test binary.
    pub(crate) fn capture_server() -> (String, Captured) {
        use axum::{extract::State as AxumState, routing::post, Json, Router};

        static SERVER: std::sync::OnceLock<(String, Captured)> = std::sync::OnceLock::new();

        SERVER
            .get_or_init(|| {
                let (tx, rx) = std::sync::mpsc::channel();

                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                        .expect("capture-server runtime");

                    rt.block_on(async move {
                        async fn control(
                            AxumState(captured): AxumState<Captured>,
                            Json(body): Json<JsonValue>,
                        ) -> Json<JsonValue> {
                            let instance = body["payload"]["capability"]["instance"]
                                .as_str()
                                .unwrap_or("unknown")
                                .to_string();
                            let value = body["payload"]["capability"]["value"].clone();
                            captured
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(body);
                            Json(serde_json::json!({
                                "requestId": "test",
                                "code": 200,
                                "msg": "success",
                                "capability": {
                                    "type": "devices.capabilities.music_setting",
                                    "instance": instance,
                                    "value": value,
                                    "state": {},
                                },
                            }))
                        }

                        let captured: Captured = Arc::new(Mutex::new(vec![]));
                        let app = Router::new()
                            .route("/router/api/v1/device/control", post(control))
                            .with_state(captured.clone());

                        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                            .await
                            .expect("bind capture server");
                        let addr = listener.local_addr().expect("local addr");
                        tx.send((addr, captured)).expect("hand back the address");

                        axum::serve(listener, app).await.expect("serve");
                    });
                });

                let (addr, captured) = rx.recv().expect("capture server started");
                (format!("http://{addr}"), captured)
            })
            .clone()
    }

    /// The `movieMode` capability a real H66A1 TV Backlight 3 Pro reported in
    /// issue 68, as posted there. Its option name is an object of
    /// translations where every other fixture has plain text.
    pub(crate) const H66A1_MOVIE_MODE: &str = r#"{
  "type": "devices.capabilities.movie_setting",
  "instance": "movieMode",
  "parameters": {
    "dataType": "STRUCT",
    "fields": [{
      "fieldName": "moveMode",
      "dataType": "ENUM",
      "options": [{
        "name": {"de":"Spiel","ja":"ゲーム","en":"Game","it":"Gioco","fr":"Jeu","key":"Game","es":"Juego"},
        "value": 0
      }],
      "required": true
    }]
  }
}"#;

    /// A device-list reply for an account with an H66A1. Only the
    /// `movieMode` capability is real H66A1 data, and it goes out byte for
    /// byte. The light controls around it are the H6052 fixture's, with
    /// `movieMode` in the tenth place, where both reports of this failure
    /// found it (`capabilities[9]`).
    pub(crate) fn h66a1_device_list_body() -> String {
        let list: JsonValue =
            serde_json::from_str(include_str!("../test-data/list_devices_issue4.json")).unwrap();
        let light = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|device| device["sku"] == "H6052")
            .expect("fixture has the H6052 light");
        let mut capabilities: Vec<String> = light["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cap| cap.to_string())
            .collect();
        capabilities.insert(9, H66A1_MOVIE_MODE.to_string());
        format!(
            r#"{{"code":200,"message":"success","data":[{{"sku":"H66A1","device":{device},"deviceName":"TV Backlight 3 Pro","type":"devices.types.light","capabilities":[{capabilities}]}}]}}"#,
            device = light["device"],
            capabilities = capabilities.join(",")
        )
    }

    pub(crate) fn h66a1_device() -> HttpDeviceInfo {
        let resp: GetDevicesResponse = from_json(h66a1_device_list_body()).unwrap();
        resp.data.into_iter().next().unwrap()
    }

    fn h66a1_movie_mode_option(info: &HttpDeviceInfo) -> &EnumOption {
        let cap = info
            .capability_by_instance("movieMode")
            .expect("movieMode is listed");
        assert_eq!(
            cap.kind,
            DeviceCapabilityKind::Other("devices.capabilities.movie_setting".to_string())
        );
        let field = cap
            .struct_field_by_name("moveMode")
            .expect("the moveMode field");
        assert!(field.required);
        match &field.field_type {
            DeviceParameters::Enum { options } => {
                assert_eq!(options.len(), 1);
                &options[0]
            }
            other => panic!("moveMode is not an ENUM: {other:?}"),
        }
    }

    /// Issue 68: the reply is read by the same request and parse step the
    /// bridge uses at startup, then written and read back the way the cache
    /// does it.
    #[tokio::test]
    async fn h66a1_device_list_is_read_and_cached_with_a_plain_option_name() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        assert!(
            h66a1_device_list_body().contains(H66A1_MOVIE_MODE),
            "the posted capability is sent unchanged"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = h66a1_device_list_body();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });

        let client = GoveeApiClient::new_for_test("key", url);
        let resp: GetDevicesResponse = client
            .get_request_with_json_response(client.endpoint("/router/api/v1/user/devices"))
            .await
            .expect("a translated option name must not fail the device list");
        server.abort();

        assert_eq!(resp.data.len(), 1);
        let info = &resp.data[0];
        assert_eq!(info.sku, "H66A1");
        assert_eq!(info.device_type, DeviceType::Light);
        assert_eq!(info.capabilities.len(), 12, "no control is lost");
        assert_eq!(info.capabilities[9].instance, "movieMode");
        let option = h66a1_movie_mode_option(info);
        assert_eq!(option.name, "Game");
        assert_eq!(option.value, json!(0));
        assert!(option.extras.is_empty());

        let cache = fresh_cache();
        let options = CacheGetOptions {
            topic: "http-api",
            key: "device-list-fetch",
            soft_ttl: Duration::from_secs(900),
            hard_ttl: ONE_WEEK,
            negative_ttl: Duration::from_secs(60),
            allow_stale: true,
        };
        let fetch: DeviceListFetch =
            serde_json::from_value(json!({"fetched_at_ms": 5, "devices": resp.data})).unwrap();
        crate::cache::cache_get_inner(&cache, options, async {
            Ok(CacheComputeResult::Value(fetch))
        })
        .await
        .unwrap();

        // What is on disk holds the name as plain text, which is the form
        // versions before this change wrote and can read.
        let stored = cache
            .topic("http-api")
            .unwrap()
            .get("device-list-fetch")
            .unwrap()
            .expect("the list was cached");
        let stored: JsonValue = serde_json::from_slice(&stored.data).unwrap();
        assert_eq!(
            stored
                .pointer("/result/Ok/devices/0/capabilities/9/parameters/fields/0/options/0/name"),
            Some(&json!("Game"))
        );

        let replay: DeviceListFetch = crate::cache::cache_get_inner(&cache, options, async {
            anyhow::bail!("a fresh cache entry is served without a request")
        })
        .await
        .expect("the cached list is readable");
        assert_eq!(replay.fetched_at_ms, 5);
        assert_eq!(h66a1_movie_mode_option(&replay.devices[0]).name, "Game");
    }

    pub(crate) fn music_device() -> HttpDeviceInfo {
        let resp: GetDevicesResponse = from_json(&LIST_DEVICES_EXAMPLE2).unwrap();
        resp.data
            .iter()
            .find(|d| d.capability_by_instance("musicMode").is_some())
            .expect("fixture has a device with musicMode")
            .clone()
    }

    /// Seed the real upstream-cache readers under unique synthetic device keys.
    /// No process-global cache swap or environment override is needed. Platform
    /// cache misses can only reach the local capture server; undoc data is seeded
    /// before any catalog call. Drop removes only this fixture's keys.
    pub(crate) struct SceneCatalogFixture {
        pub info: HttpDeviceInfo,
        pub client: GoveeApiClient,
        keys: Vec<(&'static str, String)>,
    }

    impl SceneCatalogFixture {
        pub(crate) async fn new(
            names: &[&str],
            undoc: Vec<crate::undoc_api::LightEffectCategory>,
        ) -> Self {
            let (base_url, _) = capture_server();
            let mut fixture = Self {
                info: HttpDeviceInfo {
                    sku: format!("TEST-SCENE-{}", request_id()),
                    device: "scene-catalog-fixture".to_string(),
                    device_name: "Scene catalog fixture".to_string(),
                    device_type: DeviceType::Light,
                    capabilities: vec![DeviceCapability {
                        kind: DeviceCapabilityKind::DynamicScene,
                        instance: "lightScene".to_string(),
                        parameters: Some(DeviceParameters::Enum {
                            options: names
                                .iter()
                                .enumerate()
                                .map(|(index, name)| EnumOption {
                                    name: (*name).to_string(),
                                    value: json!(index + 1),
                                    extras: HashMap::new(),
                                })
                                .collect(),
                        }),
                        alarm_type: None,
                        event_state: None,
                    }],
                },
                client: GoveeApiClient::new_for_test("test-key", base_url),
                keys: vec![],
            };
            for prefix in ["scene-list", "scene-list-diy"] {
                let key = format!("{prefix}-{}-{}", fixture.info.sku, fixture.info.device);
                fixture
                    .seed("http-api", key, Vec::<DeviceCapability>::new())
                    .await;
            }
            let key = format!("scenes-{}", fixture.info.sku);
            fixture.seed("undoc-api", key, undoc).await;
            fixture
        }

        fn options<'a>(topic: &'a str, key: &'a str) -> CacheGetOptions<'a> {
            CacheGetOptions {
                topic,
                key,
                soft_ttl: ONE_WEEK,
                hard_ttl: ONE_WEEK,
                negative_ttl: ONE_WEEK,
                allow_stale: false,
            }
        }

        async fn seed<T>(&mut self, topic: &'static str, key: String, value: T)
        where
            T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug + Clone,
        {
            self.keys.push((topic, key.clone()));
            cache_get(Self::options(topic, &key), async {
                Ok(CacheComputeResult::Value(value))
            })
            .await
            .expect("seed catalog fixture cache");
        }

        pub(crate) async fn fail_platform_refresh(&self) {
            let key = format!("scene-list-{}-{}", self.info.sku, self.info.device);
            crate::cache::invalidate_key("http-api", &key).expect("replace fixture key");
            let result =
                cache_get::<Vec<DeviceCapability>, _>(Self::options("http-api", &key), async {
                    anyhow::bail!("scene catalog fixture refresh failure")
                })
                .await;
            assert!(result.is_err(), "seed a cached upstream failure");
        }

        pub(crate) async fn fail_undoc_lookup(&self) {
            let key = format!("scenes-{}", self.info.sku);
            crate::cache::invalidate_key("undoc-api", &key).expect("replace fixture key");
            let result = cache_get::<Vec<crate::undoc_api::LightEffectCategory>, _>(
                Self::options("undoc-api", &key),
                async { anyhow::bail!("scene catalog fixture fallback failure") },
            )
            .await;
            assert!(result.is_err(), "seed a cached fallback failure");
        }
    }

    impl Drop for SceneCatalogFixture {
        fn drop(&mut self) {
            for (topic, key) in &self.keys {
                let _ = crate::cache::invalidate_key(topic, key);
            }
        }
    }

    #[tokio::test]
    async fn regression_scene_catalog_platform_names_exclude_empty_preserve_exact_names() {
        let fixture = SceneCatalogFixture::new(&["", "None", " AURORA ", "None"], vec![]).await;

        assert_eq!(
            fixture
                .client
                .list_scene_names(&fixture.info)
                .await
                .unwrap(),
            vec![" AURORA ", "None"],
            "only the empty name is non-executable; real None and spacing must survive"
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_platform_empty_only_has_no_executable_names() {
        for names in [vec![""], vec![]] {
            let fixture = SceneCatalogFixture::new(&names, vec![]).await;
            assert!(fixture
                .client
                .list_scene_names(&fixture.info)
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn regression_scene_catalog_real_none_still_reaches_the_wire() {
        let _serialized = live_path_guard();
        let fixture = SceneCatalogFixture::new(&["None"], vec![]).await;
        let (_, captured) = capture_server();
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        fixture
            .client
            .set_scene_by_name(&fixture.info, "None")
            .await
            .expect("a real scene called None remains executable");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1);
        assert_eq!(
            sent[before]["payload"]["capability"]["instance"],
            "lightScene"
        );
        assert_eq!(sent[before]["payload"]["capability"]["value"], 1);
    }

    fn live_music_path() -> (
        std::sync::MutexGuard<'static, ()>,
        Captured,
        GoveeApiClient,
        HttpDeviceInfo,
        usize,
    ) {
        let serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let client = GoveeApiClient::new_for_test("test-key", base_url);
        let device = music_device();
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        (serialized, captured, client, device, before)
    }

    #[tokio::test]
    async fn music_effect_sends_the_stored_sensitivity_over_the_wire() {
        let (_serialized, captured, client, device, before) = live_music_path();
        client
            .set_scene_by_name_with_music_settings(
                &device,
                "Music: Rhythm",
                MusicModeSettings {
                    sensitivity: 42,
                    rgb: None,
                },
            )
            .await
            .expect("control_device succeeds against the capture server");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one request should be sent");
        let cap = &sent[before]["payload"]["capability"];
        assert_eq!(cap["instance"], "musicMode");
        assert_eq!(cap["type"], "devices.capabilities.music_setting");
        assert_eq!(
            cap["value"]["sensitivity"], 42,
            "the stored preference must reach the wire, not the old hardcoded 100"
        );
        assert_eq!(cap["value"]["autoColor"], 1);
        assert!(!cap["value"]["musicMode"].is_null());
    }

    #[tokio::test]
    async fn music_effect_clamps_over_range_sensitivity_on_the_wire() {
        let (_serialized, captured, client, device, before) = live_music_path();
        client
            .set_scene_by_name_with_music_settings(
                &device,
                "Music: Rhythm",
                MusicModeSettings {
                    sensitivity: 250,
                    rgb: None,
                },
            )
            .await
            .expect("control_device succeeds");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            sent[before]["payload"]["capability"]["value"]["sensitivity"], 100,
            "out-of-range input must be clamped before it leaves the process"
        );
    }

    #[tokio::test]
    async fn plain_set_scene_by_name_still_sends_the_historical_default() {
        let (_serialized, captured, client, device, before) = live_music_path();
        client
            .set_scene_by_name(&device, "Music: Rhythm")
            .await
            .expect("control_device succeeds");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            sent[before]["payload"]["capability"]["value"]["sensitivity"], 100,
            "the CLI path must be byte-identical to the pre-preference behaviour"
        );
    }

    #[tokio::test]
    async fn empty_scene_never_reaches_the_wire() {
        let (_serialized, captured, client, device, before) = live_music_path();
        let err = client
            .set_scene_by_name_with_music_settings(
                &device,
                "",
                MusicModeSettings {
                    sensitivity: 50,
                    rgb: None,
                },
            )
            .await
            .expect_err("an empty scene must be refused");
        assert!(format!("{err:#}").contains("no-scene"));
        assert_eq!(
            captured.lock().unwrap_or_else(|e| e.into_inner()).len(),
            before,
            "a refused scene must send nothing"
        );
    }
}
