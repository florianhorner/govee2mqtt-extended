use crate::cache::{cache_get, cache_get_inner, CacheComputeResult, CacheGetOptions, NoCacheError};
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
use std::collections::{HashMap, HashSet};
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
        Ok(self.get_device_list().await?.into_devices())
    }

    /// The device list with the time Govee sent it. A cached or stale copy
    /// keeps the time of the fetch that produced it.
    pub async fn get_device_list(&self) -> anyhow::Result<DeviceListFetch> {
        self.device_list_through(&crate::cache::CACHE.load()).await
    }

    /// The list Govee sends now, and during an outage the newest saved one:
    /// the last fully readable list, one an earlier version cached, or one
    /// in which some control or entry could not be read.
    async fn device_list_through(
        &self,
        cache: &sqlite_cache::Cache,
    ) -> anyhow::Result<DeviceListFetch> {
        let mut partial = None;
        let fetched = self.fetch_device_list(cache, &mut partial).await;
        if let Some(list) = partial {
            return Ok(list);
        }
        newest_saved_list(or_legacy_device_list(fetched, cache), cache)
    }

    /// Only a fully readable list is returned through, and written under,
    /// the cache key that earlier versions also read. A list with an
    /// unreadable control or entry is handed back in `partial` instead, and
    /// leaves the last fully readable copy in place.
    async fn fetch_device_list(
        &self,
        cache: &sqlite_cache::Cache,
        partial: &mut Option<DeviceListFetch>,
    ) -> anyhow::Result<DeviceListFetch> {
        cache_get_inner(
            cache,
            CacheGetOptions {
                topic: "http-api",
                key: "device-list-fetch",
                soft_ttl: DEVICE_LIST_SOFT_TTL,
                hard_ttl: ONE_WEEK,
                negative_ttl: Duration::from_secs(60),
                allow_stale: true,
            },
            async {
                // A partly readable list keeps the same refresh interval as a
                // fully readable one.
                if let Some(list) = saved_partial_list(cache, true) {
                    *partial = Some(list);
                    return Err(NoCacheError(anyhow::anyhow!(PARTIAL_LIST_MARKER)).into());
                }
                let url = self.endpoint("/router/api/v1/user/devices");
                let body: JsonValue = self.get_request_with_json_response(url).await?;
                let fetched_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis() as u64;
                let list = read_device_list(&body, earlier_devices(cache), fetched_at_ms)?;
                if list.is_fully_readable() {
                    forget_partial_list(cache);
                    return Ok(CacheComputeResult::Value(list));
                }
                save_partial_list(cache, &list);
                *partial = Some(list);
                Err(NoCacheError(anyhow::anyhow!(PARTIAL_LIST_MARKER)).into())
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

        let has_data = !resp.payload.capabilities.is_empty();
        check_reply(resp.code, &resp.message, has_data)?;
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

                Ok(CacheComputeResult::Value(resp.into_capabilities()?))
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

                Ok(CacheComputeResult::Value(resp.into_capabilities()?))
            },
        )
        .await
    }

    /// The scenes Govee lists for a device, and whether that is all of them:
    /// `false` while the DIY scenes are missing because their request failed.
    pub async fn get_scene_caps(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<(Vec<DeviceCapability>, bool)> {
        let mut result = vec![];

        let scene_caps = self.get_device_scenes(device).await?;
        // Govee lists scenes for a group whose DIY request it refuses, so a
        // failed DIY list must not take the other scenes with it.
        let (diy_caps, diy_error) = match self.get_device_diy_scenes(device).await {
            Ok(caps) => (caps, None),
            Err(err) => (vec![], Some(err)),
        };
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

        let complete = diy_error.is_none();
        if let Some(err) = diy_error {
            if !lists_a_scene(&result) {
                return Err(err);
            }
            log::warn!(
                "Listing the scenes of {sku} {id} without its DIY scenes: {err:#}",
                sku = device.sku,
                id = device.device
            );
        }

        Ok((result, complete))
    }

    pub async fn list_scene_names(&self, device: &HttpDeviceInfo) -> anyhow::Result<Vec<String>> {
        Ok(self.scene_names(device).await?.0)
    }

    /// As [`Self::list_scene_names`], and whether that is all of them, as
    /// [`Self::get_scene_caps`] reports it.
    pub async fn scene_names(
        &self,
        device: &HttpDeviceInfo,
    ) -> anyhow::Result<(Vec<String>, bool)> {
        let mut result = vec![];

        let (caps, complete) = self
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

        Ok((sort_and_dedup_scenes(result), complete))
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

        let (caps, _) = self.get_scene_caps(device).await?;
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

/// Govee has sent replies without a `code` and with `msg: null` whose data was
/// complete. A reply that lacks either counts only when it brings data: an empty
/// one is no statement that there is nothing, and must not replace what an
/// earlier reply said.
fn check_reply(code: Option<u32>, message: &Option<String>, has_data: bool) -> anyhow::Result<()> {
    match (code, message) {
        (Some(200), Some(_)) => Ok(()),
        (None | Some(200), _) if has_data => Ok(()),
        (None | Some(200), _) => anyhow::bail!("Govee's reply is incomplete and has no data"),
        (Some(code), _) => anyhow::bail!("Govee's reply has code {code}"),
    }
}

fn lists_a_scene(caps: &[DeviceCapability]) -> bool {
    caps.iter().any(|cap| {
        matches!(&cap.parameters, Some(DeviceParameters::Enum { options })
            if options.iter().any(|option| !option.name.is_empty()))
    })
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDeviceScenesResponse {
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub code: Option<u32>,
    #[serde(rename = "msg")]
    pub message: Option<String>,
    pub payload: GetDeviceScenesResponsePayload,
}

impl GetDeviceScenesResponse {
    fn into_capabilities(self) -> anyhow::Result<Vec<DeviceCapability>> {
        let capabilities = self.payload.capabilities;
        check_reply(self.code, &self.message, lists_a_scene(&capabilities))?;
        Ok(capabilities)
    }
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
    pub code: Option<u32>,
    #[serde(rename = "msg")]
    pub message: Option<String>,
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
    /// Devices whose entry in this list could not be read, as an earlier list
    /// described them.
    #[serde(default)]
    pub unreadable: Vec<HttpDeviceInfo>,
    /// Entries Govee sent that could not be read and for which there is no
    /// earlier description. Their absence says nothing about whether the
    /// devices exist.
    #[serde(skip)]
    pub skipped_rows: usize,
    /// The list was saved earlier, only partly readable, and is served
    /// because Govee's API gave no usable answer now.
    #[serde(skip)]
    pub saved_fallback: bool,
}

impl DeviceListFetch {
    fn into_devices(self) -> Vec<HttpDeviceInfo> {
        self.devices.into_iter().chain(self.unreadable).collect()
    }

    fn is_fully_readable(&self) -> bool {
        self.unreadable.is_empty()
            && self.skipped_rows == 0
            && self
                .devices
                .iter()
                .all(|info| info.unreadable_capabilities().is_empty())
    }
}

/// Descriptions to fall back on for a device whose entry or control cannot be
/// read, from the saved lists, newest first. The partly readable one can be
/// the older of the two after a version that does not know it has run.
fn earlier_devices(cache: &sqlite_cache::Cache) -> Vec<HttpDeviceInfo> {
    let mut lists: Vec<DeviceListFetch> = saved_partial_list(cache, false)
        .into_iter()
        .chain(
            crate::cache::read_cached_value(cache, "http-api", "device-list-fetch")
                .or_else(|| legacy_device_list(cache)),
        )
        .collect();
    lists.sort_by_key(|list| std::cmp::Reverse(list.fetched_at_ms));
    lists
        .into_iter()
        .flat_map(DeviceListFetch::into_devices)
        .collect()
}

pub(crate) const DEVICE_LIST_SOFT_TTL: Duration = Duration::from_secs(900);
const PARTIAL_LIST_MARKER: &str = "the device list has entries this version cannot read";

/// A device list in which some control or entry could not be read is saved
/// here, apart from the fully readable list. Versions that do not know this
/// entry never read it, so none can mistake it for a complete list.
const PARTIAL_LIST_KEY: &str = "device-list-partly-readable-v1";
const PARTIAL_LIST_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct SavedPartialList {
    version: u32,
    fetched_at_ms: u64,
    devices: Vec<SavedPartialDevice>,
    /// Devices whose entry could not be read, as an earlier list described
    /// them.
    unreadable: Vec<SavedPartialDevice>,
}

#[derive(Serialize, Deserialize)]
struct SavedPartialDevice {
    /// The device with the controls that could be read.
    info: HttpDeviceInfo,
    /// Place in the control list and type, or `unknown`, of each control
    /// that could not be read.
    unreadable_controls: Vec<(usize, String)>,
    /// Whether `info` holds the controls of an earlier description in place
    /// of the ones that could not be read.
    stood_in: bool,
}

impl SavedPartialDevice {
    fn new(info: &HttpDeviceInfo) -> Self {
        let mut readable = info.clone();
        readable.capabilities.retain(|cap| !cap.is_unreadable());
        Self {
            info: readable,
            unreadable_controls: info
                .capabilities
                .iter()
                .enumerate()
                .filter_map(|(at, cap)| {
                    Some((at, unreadable_category_label(&cap.unreadable_category()?)))
                })
                .collect(),
            stood_in: !info.lacks_unreadable_controls(),
        }
    }

    /// A control that was unreadable stays marked, in its place, across a
    /// restart, so the restored device equals the one that was saved.
    fn restore(self) -> HttpDeviceInfo {
        let mut info = self.info;
        info.capabilities.retain(|cap| !cap.is_unreadable());
        for (at, label) in &self.unreadable_controls {
            let kind = label.parse::<DeviceCapabilityKind>().ok();
            info.capabilities.insert(
                (*at).min(info.capabilities.len()),
                DeviceCapability::unreadable(kind.as_ref()),
            );
        }
        if self.stood_in {
            info.mark_stood_in();
        }
        info
    }
}

fn save_partial_list(cache: &sqlite_cache::Cache, list: &DeviceListFetch) {
    let saved = SavedPartialList {
        version: PARTIAL_LIST_VERSION,
        fetched_at_ms: list.fetched_at_ms,
        devices: list.devices.iter().map(SavedPartialDevice::new).collect(),
        unreadable: list
            .unreadable
            .iter()
            .map(SavedPartialDevice::new)
            .collect(),
    };
    let written = serde_json::to_vec(&saved)
        .map_err(anyhow::Error::from)
        .and_then(|data| {
            Ok(cache
                .topic("http-api")?
                .set(PARTIAL_LIST_KEY, &data, ONE_WEEK)?)
        });
    if let Err(err) = written {
        log::warn!("Could not save the device list for use during an outage: {err:#}");
    }
}

fn forget_partial_list(cache: &sqlite_cache::Cache) {
    if let Ok(topic) = cache.topic("http-api") {
        let _ = topic.delete(PARTIAL_LIST_KEY);
    }
}

/// Read the saved partly readable list. With `fresh_only`, only one fetched
/// within the refresh interval, which is then still the current list.
fn saved_partial_list(cache: &sqlite_cache::Cache, fresh_only: bool) -> Option<DeviceListFetch> {
    let value = cache.topic("http-api").ok()?.get(PARTIAL_LIST_KEY).ok()??;
    let saved: SavedPartialList = serde_json::from_slice(&value.data).ok()?;
    if saved.version != PARTIAL_LIST_VERSION {
        return None;
    }
    if fresh_only {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        let age_ms = now_ms.checked_sub(saved.fetched_at_ms)?;
        if age_ms >= DEVICE_LIST_SOFT_TTL.as_millis() as u64 {
            return None;
        }
    }
    let restore = |devices: Vec<SavedPartialDevice>| {
        devices
            .into_iter()
            .map(SavedPartialDevice::restore)
            .collect()
    };
    Some(DeviceListFetch {
        fetched_at_ms: saved.fetched_at_ms,
        devices: restore(saved.devices),
        unreadable: restore(saved.unreadable),
        skipped_rows: 0,
        saved_fallback: false,
    })
}

/// When Govee cannot supply the list, serve the saved partly readable one if
/// it is newer than the fully readable copy, or the only one. It carries no
/// fetch time, so discovery treats it like a list an earlier version cached:
/// it neither starts nor confirms the removal of anything.
fn newest_saved_list(
    fetched: anyhow::Result<DeviceListFetch>,
    cache: &sqlite_cache::Cache,
) -> anyhow::Result<DeviceListFetch> {
    let newer = saved_partial_list(cache, false).filter(|saved| {
        fetched
            .as_ref()
            .map_or(true, |list| list.fetched_at_ms < saved.fetched_at_ms)
    });
    let Some(mut list) = newer else {
        return fetched;
    };
    log::warn!(
        "Govee's device list is unavailable. Using the saved list, which could be \
         read only in part; nothing is removed on its account."
    );
    list.fetched_at_ms = LEGACY_DEVICE_LIST_FETCHED_AT_MS;
    list.saved_fallback = true;
    Ok(list)
}

/// What kept the device list from being fetched, for the message shown
/// when the bridge has to stop over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceListFailure {
    /// Govee refused the API key.
    KeyRejected(u16),
    /// Govee answered, in a form this version cannot use.
    Unreadable,
    /// No usable answer: an outage, a network fault, a rate limit.
    Unavailable,
    /// A request failed moments ago and was not repeated. The cache does
    /// not keep the reason.
    FailedMomentsAgo,
}

impl DeviceListFailure {
    pub fn of(err: &anyhow::Error) -> Self {
        if crate::cache::is_cached_failure(err) {
            return Self::FailedMomentsAgo;
        }
        for cause in err.chain() {
            if cause.downcast_ref::<DeviceListUnreadable>().is_some() {
                return Self::Unreadable;
            }
            let status = cause
                .downcast_ref::<HttpStatusFailure>()
                .map(HttpStatusFailure::status)
                .or_else(|| {
                    cause
                        .downcast_ref::<HttpRequestFailed>()
                        .map(HttpRequestFailed::status)
                });
            if let Some(status) = status {
                return match status.as_u16() {
                    code @ (401 | 403) => Self::KeyRejected(code),
                    _ => Self::Unavailable,
                };
            }
        }
        Self::Unavailable
    }
}

/// Why a device list answer could not be used at all.
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceListUnreadable {
    #[error("Govee's device list answer has an unexpected shape")]
    Envelope,
    #[error("none of the {0} devices in Govee's device list could be read")]
    EveryRow(usize),
}

/// A model name is logged only when it looks like one.
fn loggable_sku(sku: &str) -> &str {
    let plain = !sku.is_empty()
        && sku.len() <= 16
        && sku
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if plain {
        sku
    } else {
        "unknown model"
    }
}

fn unreadable_category_label(kind: &Option<DeviceCapabilityKind>) -> String {
    match kind {
        Some(DeviceCapabilityKind::Other(_)) | None => "unknown".to_string(),
        Some(kind) => kind.to_string(),
    }
}

/// Read Govee's device list one entry and one control at a time, so one this
/// version cannot read costs that entry or control and nothing else.
///
/// A control that cannot be read is kept as a marker: the device has it, this
/// version cannot offer it as sent. The controls an earlier list gave the
/// device, and this one does not readably give it, stand in. An entry without
/// a readable model, id, name, type or control list cannot be used at all: the
/// device keeps its earlier description, and without one it is skipped.
/// Nothing is guessed.
fn read_device_list(
    body: &JsonValue,
    earlier: Vec<HttpDeviceInfo>,
    fetched_at_ms: u64,
) -> anyhow::Result<DeviceListFetch> {
    let reply = GetDevicesResponse::<JsonValue>::deserialize(body)
        .map_err(|_| DeviceListUnreadable::Envelope)?;
    check_reply(reply.code, &reply.message, !reply.data.is_empty()).map_err(|err| {
        anyhow::Error::from(DeviceListUnreadable::Envelope).context(format!("{err:#}"))
    })?;

    let entries = reply.data;
    let mut all_as_expected = true;
    let mut read: Vec<anyhow::Result<HttpDeviceInfo>> = entries
        .iter()
        .map(|entry| {
            from_json(entry.to_string())
                .and_then(|info: HttpDeviceInfo| {
                    anyhow::ensure!(
                        !info.sku.trim().is_empty() && !info.device.trim().is_empty(),
                        "the entry has no model or no id"
                    );
                    Ok(info)
                })
                .or_else(|err| {
                    all_as_expected = false;
                    parse_device_row(entry).ok_or(err)
                })
        })
        .collect();
    if !all_as_expected {
        // An odd entry gives way to a readable one with the same id. Two odd
        // ones that differ contradict each other, so neither can be trusted.
        let mut claims: HashMap<String, HashSet<String>> = HashMap::new();
        for info in read.iter().flatten() {
            claims
                .entry(info.device.clone())
                .or_default()
                .insert(serde_json::to_string(info)?);
        }
        for row in &mut read {
            if matches!(row, Ok(info) if claims[&info.device].len() > 1
                && info.lacks_unreadable_controls())
            {
                *row = Err(anyhow::anyhow!("another entry has the same id"));
            }
        }
    }

    let mut list = DeviceListFetch {
        fetched_at_ms,
        devices: read.iter().flatten().cloned().collect(),
        unreadable: vec![],
        skipped_rows: 0,
        saved_fallback: false,
    };
    anyhow::ensure!(
        !list.devices.is_empty() || entries.is_empty(),
        DeviceListUnreadable::EveryRow(entries.len())
    );
    for (entry, err) in entries
        .iter()
        .zip(&read)
        .filter_map(|(entry, row)| Some((entry, row.as_ref().err()?)))
    {
        let text = |field: &str| entry[field].as_str().unwrap_or("unknown").to_string();
        let has_id = |info: &&HttpDeviceInfo| entry["device"] == info.device;
        let known = earlier
            .iter()
            .find(has_id)
            .filter(|_| !list.devices.iter().any(|info| has_id(&info)));
        log::warn!(
            "Cannot read {name} ({id} {sku}) in Govee's device list, {action}: {err:#}",
            name = text("deviceName"),
            id = text("device"),
            sku = text("sku"),
            action = match known {
                Some(_) => "keeping its earlier description",
                None => "skipping this entry",
            }
        );
        match known {
            None => list.skipped_rows += 1,
            Some(info)
                if !list
                    .unreadable
                    .iter()
                    .any(|seen| seen.device == info.device) =>
            {
                list.unreadable.push(info.clone());
            }
            Some(_) => {}
        }
    }

    for info in &mut list.devices {
        for known in &earlier {
            if info.lacks_unreadable_controls() {
                info.stand_in_from(known);
            }
        }
    }

    let mut warned = std::collections::BTreeSet::new();
    for info in &list.devices {
        for kind in info.unreadable_capabilities() {
            let label = unreadable_category_label(&kind);
            if warned.insert((loggable_sku(&info.sku), label.clone())) {
                log::warn!(
                    "Govee lists a control this version cannot read: model {}, control \
                     type {label}. An earlier description of the control is used if there \
                     is one; the device's other controls and all other devices keep \
                     working. This will not clear up by waiting: please report the model.",
                    loggable_sku(&info.sku)
                );
            }
        }
    }
    Ok(list)
}

fn parse_device_row(row: &JsonValue) -> Option<HttpDeviceInfo> {
    let row = row.as_object()?;
    let text = |name: &str| row.get(name).and_then(JsonValue::as_str);
    let sku = text("sku").filter(|sku| !sku.trim().is_empty())?;
    let device = text("device").filter(|device| !device.trim().is_empty())?;
    let device_name = text("deviceName")?;
    let device_type = DeviceType::deserialize(row.get("type")?).ok()?;
    let capabilities = row
        .get("capabilities")?
        .as_array()?
        .iter()
        .map(|cap| {
            DeviceCapability::deserialize(cap).unwrap_or_else(|_| {
                let kind = cap
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .and_then(|kind| kind.parse::<DeviceCapabilityKind>().ok());
                DeviceCapability::unreadable(kind.as_ref())
            })
        })
        .collect();
    Some(HttpDeviceInfo {
        sku: sku.to_string(),
        device: device.to_string(),
        device_name: device_name.to_string(),
        device_type,
        capabilities,
    })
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
        unreadable: vec![],
        skipped_rows: 0,
        saved_fallback: false,
    })
}

#[derive(Deserialize, Serialize, Debug)]
#[cfg_attr(debug_assertions, serde(deny_unknown_fields))]
struct GetDevicesResponse<D = HttpDeviceInfo> {
    pub code: Option<u32>,
    pub message: Option<String>,
    pub data: Vec<D>,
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
    /// Control type of each control Govee listed that this version could
    /// not read; `None` where even the type was unreadable.
    pub fn unreadable_capabilities(&self) -> Vec<Option<DeviceCapabilityKind>> {
        self.capabilities
            .iter()
            .filter_map(DeviceCapability::unreadable_category)
            .collect()
    }

    /// Whether a control could not be read and no earlier description of the
    /// device stands in for it.
    pub fn lacks_unreadable_controls(&self) -> bool {
        self.capabilities
            .iter()
            .any(|cap| cap.is_unreadable() && !cap.is_stood_in())
    }

    fn mark_stood_in(&mut self) {
        for cap in &mut self.capabilities {
            if cap.is_unreadable() {
                cap.kind = DeviceCapabilityKind::Other(STOOD_IN_CAPABILITY_KIND.to_string());
            }
        }
    }

    /// Where this device has a control that could not be read, let an earlier
    /// description of the same device supply every control this one does not
    /// readably list. The markers stay, so none of this counts as a full
    /// description: it never proves that a control is gone.
    pub fn stand_in_from(&mut self, earlier: &HttpDeviceInfo) {
        if !self
            .capabilities
            .iter()
            .any(DeviceCapability::is_unreadable)
            || earlier.lacks_unreadable_controls()
            || (&earlier.device, &earlier.sku) != (&self.device, &self.sku)
        {
            return;
        }
        let missing: Vec<_> = earlier
            .capabilities
            .iter()
            .filter(|cap| {
                !cap.is_unreadable() && self.capability_by_instance(&cap.instance).is_none()
            })
            .cloned()
            .collect();
        self.mark_stood_in();
        self.capabilities.extend(missing);
    }

    pub fn capability_by_instance(&self, instance: &str) -> Option<&DeviceCapability> {
        self.capabilities
            .iter()
            .find(|c| !c.is_unreadable() && c.instance.eq_ignore_ascii_case(instance))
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

/// Kind of the marker that stands in for a control Govee listed and this
/// version could not read. Its instance holds the control type, never a real
/// instance name, so no lookup by instance or by kind mistakes it for a
/// control.
const UNREADABLE_CAPABILITY_KIND: &str = "gv2mqtt.unreadable_capability";
/// The same marker on a device whose earlier description supplies the
/// controls this version could not read now.
const STOOD_IN_CAPABILITY_KIND: &str = "gv2mqtt.stood_in_capability";

impl DeviceCapability {
    pub(crate) fn unreadable(kind: Option<&DeviceCapabilityKind>) -> Self {
        Self {
            kind: DeviceCapabilityKind::Other(UNREADABLE_CAPABILITY_KIND.to_string()),
            instance: unreadable_category_label(&kind.cloned()),
            parameters: None,
            alarm_type: None,
            event_state: None,
        }
    }

    pub fn is_unreadable(&self) -> bool {
        matches!(&self.kind, DeviceCapabilityKind::Other(kind)
            if kind == UNREADABLE_CAPABILITY_KIND || kind == STOOD_IN_CAPABILITY_KIND)
    }

    fn is_stood_in(&self) -> bool {
        matches!(&self.kind, DeviceCapabilityKind::Other(kind) if kind == STOOD_IN_CAPABILITY_KIND)
    }

    /// For the marker of an unreadable control: its control type, if that
    /// much could be read.
    pub fn unreadable_category(&self) -> Option<Option<DeviceCapabilityKind>> {
        self.is_unreadable().then(|| {
            self.instance
                .parse::<DeviceCapabilityKind>()
                .ok()
                .filter(|kind| !matches!(kind, DeviceCapabilityKind::Other(_)))
        })
    }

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
    HttpStatusFailure {
        status,
        message: http_status_failure_message_with_policy(url, status, body, allow_sensitive),
    }
    .into()
}

/// A response whose HTTP status was not a success. Reads exactly as the
/// message it carries; the status lets a caller tell a rejected key from an
/// outage without parsing that message.
#[derive(Error, Debug)]
#[error("{message}")]
pub struct HttpStatusFailure {
    status: reqwest::StatusCode,
    message: String,
}

impl HttpStatusFailure {
    pub(crate) fn new(status: reqwest::StatusCode, message: String) -> Self {
        Self { status, message }
    }

    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }
}

#[derive(Error, Debug)]
#[error("Failed with status {status} {}: {content}", .status.canonical_reason().unwrap_or(""))]
pub struct HttpRequestFailed {
    status: reqwest::StatusCode,
    content: String,
}

impl HttpRequestFailed {
    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }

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
            unreadable: vec![],
            skipped_rows: 0,
            saved_fallback: false,
        };
        assert_eq!(
            or_legacy_device_list(Ok(fresh), &cache)
                .unwrap()
                .fetched_at_ms,
            5,
            "a successful fetch wins over the earlier list"
        );
    }

    const UNREADABLE_CONTROL_LIST: &str =
        include_str!("../test-data/list_devices_unreadable_control_synthetic.json");
    const NEIGHBOUR_ID: &str = "AA:BB:CC:DD:EE:FF:00:11";
    const AFFECTED_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";

    /// Reads a list with no earlier description of any device.
    fn parse_list(body: &JsonValue) -> anyhow::Result<DeviceListFetch> {
        read_device_list(body, vec![], 1)
    }

    fn unreadable_controls(list: &DeviceListFetch) -> usize {
        list.devices
            .iter()
            .map(|info| info.unreadable_capabilities().len())
            .sum()
    }

    fn unreadable_control_list() -> JsonValue {
        serde_json::from_str(UNREADABLE_CONTROL_LIST).unwrap()
    }

    /// The synthetic list as the bridge reads it: an untouched neighbour
    /// and a device with one unreadable control. `control_type` replaces
    /// the type Govee gives that control.
    pub(crate) fn devices_with_an_unreadable_control(
        control_type: Option<&str>,
    ) -> (HttpDeviceInfo, HttpDeviceInfo) {
        let mut list = unreadable_control_list();
        if let Some(control_type) = control_type {
            list["data"][1]["capabilities"][9]["type"] = json!(control_type);
        }
        let devices = parse_list(&list).unwrap().devices;
        (
            device(&devices, NEIGHBOUR_ID).clone(),
            device(&devices, AFFECTED_ID).clone(),
        )
    }

    fn device<'a>(devices: &'a [HttpDeviceInfo], id: &str) -> &'a HttpDeviceInfo {
        devices
            .iter()
            .find(|info| info.device == id)
            .unwrap_or_else(|| panic!("device {id} is listed"))
    }

    type ListReply = std::sync::Arc<std::sync::Mutex<(u16, String)>>;

    /// A loopback stand-in for Govee's device list endpoint. The reply can
    /// be swapped between requests; the counter says how many were made.
    async fn device_list_server(
        status: u16,
        body: &str,
    ) -> (
        GoveeApiClient,
        ListReply,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reply: ListReply =
            std::sync::Arc::new(std::sync::Mutex::new((status, body.to_string())));
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let (served, received) = (reply.clone(), requests.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                received.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let (status, body) = served.lock().unwrap().clone();
                let head = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            }
        });
        (GoveeApiClient::new_for_test("key", url), reply, requests)
    }

    fn set_reply(reply: &ListReply, status: u16, body: &str) {
        *reply.lock().unwrap() = (status, body.to_string());
    }

    /// What a version without the marked entry reads from the cache: the
    /// current key and the key of earlier versions, nothing else.
    fn list_an_earlier_version_reads(cache: &sqlite_cache::Cache) -> Option<usize> {
        crate::cache::read_cached_value::<DeviceListFetch>(cache, "http-api", "device-list-fetch")
            .map(|list| list.devices.len())
            .or_else(|| legacy_device_list(cache).map(|list| list.devices.len()))
    }

    fn age_saved_list_past_its_refresh_interval(cache: &sqlite_cache::Cache) {
        let topic = cache.topic("http-api").unwrap();
        let entry = topic.get(PARTIAL_LIST_KEY).unwrap().unwrap();
        let mut saved: SavedPartialList = serde_json::from_slice(&entry.data).unwrap();
        saved.fetched_at_ms -= DEVICE_LIST_SOFT_TTL.as_millis() as u64 + 1;
        topic
            .set(
                PARTIAL_LIST_KEY,
                &serde_json::to_vec(&saved).unwrap(),
                ONE_WEEK,
            )
            .unwrap();
    }

    fn make_fully_readable_list_an_hour_old(cache: &sqlite_cache::Cache) {
        let topic = cache.topic("http-api").unwrap();
        let saved = topic.get("device-list-fetch").unwrap().unwrap().data;
        let mut saved: JsonValue = serde_json::from_slice(&saved).unwrap();
        let fetched_at_ms = saved["result"]["Ok"]["fetched_at_ms"].as_u64().unwrap();
        saved["result"]["Ok"]["fetched_at_ms"] = json!(fetched_at_ms - 3_600_000);
        saved["expires"] = json!("2026-01-01T00:00:00Z");
        topic
            .set("device-list-fetch", saved.to_string().as_bytes(), ONE_WEEK)
            .unwrap();
    }

    #[test]
    fn one_unreadable_control_costs_that_control_and_nothing_else() {
        let parsed = parse_list(&unreadable_control_list()).unwrap();
        assert_eq!(parsed.skipped_rows, 0);
        assert_eq!(unreadable_controls(&parsed), 1);
        assert!(!parsed.is_fully_readable());
        assert_eq!(parsed.devices.len(), 2);

        let neighbour = device(&parsed.devices, NEIGHBOUR_ID);
        assert_eq!(neighbour.device_name, "Fixture neighbour");
        assert!(neighbour.unreadable_capabilities().is_empty());
        assert_eq!(neighbour.capabilities.len(), 5);

        let affected = device(&parsed.devices, AFFECTED_ID);
        assert_eq!(affected.sku, "H9999");
        assert_eq!(affected.device_name, "Fixture backlight");
        assert_eq!(affected.device_type, DeviceType::Light);
        assert_eq!(
            affected.unreadable_capabilities(),
            vec![Some(DeviceCapabilityKind::Toggle)],
            "the control is marked with its type, not dropped"
        );
        // The nine controls around it are read as before.
        for instance in ["powerSwitch", "gradientToggle", "brightness", "musicMode"] {
            assert!(
                affected.capability_by_instance(instance).is_some(),
                "{instance}"
            );
        }
        assert!(affected.supports_rgb());
        assert_eq!(affected.get_color_temperature_range(), Some((2000, 9000)));
        // Nothing of the unreadable control is offered under its own name,
        // and its marker cannot be looked up as if it were a control.
        assert!(affected.capability_by_instance("fixtureToggle").is_none());
        assert!(affected
            .capability_by_instance("devices.capabilities.toggle")
            .is_none());
        assert_eq!(
            affected
                .capabilities
                .iter()
                .filter(|cap| cap.kind == DeviceCapabilityKind::Toggle)
                .count(),
            1,
            "only the readable toggle counts as a toggle"
        );
    }

    #[test]
    fn a_fully_readable_list_parses_exactly_as_before() {
        for source in [
            LIST_DEVICES_EXAMPLE,
            LIST_DEVICES_EXAMPLE2,
            include_str!("../test-data/list_devices_issue4.json"),
        ] {
            let typed: GetDevicesResponse = from_json(source).unwrap();
            let parsed = parse_list(&serde_json::from_str(source).unwrap()).unwrap();
            assert_eq!(parsed.skipped_rows, 0);
            assert_eq!(unreadable_controls(&parsed), 0);
            assert!(parsed.is_fully_readable());
            assert_eq!(
                serde_json::to_value(&parsed.devices).unwrap(),
                serde_json::to_value(&typed.data).unwrap()
            );
        }
    }

    #[test]
    fn a_control_with_an_unreadable_type_is_marked_unknown() {
        let mut list = unreadable_control_list();
        list["data"][1]["capabilities"][9]["type"] = json!({"vendor": "free text"});
        let parsed = parse_list(&list).unwrap();
        let affected = device(&parsed.devices, AFFECTED_ID);
        assert_eq!(affected.unreadable_capabilities(), vec![None]);
        let marker = affected
            .capabilities
            .iter()
            .find(|cap| cap.is_unreadable())
            .unwrap();
        assert_eq!(
            marker.instance, "unknown",
            "no vendor text is carried along"
        );
    }

    #[test]
    fn a_row_that_cannot_be_identified_is_skipped_and_nothing_is_guessed() {
        for (field, value) in [
            ("device", JsonValue::Null),
            ("device", json!("")),
            ("device", json!(17)),
            ("sku", JsonValue::Null),
            ("sku", json!(["H9999"])),
            ("deviceName", json!({"en": "Backlight"})),
            ("deviceName", JsonValue::Null),
            ("type", json!(3)),
            ("type", JsonValue::Null),
            ("capabilities", json!("none")),
        ] {
            let mut list = unreadable_control_list();
            list["data"][1][field] = value.clone();
            let parsed = parse_list(&list).unwrap();
            assert_eq!(parsed.skipped_rows, 1, "{field}={value}");
            assert_eq!(parsed.devices.len(), 1, "{field}={value}");
            assert_eq!(parsed.devices[0].device, NEIGHBOUR_ID);
        }

        for field in ["capabilities", "deviceName", "type"] {
            let mut list = unreadable_control_list();
            list["data"][1].as_object_mut().unwrap().remove(field);
            assert_eq!(parse_list(&list).unwrap().skipped_rows, 1, "{field}");
        }

        // Every field has the expected type here, but one is blank.
        for field in ["device", "sku"] {
            let mut blank = device_entry("lamp");
            blank[field] = json!(" ");
            let list = parse_list(&device_list_reply(&[blank, device_entry("fan")])).unwrap();
            assert_eq!(list.skipped_rows, 1, "{field}");
            assert_eq!(ids(&list.devices), vec!["fan"], "{field}");
        }
    }

    #[test]
    fn an_odd_entry_gives_way_to_a_readable_one_with_its_id() {
        let mut list = unreadable_control_list();
        list["data"][0]["device"] = json!(AFFECTED_ID);
        let parsed = parse_list(&list).unwrap();
        assert_eq!(parsed.skipped_rows, 1);
        assert_eq!(ids(&parsed.devices), vec![AFFECTED_ID]);
        assert_eq!(parsed.devices[0].device_name, "Fixture neighbour");

        // Two odd entries that differ: neither is trusted.
        let mut list = unreadable_control_list();
        let mut other = list["data"][1].clone();
        other["deviceName"] = json!("Another name");
        list["data"].as_array_mut().unwrap().push(other);
        let parsed = parse_list(&list).unwrap();
        assert_eq!(parsed.skipped_rows, 2);
        assert_eq!(ids(&parsed.devices), vec![NEIGHBOUR_ID]);
    }

    #[test]
    fn a_list_with_no_readable_device_is_a_failure_and_an_empty_list_is_not() {
        let mut list = unreadable_control_list();
        for row in list["data"].as_array_mut().unwrap() {
            row["device"] = JsonValue::Null;
        }
        let err = parse_list(&list).err().expect("no device is readable");
        assert_eq!(
            err.downcast_ref::<DeviceListUnreadable>(),
            Some(&DeviceListUnreadable::EveryRow(2))
        );
        assert_eq!(DeviceListFailure::of(&err), DeviceListFailure::Unreadable);
        assert!(
            !format!("{err:#}").contains("Fixture"),
            "the reason names no device"
        );

        let empty = parse_list(&json!({"code": 200, "message": "success", "data": []}))
            .expect("an account without devices is a valid answer");
        assert!(empty.devices.is_empty());
        assert_eq!(empty.skipped_rows, 0);
    }

    #[test]
    fn an_answer_without_a_success_code_or_a_device_array_is_no_list() {
        for body in [
            json!({"code": 500, "message": "busy", "data": []}),
            json!({"code": 0, "message": "success", "data": unreadable_control_list()["data"]}),
            json!({"message": "success", "data": []}),
            json!({"code": 200, "message": null, "data": []}),
            json!({"code": 200, "message": "success", "data": {"sku": "H9999"}}),
            json!({"code": 200, "message": "success"}),
            json!(["H9999"]),
        ] {
            let err = parse_list(&body)
                .err()
                .unwrap_or_else(|| panic!("{body} is not a device list"));
            assert_eq!(
                err.downcast_ref::<DeviceListUnreadable>(),
                Some(&DeviceListUnreadable::Envelope),
                "{body}"
            );
        }
    }

    #[test]
    fn a_model_name_is_logged_only_when_it_looks_like_one() {
        assert_eq!(loggable_sku("H66A1"), "H66A1");
        for text in [
            "",
            "H66A1 in the living room",
            "<script>",
            "H66A1\nINFO forged",
        ] {
            assert_eq!(loggable_sku(text), "unknown model", "{text:?}");
        }
        assert_eq!(
            unreadable_category_label(&Some(DeviceCapabilityKind::Other(
                "vendor free text".to_string()
            ))),
            "unknown"
        );
    }

    #[tokio::test]
    async fn a_list_with_an_unreadable_control_is_used_and_saved_apart() {
        let cache = fresh_cache();
        let (client, reply, requests) = device_list_server(200, UNREADABLE_CONTROL_LIST).await;

        let live = client.device_list_through(&cache).await.unwrap();
        assert!(!live.saved_fallback);
        assert!(live.fetched_at_ms > 0);
        assert_eq!(live.devices.len(), 2);
        assert_eq!(
            device(&live.devices, AFFECTED_ID).unreadable_capabilities(),
            vec![Some(DeviceCapabilityKind::Toggle)]
        );
        assert_eq!(
            list_an_earlier_version_reads(&cache),
            None,
            "an earlier version finds no list it could take for a complete one"
        );

        // Within the refresh interval the list is not fetched again.
        let again = client.device_list_through(&cache).await.unwrap();
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(again.fetched_at_ms, live.fetched_at_ms);
        assert_eq!(
            device(&again.devices, AFFECTED_ID).unreadable_capabilities(),
            vec![Some(DeviceCapabilityKind::Toggle)]
        );

        // Later, Govee's API is down and the bridge restarts: nothing is in
        // memory, and the saved list is past its refresh interval.
        age_saved_list_past_its_refresh_interval(&cache);
        set_reply(&reply, 503, "{}");
        let fallback = client.device_list_through(&cache).await.unwrap();
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(fallback.saved_fallback);
        assert_eq!(
            fallback.fetched_at_ms, LEGACY_DEVICE_LIST_FETCHED_AT_MS,
            "a saved list neither starts nor confirms a removal"
        );
        assert_eq!(fallback.devices.len(), 2);
        let affected = device(&fallback.devices, AFFECTED_ID);
        assert_eq!(
            affected.unreadable_capabilities(),
            vec![Some(DeviceCapabilityKind::Toggle)],
            "the control stays marked across the restart"
        );
        assert!(affected.capability_by_instance("powerSwitch").is_some());
        assert!(affected.capability_by_instance("fixtureToggle").is_none());
    }

    /// The unreadable control sits between two readable ones. Restored from
    /// the saved list, the device equals the one that was fetched, so reading
    /// it again is no change that Home Assistant would have to hear about.
    #[tokio::test]
    async fn a_saved_list_gives_back_the_devices_it_was_made_from() {
        let cache = fresh_cache();
        let mut list = unreadable_control_list();
        list["data"][1]["capabilities"]
            .as_array_mut()
            .unwrap()
            .swap(2, 9);
        let (client, reply, _requests) = device_list_server(200, &list.to_string()).await;
        let live = client.device_list_through(&cache).await.unwrap();
        assert!(device(&live.devices, AFFECTED_ID).capabilities[2].is_unreadable());
        let devices = |list: &DeviceListFetch| serde_json::to_value(&list.devices).unwrap();
        let again = client.device_list_through(&cache).await.unwrap();
        assert_eq!(devices(&again), devices(&live));

        age_saved_list_past_its_refresh_interval(&cache);
        set_reply(&reply, 503, "{}");
        let fallback = client.device_list_through(&cache).await.unwrap();
        assert_eq!(devices(&fallback), devices(&live));
    }

    #[tokio::test]
    async fn without_any_saved_list_a_failing_endpoint_is_still_an_error() {
        for (status, body, expected) in [
            (503, "{}", DeviceListFailure::Unavailable),
            (401, "{}", DeviceListFailure::KeyRejected(401)),
            (
                200,
                r#"{"code":200,"message":"success","data":[{"sku":null}]}"#,
                DeviceListFailure::Unreadable,
            ),
        ] {
            let cache = fresh_cache();
            let (client, _reply, _requests) = device_list_server(status, body).await;
            let err = client
                .device_list_through(&cache)
                .await
                .err()
                .unwrap_or_else(|| panic!("status {status} is not a list"));
            assert_eq!(DeviceListFailure::of(&err), expected, "status {status}");
            // Started again at once, the bridge does not ask Govee again and
            // must not name a cause it no longer knows.
            let again = client.device_list_through(&cache).await.err().unwrap();
            assert_eq!(
                DeviceListFailure::of(&again),
                DeviceListFailure::FailedMomentsAgo,
                "status {status}"
            );
            assert_eq!(list_an_earlier_version_reads(&cache), None);
            assert!(
                saved_partial_list(&cache, false).is_none(),
                "a failed answer saves nothing"
            );
        }
    }

    #[tokio::test]
    async fn a_list_with_a_skipped_entry_is_used_and_saved_apart() {
        let cache = fresh_cache();
        let mut list = unreadable_control_list();
        list["data"][1]["device"] = JsonValue::Null;
        let (client, reply, _requests) = device_list_server(200, &list.to_string()).await;

        let live = client.device_list_through(&cache).await.unwrap();
        assert_eq!(live.skipped_rows, 1);
        assert_eq!(live.devices.len(), 1);
        assert_eq!(list_an_earlier_version_reads(&cache), None);

        // Restarted while Govee is down, the bridge still has the device it
        // could read, and the list says nothing about the other one.
        age_saved_list_past_its_refresh_interval(&cache);
        set_reply(&reply, 503, "{}");
        let fallback = client.device_list_through(&cache).await.unwrap();
        assert!(fallback.saved_fallback);
        assert_eq!(ids(&fallback.devices), vec![NEIGHBOUR_ID]);
        assert_eq!(fallback.fetched_at_ms, LEGACY_DEVICE_LIST_FETCHED_AT_MS);
    }

    /// The device has an earlier, fully readable description. When only one
    /// of its controls becomes unreadable, what Govee sends now counts.
    #[tokio::test]
    async fn one_unreadable_control_does_not_bring_back_an_earlier_description() {
        let cache = fresh_cache();
        let mut list = unreadable_control_list();
        let odd_control = list["data"][1]["capabilities"][9].take();
        list["data"][1]["capabilities"][9] = list["data"][1]["capabilities"][1].clone();
        list["data"][1]["deviceName"] = json!("Earlier name");
        let (client, reply, _requests) = device_list_server(200, &list.to_string()).await;
        assert!(client
            .device_list_through(&cache)
            .await
            .unwrap()
            .is_fully_readable());
        expire::<DeviceListFetch>(&cache, "device-list-fetch").await;

        list["data"][1]["capabilities"][9] = odd_control;
        list["data"][1]["deviceName"] = json!("Current name");
        set_reply(&reply, 200, &without_code(list).to_string());
        let live = client.device_list_through(&cache).await.unwrap();
        assert!(live.unreadable.is_empty());
        assert_eq!(live.skipped_rows, 0);
        let affected = device(&live.devices, AFFECTED_ID);
        assert_eq!(affected.device_name, "Current name");
        assert_eq!(
            affected.unreadable_capabilities(),
            vec![Some(DeviceCapabilityKind::Toggle)]
        );
        assert!(affected.capability_by_instance("powerSwitch").is_some());
    }

    #[tokio::test]
    async fn an_earlier_description_never_enters_the_fully_readable_list() {
        let cache = fresh_cache();
        let server = ReplyServer::new().await;
        server.reply(
            DEVICES,
            device_list_reply(&[device_entry("lamp"), device_entry("fan")]),
        );
        let complete = server.client.device_list_through(&cache).await.unwrap();
        expire::<DeviceListFetch>(&cache, "device-list-fetch").await;

        server.reply(
            DEVICES,
            device_list_reply(&[unreadable_entry("lamp"), device_entry("fan")]),
        );
        let live = server.client.device_list_through(&cache).await.unwrap();
        assert_eq!(ids(&live.unreadable), vec!["lamp"]);
        let kept: DeviceListFetch =
            crate::cache::read_cached_value(&cache, "http-api", "device-list-fetch").unwrap();
        assert_eq!(ids(&kept.devices), vec!["lamp", "fan"]);
        assert!(kept.unreadable.is_empty());
        assert_eq!(kept.fetched_at_ms, complete.fetched_at_ms);

        // Once the fully readable list is gone, the description saved with
        // the partial one still stands in.
        cache
            .topic("http-api")
            .unwrap()
            .delete("device-list-fetch")
            .unwrap();
        for _ in 0..2 {
            age_saved_list_past_its_refresh_interval(&cache);
            let later = server.client.device_list_through(&cache).await.unwrap();
            assert_eq!(ids(&later.devices), vec!["fan"]);
            assert_eq!(ids(&later.unreadable), vec!["lamp"]);
            assert_eq!(later.unreadable[0].sku, "H6001");
        }
    }

    /// The fully readable list does not know the lamp's newest control or name.
    /// A later list does, although its fan is odd, and that one counts when the
    /// lamp becomes unreadable in turn, in part or as a whole.
    #[tokio::test]
    async fn the_newest_earlier_description_stands_in() {
        let cache = fresh_cache();
        let brightness = unreadable_control_list()["data"][1]["capabilities"][2].clone();
        let mut lamp = device_entry("lamp");
        let server = ReplyServer::new().await;
        server.reply(
            DEVICES,
            device_list_reply(&[lamp.clone(), device_entry("fan")]),
        );
        server.client.device_list_through(&cache).await.unwrap();
        make_fully_readable_list_an_hour_old(&cache);

        lamp["deviceName"] = json!("New name");
        lamp["capabilities"] = json!([brightness]);
        let mut odd_control = lamp.clone();
        odd_control["capabilities"][0]["parameters"] = json!("odd");
        for (entry, unusable) in [
            (lamp, false),
            (odd_control, false),
            (unreadable_entry("lamp"), true),
        ] {
            server.reply(
                DEVICES,
                device_list_reply(&[entry, unreadable_entry("fan"), device_entry("other")]),
            );
            let list = server.client.device_list_through(&cache).await.unwrap();
            let lamp = device(
                if unusable {
                    &list.unreadable
                } else {
                    &list.devices
                },
                "lamp",
            );
            assert_eq!(lamp.device_name, "New name");
            assert!(lamp.supports_brightness());
            age_saved_list_past_its_refresh_interval(&cache);
        }
    }

    /// An earlier version ran in between and saved a newer fully readable list,
    /// without touching the partly readable one it does not know.
    #[tokio::test]
    async fn an_older_partly_readable_list_does_not_hide_a_newer_full_one() {
        let cache = fresh_cache();
        let brightness = unreadable_control_list()["data"][1]["capabilities"][2].clone();
        let list = |fetched_at_ms, capabilities: &[&JsonValue]| {
            let mut lamp = device_entry("lamp");
            lamp["capabilities"] = json!(capabilities);
            DeviceListFetch {
                fetched_at_ms,
                devices: vec![serde_json::from_value(lamp).unwrap()],
                unreadable: vec![],
                skipped_rows: 0,
                saved_fallback: false,
            }
        };
        save_partial_list(&cache, &list(5, &[]));
        cache_get_inner(
            &cache,
            SceneCatalogFixture::options("http-api", "device-list-fetch"),
            async { Ok(CacheComputeResult::Value(list(7, &[&brightness]))) },
        )
        .await
        .unwrap();
        assert!(earlier_devices(&cache)[0].supports_brightness());
    }

    #[test]
    fn an_entry_beside_a_readable_one_with_the_same_id_changes_nothing() {
        let earlier: HttpDeviceInfo = serde_json::from_value(device_entry("lamp")).unwrap();
        let reply = device_list_reply(&[device_entry("lamp"), unreadable_entry("lamp")]);
        let list = read_device_list(&reply, vec![earlier.clone()], 1).unwrap();
        assert_eq!(ids(&list.devices), vec!["lamp"]);
        assert!(list.unreadable.is_empty());
        assert!(!list.is_fully_readable());

        // An unrelated odd device changes nothing for two readable entries.
        let mut odd = device_entry("fan");
        odd["capabilities"] = json!([null]);
        let mut other = device_entry("lamp");
        other["deviceName"] = json!("Another lamp");
        let reply = device_list_reply(&[device_entry("lamp"), other, odd.clone()]);
        let list = read_device_list(&reply, vec![earlier.clone()], 1).unwrap();
        assert_eq!(ids(&list.devices), vec!["lamp", "lamp", "fan"]);
        assert_eq!(list.devices[1].device_name, "Another lamp");
        assert!(list.unreadable.is_empty());
        assert_eq!(list.skipped_rows, 0);

        // Two odd entries that contradict each other leave one earlier
        // description; the same odd entry sent twice is still that device.
        let mut odd_lamp = odd.clone();
        odd_lamp["device"] = json!("lamp");
        let mut contradiction = odd_lamp.clone();
        contradiction["deviceName"] = json!("Another lamp");
        let entries = [device_entry("fan"), odd_lamp.clone(), contradiction];
        let list = read_device_list(&device_list_reply(&entries), vec![earlier], 1).unwrap();
        assert_eq!(ids(&list.devices), vec!["fan"]);
        assert_eq!(ids(&list.unreadable), vec!["lamp"]);
        assert_eq!(list.skipped_rows, 0);
        let entries = [device_entry("fan"), odd_lamp.clone(), odd_lamp];
        let list = read_device_list(&device_list_reply(&entries), vec![], 1).unwrap();
        assert_eq!(ids(&list.devices), vec!["fan", "lamp", "lamp"]);
        assert_eq!(list.skipped_rows, 0);
    }

    #[tokio::test]
    async fn the_last_fully_readable_list_is_kept_and_the_newest_is_served() {
        let cache = fresh_cache();
        let complete: GetDevicesResponse = from_json(LIST_DEVICES_EXAMPLE).unwrap();
        let complete_len = complete.data.len();
        // A fully readable list from an earlier fetch, past its refresh
        // interval.
        cache_get_inner(
            &cache,
            CacheGetOptions {
                topic: "http-api",
                key: "device-list-fetch",
                soft_ttl: DEVICE_LIST_SOFT_TTL,
                hard_ttl: ONE_WEEK,
                negative_ttl: Duration::from_secs(60),
                allow_stale: true,
            },
            async {
                Ok(CacheComputeResult::WithTtl(
                    DeviceListFetch {
                        fetched_at_ms: 7,
                        devices: complete.data,
                        unreadable: vec![],
                        skipped_rows: 0,
                        saved_fallback: false,
                    },
                    Duration::ZERO,
                ))
            },
        )
        .await
        .unwrap();

        // Govee now lists a control this version cannot read: that list is
        // used, and the fully readable copy stays where earlier versions
        // read it.
        let (client, reply, _requests) = device_list_server(200, UNREADABLE_CONTROL_LIST).await;
        let live = client.device_list_through(&cache).await.unwrap();
        assert_eq!(live.devices.len(), 2);
        assert_eq!(list_an_earlier_version_reads(&cache), Some(complete_len));

        // During an outage the newer, marked list is served, not the older
        // fully readable one.
        age_saved_list_past_its_refresh_interval(&cache);
        set_reply(&reply, 503, "{}");
        let outage = client.device_list_through(&cache).await.unwrap();
        assert!(outage.saved_fallback);
        assert_eq!(outage.fetched_at_ms, LEGACY_DEVICE_LIST_FETCHED_AT_MS);
        assert_eq!(
            serde_json::to_value(&outage.devices).unwrap(),
            serde_json::to_value(&live.devices).unwrap()
        );
        assert_eq!(list_an_earlier_version_reads(&cache), Some(complete_len));

        // Without the marked one, the fully readable copy is the newest.
        forget_partial_list(&cache);
        expire::<DeviceListFetch>(&cache, "device-list-fetch").await;
        let outage = client.device_list_through(&cache).await.unwrap();
        assert_eq!(outage.fetched_at_ms, 7);
        assert_eq!(outage.devices.len(), complete_len);
    }

    /// Govee sent every control of the device before, and now sends one in a
    /// form this version cannot read. Its earlier description stands in for
    /// that control only, also after a restart during an outage, and the
    /// device never counts as fully described.
    #[tokio::test]
    async fn an_earlier_description_stands_in_for_an_unreadable_control() {
        let cache = fresh_cache();
        let mut list = unreadable_control_list();
        list["data"][1]["capabilities"]
            .as_array_mut()
            .unwrap()
            .truncate(9);
        let (client, reply, _requests) = device_list_server(200, &list.to_string()).await;
        let earlier = client.device_list_through(&cache).await.unwrap();
        let earlier = device(&earlier.devices, AFFECTED_ID).clone();
        assert!(earlier.unreadable_capabilities().is_empty());

        list["data"][1]["deviceName"] = json!("Current name");
        list["data"][1]["capabilities"][2]["parameters"] = json!("odd");
        list["data"][1]["capabilities"][1]["instance"] = json!("anotherToggle");
        set_reply(&reply, 200, &list.to_string());
        make_fully_readable_list_an_hour_old(&cache);
        let live = client.device_list_through(&cache).await.unwrap();
        age_saved_list_past_its_refresh_interval(&cache);
        set_reply(&reply, 503, "{}");
        let restarted = client.device_list_through(&cache).await.unwrap();
        for list in [&live, &restarted] {
            assert!(!list.is_fully_readable());
            let info = device(&list.devices, AFFECTED_ID);
            assert_eq!(info.device_name, "Current name");
            assert_eq!(
                info.unreadable_capabilities(),
                vec![Some(DeviceCapabilityKind::Range)]
            );
            assert!(!info.lacks_unreadable_controls());
            for instance in ["brightness", "gradientToggle"] {
                assert_eq!(
                    serde_json::to_value(info.capability_by_instance(instance)).unwrap(),
                    serde_json::to_value(earlier.capability_by_instance(instance)).unwrap(),
                    "{instance}"
                );
            }
            assert!(info.capability_by_instance("anotherToggle").is_some());
            assert_eq!(info.capabilities.len(), 11, "nothing is listed twice");
        }
        assert_eq!(list_an_earlier_version_reads(&cache), Some(2));

        // Another model's description, or one that lacks a control itself,
        // is no help.
        let (_, affected) = devices_with_an_unreadable_control(None);
        for change in [
            |info: &mut HttpDeviceInfo| info.sku = "H6001".to_string(),
            |info: &mut HttpDeviceInfo| info.device = NEIGHBOUR_ID.to_string(),
            |info: &mut HttpDeviceInfo| info.capabilities.push(DeviceCapability::unreadable(None)),
        ] {
            let (mut info, mut other) = (affected.clone(), earlier.clone());
            change(&mut other);
            info.stand_in_from(&other);
            assert!(info.lacks_unreadable_controls());
        }
    }

    #[tokio::test]
    async fn a_fully_readable_list_replaces_the_marked_one() {
        let cache = fresh_cache();
        let (client, reply, _requests) = device_list_server(200, UNREADABLE_CONTROL_LIST).await;
        client.device_list_through(&cache).await.unwrap();
        assert!(saved_partial_list(&cache, false).is_some());

        // The control becomes readable (or a newer version reads it).
        let mut list = unreadable_control_list();
        list["data"][1]["capabilities"][9]["parameters"] =
            list["data"][1]["capabilities"][1]["parameters"].clone();
        set_reply(&reply, 200, &list.to_string());
        age_saved_list_past_its_refresh_interval(&cache);
        let live = client.device_list_through(&cache).await.unwrap();
        assert!(device(&live.devices, AFFECTED_ID)
            .unreadable_capabilities()
            .is_empty());
        assert_eq!(list_an_earlier_version_reads(&cache), Some(2));
        assert!(saved_partial_list(&cache, false).is_none());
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

    pub(crate) const DEVICES: &str = "/router/api/v1/user/devices";
    pub(crate) const SCENES: &str = "/router/api/v1/device/scenes";
    pub(crate) const DIY_SCENES: &str = "/router/api/v1/device/diy-scenes";

    /// Answers each Platform API path with the reply last set for it.
    pub(crate) struct ReplyServer {
        pub client: GoveeApiClient,
        /// Holds back every reply while a test has it locked.
        pub gate: Arc<tokio::sync::Mutex<()>>,
        replies: Arc<Mutex<HashMap<String, String>>>,
    }

    impl ReplyServer {
        pub(crate) async fn new() -> Self {
            type Replies = Arc<Mutex<HashMap<String, String>>>;
            type Gate = Arc<tokio::sync::Mutex<()>>;
            async fn answer(
                axum::extract::State((gate, replies)): axum::extract::State<(Gate, Replies)>,
                uri: axum::http::Uri,
            ) -> String {
                let _open = gate.lock().await;
                let reply = replies.lock().unwrap().get(uri.path()).cloned();
                reply.expect("the test sets a reply for every path it asks")
            }

            let gate = Gate::default();
            let replies = Replies::default();
            let app = axum::Router::new()
                .fallback(answer)
                .with_state((gate.clone(), replies.clone()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                client: GoveeApiClient::new_for_test("key", url),
                gate,
                replies,
            }
        }

        pub(crate) fn reply(&self, path: &str, body: JsonValue) {
            self.replies
                .lock()
                .unwrap()
                .insert(path.to_string(), body.to_string());
        }
    }

    /// Any Platform API reply as Govee sent it for groups in December 2026:
    /// complete, but with `msg: null` and no `code`.
    pub(crate) fn without_code(mut reply: JsonValue) -> JsonValue {
        let reply_fields = reply.as_object_mut().unwrap();
        reply_fields.remove("code");
        for message in ["msg", "message"] {
            if let Some(message) = reply_fields.get_mut(message) {
                *message = JsonValue::Null;
            }
        }
        reply
    }

    pub(crate) fn refusal(message: &str) -> JsonValue {
        json!({
            "requestId": "test", "msg": message, "code": 400,
            "payload": {"sku": "GeneralGroup", "device": "group"},
        })
    }

    pub(crate) fn scene_reply(names: &[&str]) -> JsonValue {
        let options: Vec<_> = names
            .iter()
            .map(|name| json!({"name": name, "value": {"id": 5, "paramId": 0}}))
            .collect();
        json!({
            "requestId": "test", "msg": "success", "code": 200,
            "payload": {"sku": "GeneralGroup", "device": "group", "capabilities": [{
                "type": "devices.capabilities.dynamic_scene",
                "instance": "lightScene",
                "parameters": {"dataType": "ENUM", "options": options},
            }]},
        })
    }

    fn device_entry(id: &str) -> JsonValue {
        json!({
            "sku": "H6001", "device": id, "deviceName": id,
            "type": "devices.types.light", "capabilities": [],
        })
    }

    fn unreadable_entry(id: &str) -> JsonValue {
        json!({"sku": "GeneralGroup", "device": id, "deviceName": id, "capabilities": null})
    }

    fn device_list_reply(entries: &[JsonValue]) -> JsonValue {
        json!({"code": 200, "message": "success", "data": entries})
    }

    fn ids(devices: &[HttpDeviceInfo]) -> Vec<&str> {
        devices
            .iter()
            .map(|device| device.device.as_str())
            .collect()
    }

    /// Let the soft TTL of a cached value pass, so the next read asks Govee
    /// again and still has the value to fall back on.
    async fn expire<T>(cache: &sqlite_cache::Cache, key: &str)
    where
        T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug + Clone,
    {
        let value: T = crate::cache::read_cached_value(cache, "http-api", key).unwrap();
        cache.topic("http-api").unwrap().delete(key).unwrap();
        cache_get_inner(
            cache,
            SceneCatalogFixture::options("http-api", key),
            async { Ok(CacheComputeResult::WithTtl(value, Duration::ZERO)) },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn scene_lists_without_a_code_are_read() {
        let server = ReplyServer::new().await;
        let fixture = SceneCatalogFixture::answered_by(&server).await;
        server.reply(SCENES, without_code(scene_reply(&["Bonfire"])));
        server.reply(DIY_SCENES, without_code(scene_reply(&["Mine"])));

        assert_eq!(
            server.client.list_scene_names(&fixture.info).await.unwrap(),
            vec!["Bonfire", "Mine"]
        );
    }

    #[tokio::test]
    async fn a_failed_diy_list_does_not_cost_a_device_its_other_scenes() {
        let server = ReplyServer::new().await;
        let fixture = SceneCatalogFixture::answered_by(&server).await;
        let mut no_list = without_code(refusal(""));
        no_list["payload"]["capabilities"] = JsonValue::Null;

        for diy in [
            refusal("scene not supported"),
            refusal("devices not exist"),
            no_list,
        ] {
            fixture.forget_scene_lists();
            server.reply(SCENES, scene_reply(&["Bonfire"]));
            server.reply(DIY_SCENES, diy.clone());
            assert_eq!(
                server.client.list_scene_names(&fixture.info).await.unwrap(),
                vec!["Bonfire"],
                "{diy}"
            );
        }

        // With no scene from any other source the failure still stands, so
        // discovery keeps the effects it has published.
        for no_scenes in [scene_reply(&[]), scene_reply(&[""])] {
            fixture.forget_scene_lists();
            server.reply(SCENES, no_scenes);
            assert!(server.client.list_scene_names(&fixture.info).await.is_err());
        }
    }

    #[tokio::test]
    async fn an_empty_reply_without_a_code_is_not_read_as_no_scenes() {
        let server = ReplyServer::new().await;
        let fixture = SceneCatalogFixture::answered_by(&server).await;
        let key = fixture.scene_list_key();
        let cached = || {
            crate::cache::read_cached_value::<Vec<DeviceCapability>>(
                &crate::cache::CACHE.load(),
                "http-api",
                &key,
            )
        };
        let mut no_capabilities = without_code(scene_reply(&[]));
        no_capabilities["payload"]["capabilities"] = json!([]);

        for empty in [
            without_code(scene_reply(&[])),
            without_code(scene_reply(&[""])),
            no_capabilities,
        ] {
            fixture.forget_scene_lists();
            server.reply(SCENES, empty.clone());
            assert!(server
                .client
                .get_device_scenes(&fixture.info)
                .await
                .is_err());
            assert!(cached().is_none(), "nothing is cached for {empty}");

            fixture.forget_scene_lists();
            server.reply(SCENES, scene_reply(&["Bonfire"]));
            server
                .client
                .get_device_scenes(&fixture.info)
                .await
                .unwrap();
            expire::<Vec<DeviceCapability>>(&crate::cache::CACHE.load(), &key).await;
            server.reply(SCENES, empty.clone());
            let kept = server
                .client
                .get_device_scenes(&fixture.info)
                .await
                .unwrap();
            assert!(lists_a_scene(&kept), "{empty} replaced the cached list");
            assert!(lists_a_scene(&cached().unwrap()));
        }

        // The same empty list with a code is Govee's answer.
        fixture.forget_scene_lists();
        server.reply(SCENES, scene_reply(&[]));
        let none = server
            .client
            .get_device_scenes(&fixture.info)
            .await
            .unwrap();
        assert!(!lists_a_scene(&none));
    }

    /// Only a reply with code 200 and a message may say that there is nothing.
    /// One that lacks either needs data, and any other code is a refusal.
    #[test]
    fn a_reply_counts_by_its_code_its_message_and_its_data() {
        let url = reqwest::Url::parse("https://example.com/scenes").unwrap();
        let missing = "missing";
        for code in [
            json!(missing),
            json!(null),
            json!(200),
            json!(400),
            json!(0),
        ] {
            for message in [json!(missing), json!(null), json!(""), json!("text")] {
                for names in [&["Bonfire"][..], &[]] {
                    let mut reply = scene_reply(names);
                    for (field, value) in [("code", &code), ("msg", &message)] {
                        reply[field] = value.clone();
                        if value == missing {
                            reply.as_object_mut().unwrap().remove(field);
                        }
                    }
                    let whole = code == 200 && message.is_string() && message != missing;
                    let lacks_code = code == missing || code.is_null();
                    let expected = whole || (code == 200 || lacks_code) && !names.is_empty();

                    let body = reply.to_string();
                    let read = parse_json_body_with_policy(&url, body.as_bytes(), false)
                        .and_then(GetDeviceScenesResponse::into_capabilities);
                    assert_eq!(read.is_ok(), expected, "{body}: {read:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_state_reply_without_a_code_counts_only_with_a_state() {
        let server = ReplyServer::new().await;
        let info = SceneCatalogFixture::answered_by(&server).await.info.clone();
        let reply = |capabilities: JsonValue| {
            without_code(json!({
                "requestId": "test", "msg": "success", "code": 200,
                "payload": {"sku": "H6001", "device": "lamp", "capabilities": capabilities},
            }))
        };
        let path = "/router/api/v1/device/state";

        server.reply(
            path,
            reply(json!([{
                "type": "devices.capabilities.on_off",
                "instance": "powerSwitch",
                "state": {"value": 1},
            }])),
        );
        let state = server.client.get_device_state(&info).await.unwrap();
        assert_eq!(state.capabilities[0].state, json!({"value": 1}));

        server.reply(path, reply(json!([])));
        assert!(server.client.get_device_state(&info).await.is_err());
    }

    #[tokio::test]
    async fn a_control_reply_without_a_code_is_not_a_success() {
        let server = ReplyServer::new().await;
        let info = SceneCatalogFixture::answered_by(&server).await.info.clone();
        let reply = json!({
            "requestId": "test", "msg": "success", "code": 200,
            "capability": {
                "type": "devices.capabilities.on_off",
                "instance": "powerSwitch",
                "value": 1,
                "state": {"status": "success"},
            },
        });
        let mut no_code = reply.clone();
        no_code.as_object_mut().unwrap().remove("code");
        for (reply, accepted) in [
            (no_code, false),
            (without_code(reply.clone()), false),
            (reply, true),
        ] {
            server.reply("/router/api/v1/device/control", reply);
            let result = server
                .client
                .control_device(&info, &info.capabilities[0], 1)
                .await;
            assert_eq!(result.is_ok(), accepted, "{result:?}");
        }
    }

    #[tokio::test]
    async fn a_device_list_without_a_code_counts_only_with_devices() {
        let server = ReplyServer::new().await;
        let cache = fresh_cache();
        server.reply(
            DEVICES,
            without_code(device_list_reply(&[device_entry("lamp")])),
        );
        let list = server.client.device_list_through(&cache).await.unwrap();
        assert_eq!(ids(&list.devices), vec!["lamp"]);

        let no_message = json!({"code": 200, "message": null, "data": []});
        for empty in [without_code(device_list_reply(&[])), no_message] {
            expire::<DeviceListFetch>(&cache, "device-list-fetch").await;
            server.reply(DEVICES, empty.clone());
            let kept = server.client.device_list_through(&cache).await.unwrap();
            assert_eq!(ids(&kept.devices), vec!["lamp"], "{empty}");
            assert_eq!(kept.fetched_at_ms, list.fetched_at_ms);
        }
    }

    #[tokio::test]
    async fn an_unreadable_entry_does_not_cost_a_household_its_other_devices() {
        let server = ReplyServer::new().await;
        server.reply(
            DEVICES,
            device_list_reply(&[
                device_entry("lamp"),
                unreadable_entry("room"),
                json!("not a device"),
                device_entry("fan"),
            ]),
        );

        let list = server
            .client
            .device_list_through(&fresh_cache())
            .await
            .unwrap();
        assert_eq!(ids(&list.devices), vec!["lamp", "fan"]);
        assert!(
            list.unreadable.is_empty(),
            "nothing is known about the room"
        );
    }

    #[tokio::test]
    async fn an_entry_that_becomes_unreadable_keeps_its_earlier_description() {
        let server = ReplyServer::new().await;
        let cache = fresh_cache();
        server.reply(
            DEVICES,
            device_list_reply(&[device_entry("lamp"), device_entry("fan")]),
        );
        server.client.device_list_through(&cache).await.unwrap();

        // Twice, because the second list replaces the one that had the lamp.
        for asked_before in [false, true] {
            expire::<DeviceListFetch>(&cache, "device-list-fetch").await;
            if asked_before {
                age_saved_list_past_its_refresh_interval(&cache);
            }
            server.reply(
                DEVICES,
                device_list_reply(&[
                    unreadable_entry("lamp"),
                    device_entry("fan"),
                    device_entry("new"),
                ]),
            );
            let list = server.client.device_list_through(&cache).await.unwrap();
            assert_eq!(ids(&list.devices), vec!["fan", "new"]);
            assert_eq!(ids(&list.unreadable), vec!["lamp"]);
            assert_eq!(list.unreadable[0].sku, "H6001");
        }

        // A device that Govee no longer lists is not kept.
        expire::<DeviceListFetch>(&cache, "device-list-fetch").await;
        age_saved_list_past_its_refresh_interval(&cache);
        server.reply(DEVICES, device_list_reply(&[device_entry("fan")]));
        let list = server.client.device_list_through(&cache).await.unwrap();
        assert_eq!(ids(&list.devices), vec!["fan"]);
        assert!(list.unreadable.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_entry_is_found_in_the_list_an_earlier_version_cached() {
        let server = ReplyServer::new().await;
        let cache = fresh_cache();
        let earlier: Vec<HttpDeviceInfo> =
            vec![serde_json::from_value(device_entry("lamp")).unwrap()];
        let options = SceneCatalogFixture::options("http-api", "device-list");
        cache_get_inner(&cache, options, async {
            Ok(CacheComputeResult::Value(earlier))
        })
        .await
        .unwrap();

        server.reply(
            DEVICES,
            device_list_reply(&[unreadable_entry("lamp"), device_entry("fan")]),
        );
        let list = server.client.device_list_through(&cache).await.unwrap();
        assert_eq!(ids(&list.devices), vec!["fan"]);
        assert_eq!(ids(&list.unreadable), vec!["lamp"]);
    }

    #[tokio::test]
    async fn a_device_list_with_no_readable_entry_does_not_replace_the_earlier_one() {
        let server = ReplyServer::new().await;
        let cache = fresh_cache();
        let unreadable = device_list_reply(&[unreadable_entry("lamp"), unreadable_entry("room")]);
        server.reply(DEVICES, unreadable.clone());
        assert!(server
            .client
            .device_list_through(&fresh_cache())
            .await
            .is_err());

        server.reply(DEVICES, device_list_reply(&[device_entry("lamp")]));
        let earlier = server.client.device_list_through(&cache).await.unwrap();
        expire::<DeviceListFetch>(&cache, "device-list-fetch").await;
        server.reply(DEVICES, unreadable);
        let kept = server.client.device_list_through(&cache).await.unwrap();
        assert_eq!(ids(&kept.devices), vec!["lamp"]);
        assert_eq!(kept.fetched_at_ms, earlier.fetched_at_ms);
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

        /// As [`Self::new`], but nothing is cached for the two scene lists, so
        /// both requests reach `server`.
        pub(crate) async fn answered_by(server: &ReplyServer) -> Self {
            let mut fixture = Self::new(&[], vec![]).await;
            fixture.client = server.client.clone();
            fixture.forget_scene_lists();
            fixture
        }

        fn scene_list_key(&self) -> String {
            format!("scene-list-{}-{}", self.info.sku, self.info.device)
        }

        pub(crate) fn forget_scene_lists(&self) {
            let diy = format!("scene-list-diy-{}-{}", self.info.sku, self.info.device);
            for key in [self.scene_list_key(), diy] {
                crate::cache::invalidate_key("http-api", &key).expect("forget a scene list");
            }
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
