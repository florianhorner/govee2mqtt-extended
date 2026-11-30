use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::command_routes::{
    instantiate_route, LIGHT_COMMAND_ROUTE, LIGHT_SEGMENT_COMMAND_ROUTE,
};
use crate::hass_mqtt::instance::{
    discovery_config, publish_entity_config, DiscoveryConfig, EntityInstance,
};
use crate::platform_api::DeviceType;
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{
    availability_topic, kelvin_to_mired, light_segment_state_topic, light_state_topic,
    topic_safe_id, HassClient,
};
use crate::service::state::StateHandle;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::json;

/// <https://www.home-assistant.io/integrations/light.mqtt/#json-schema>
#[derive(Serialize, Clone, Debug)]
pub struct LightConfig {
    #[serde(flatten)]
    pub base: EntityConfig,
    pub schema: String,

    pub command_topic: crate::hass_mqtt::command_routes::CommandTopic,
    /// The docs say that this is optional, but hass errors out if
    /// it is not passed
    pub state_topic: String,
    pub optimistic: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_color_modes: Vec<String>,
    /// Flag that defines if the light supports brightness.
    pub brightness: bool,
    /// Defines the maximum brightness value (i.e., 100%) of the MQTT device.
    pub brightness_scale: u32,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,

    /// Flag that defines if the light supports effects.
    pub effect: bool,
    /// The list of effects the light supports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub effect_list: Vec<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_mireds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_mireds: Option<u32>,

    pub payload_available: String,
}

impl LightConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("light", state, client, &self.base, self).await
    }
}

#[derive(Clone)]
pub struct DeviceLight {
    light: LightConfig,
    device_id: String,
    state: StateHandle,
}

#[async_trait]
impl EntityInstance for DeviceLight {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("light", &self.light.base, &self.light)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.light.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        if self.light.optimistic {
            return Ok(());
        }

        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        match device.device_state() {
            Some(device_state) => {
                log::trace!("LightConfig::notify_state: state is {device_state:?}");

                let is_on = device_state.light_on.unwrap_or(false);

                let light_state = if is_on {
                    if device_state.kelvin == 0 {
                        json!({
                            "state": "ON",
                            "color_mode": "rgb",
                            "color": {
                                "r": device_state.color.r,
                                "g": device_state.color.g,
                                "b": device_state.color.b,
                            },
                            "brightness": device_state.brightness,
                            "effect": device_state.scene,
                        })
                    } else {
                        json!({
                            "state": "ON",
                            "color_mode": "color_temp",
                            "brightness": device_state.brightness,
                            "color_temp": kelvin_to_mired(device_state.kelvin),
                            "effect": device_state.scene,
                        })
                    }
                } else {
                    json!({"state":"OFF"})
                };

                client
                    .publish_obj(&self.light.state_topic, &light_state)
                    .await
            }
            None => {
                // TODO: mark as unavailable or something? Don't
                // want to prevent attempting to control it though,
                // as that could cause it to wake up.
                client
                    .publish_obj(&self.light.state_topic, &json!({"state":"OFF"}))
                    .await
            }
        }
    }
}

impl DeviceLight {
    pub async fn for_device(
        device: &ServiceDevice,
        state: &StateHandle,
        segment: Option<u32>,
    ) -> anyhow::Result<Self> {
        Self::for_device_with_scene_fetch(device, state, segment, true).await
    }

    pub(crate) async fn for_device_with_scene_fetch(
        device: &ServiceDevice,
        state: &StateHandle,
        segment: Option<u32>,
        fetch_scenes: bool,
    ) -> anyhow::Result<Self> {
        let quirk = device.resolve_quirk();
        let device_type = device.device_type();

        let id = topic_safe_id(device);
        let command_topic = match segment {
            None => instantiate_route(LIGHT_COMMAND_ROUTE, &[("id", &id)])?,
            Some(seg) => {
                let seg = seg.to_string();
                instantiate_route(
                    LIGHT_SEGMENT_COMMAND_ROUTE,
                    &[("id", &id), ("segment", &seg)],
                )?
            }
        };

        let icon = match segment {
            Some(_) => None,
            None if device_type == DeviceType::Light => quirk.as_ref().map(|q| q.icon.to_string()),
            None => None,
        };

        let state_topic = match segment {
            Some(seg) => light_segment_state_topic(device, seg),
            None => light_state_topic(device),
        };
        let availability_topic = availability_topic();
        let unique_id = format!(
            "gv2mqtt-{id}{seg}",
            seg = segment.map(|n| format!("-{n}")).unwrap_or_default()
        );

        let effect_list = if segment.is_some() {
            vec![]
        } else {
            let disable_effects = std::env::var("GOVEE_DISABLE_EFFECTS")
                .map(|v| v == "true")
                .unwrap_or(false);

            if disable_effects {
                vec![]
            } else {
                let mut scenes = if !fetch_scenes {
                    device.cached_scene_names()
                } else {
                    match state.device_list_scenes(device).await {
                        Ok(scenes) => scenes,
                        Err(err) => {
                            log::error!("Unable to list scenes for {device}: {err:#}");
                            let cached = device.cached_scene_names();
                            // An appliance nightlight without cached scenes
                            // reports the failure, so the enumerator keeps the
                            // published light instead of wiping its effects.
                            if cached.is_empty() && device.device_type() != DeviceType::Light {
                                return Err(err.context("scene list unavailable"));
                            }
                            cached
                        }
                    }
                };

                if let Ok(allowed) = std::env::var("GOVEE_ALLOWED_EFFECTS") {
                    let allowed_list: Vec<String> = allowed
                        .split(',')
                        .map(|s| s.trim().to_lowercase())
                        .collect();

                    scenes.retain(|s| !s.is_empty() && allowed_list.contains(&s.to_lowercase()));
                } else {
                    scenes.retain(|s| !s.is_empty());
                }

                scenes
            }
        };

        let effect = !effect_list.is_empty();

        let mut supported_color_modes = vec![];

        if segment.is_some() || device.supports_rgb() {
            supported_color_modes.push("rgb".to_string());
        }

        let (min_mireds, max_mireds) = if segment.is_some() {
            (None, None)
        } else if let Some((min, max)) = device.get_color_temperature_range() {
            supported_color_modes.push("color_temp".to_string());
            // Note that min and max are swapped by the translation
            // from kelvin to mired
            (Some(kelvin_to_mired(max)), Some(kelvin_to_mired(min)))
        } else {
            (None, None)
        };

        let brightness = segment.is_some()
            || quirk
                .as_ref()
                .map(|q| q.supports_brightness)
                .unwrap_or(false)
            || device
                .http_device_info
                .as_ref()
                .map(|info| info.supports_brightness())
                .unwrap_or(false);

        let name = match segment {
            Some(n) => Some(format!("Segment {:03}", n + 1)),
            // An appliance's light is its night light, not the appliance. Left
            // unnamed it inherits the bare device name and collides with the
            // entity that IS the appliance -- a humidifier, or now a fan or
            // purifier. The H7124 purifier is exactly this: RGB nightlight
            // plus a fan entity on one device.
            None if matches!(
                device_type,
                DeviceType::Humidifier | DeviceType::Fan | DeviceType::AirPurifier
            ) =>
            {
                Some("Night Light".to_string())
            }
            None => None,
        };

        Ok(Self {
            light: LightConfig {
                base: EntityConfig {
                    availability_topic,
                    name,
                    device_class: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id,
                    entity_category: None,
                    icon: None,
                },
                schema: "json".to_string(),
                command_topic,
                state_topic,
                supported_color_modes,
                brightness,
                brightness_scale: 100,
                effect,
                effect_list,
                payload_available: "online".to_string(),
                max_mireds,
                min_mireds,
                optimistic: segment.is_some(),
                icon,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        })
    }
}

#[cfg(test)]
mod test {
    /// An appliance's light is its NIGHT light, not the appliance. Left unnamed
    /// it inherits the bare device name and renders with the same friendly name
    /// as the entity that actually IS the appliance. The H7124 purifier is
    /// exactly this shape: an RGB nightlight alongside a fan entity.
    #[tokio::test]
    async fn an_appliances_light_is_named_night_light() {
        for device_type in [
            crate::platform_api::DeviceType::Humidifier,
            crate::platform_api::DeviceType::Fan,
            crate::platform_api::DeviceType::AirPurifier,
        ] {
            assert_eq!(
                night_light_name_for(device_type.clone()).await.as_deref(),
                Some("Night Light"),
                "{device_type:?} carries a night light, not a primary light"
            );
        }
    }

    /// A real light keeps the bare device name; it IS the device.
    #[tokio::test]
    async fn a_light_device_keeps_the_device_name() {
        assert_eq!(
            night_light_name_for(crate::platform_api::DeviceType::Light).await,
            None
        );
    }

    async fn night_light_name_for(device_type: crate::platform_api::DeviceType) -> Option<String> {
        use crate::service::state::{SceneCatalogCache, State};
        use std::sync::Arc;

        const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
        let mut device = ServiceDevice::new("H7124", DEVICE_ID);
        device.http_device_info = Some(crate::platform_api::HttpDeviceInfo {
            sku: "H7124".to_string(),
            device: DEVICE_ID.to_string(),
            device_name: "Test".to_string(),
            device_type,
            capabilities: vec![],
        });

        let state: StateHandle = Arc::new(State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }

        DeviceLight::for_device(&device, &state, None)
            .await
            .unwrap()
            .light
            .base
            .name
    }

    use super::*;

    fn light_config_with_color_modes(modes: Vec<String>) -> LightConfig {
        LightConfig {
            base: EntityConfig {
                availability_topic: "govee/avail".to_string(),
                name: None,
                device_class: None,
                origin: Origin::default(),
                device: Device::default(),
                unique_id: "govee_test_light".to_string(),
                entity_category: None,
                icon: None,
            },
            schema: "json".to_string(),
            command_topic: instantiate_route(LIGHT_COMMAND_ROUTE, &[("id", "test")])
                .expect("registered test route"),
            state_topic: "govee/state".to_string(),
            optimistic: false,
            supported_color_modes: modes,
            brightness: true,
            brightness_scale: 100,
            icon: None,
            effect: false,
            effect_list: vec![],
            min_mireds: None,
            max_mireds: None,
            payload_available: "online".to_string(),
        }
    }

    /// Regression test for the empty `supported_color_modes` HA breakage:
    /// an on/off-only light (no rgb, no color_temp) yields an empty vec, which
    /// MUST be omitted from discovery — Home Assistant rejects `[]` and drops
    /// the entity. See upstream wez/govee2mqtt#663.
    #[test]
    fn empty_supported_color_modes_is_omitted() {
        let json = serde_json::to_value(light_config_with_color_modes(vec![])).unwrap();
        assert!(
            json.get("supported_color_modes").is_none(),
            "empty supported_color_modes must be skipped, got: {json}"
        );
    }

    /// When the device DOES support color modes, the field must be present so
    /// Home Assistant exposes the rgb/color_temp controls.
    #[test]
    fn non_empty_supported_color_modes_is_serialized() {
        let json = serde_json::to_value(light_config_with_color_modes(vec![
            "rgb".to_string(),
            "color_temp".to_string(),
        ]))
        .unwrap();
        assert_eq!(
            json.get("supported_color_modes"),
            Some(&serde_json::json!(["rgb", "color_temp"])),
        );
    }

    // H9999 is deliberately absent from the quirk table (see
    // hass_mqtt::enumerator's tests), so this fixture exercises only the
    // route-substitution logic, not quirk-derived behavior.
    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
    const SKU: &str = "H9999";

    /// `hass.rs` only subscribes to `LIGHT_COMMAND_ROUTE` and
    /// `LIGHT_SEGMENT_COMMAND_ROUTE`. Unlike `light_config_with_color_modes`
    /// above (which hand-builds a `LightConfig` with a throwaway
    /// `CommandTopic`), this drives the real `DeviceLight::for_device`
    /// constructor and its `match segment { .. }` branch, so a swapped route
    /// or param name for either the whole-light or per-segment case would
    /// fail here.
    #[tokio::test]
    async fn for_device_command_topics_match_their_registered_routes() {
        let device = ServiceDevice::new(SKU, DEVICE_ID);
        let state: StateHandle = std::sync::Arc::new(crate::service::state::State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(crate::service::state::SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }

        let id = topic_safe_id(&device);

        let whole = DeviceLight::for_device(&device, &state, None)
            .await
            .expect("a plain light must build");
        assert_eq!(
            whole.light.command_topic.as_str(),
            format!("gv2mqtt/light/{id}/command")
        );

        let segment = DeviceLight::for_device(&device, &state, Some(3))
            .await
            .expect("a segmented light must build");
        assert_eq!(
            segment.light.command_topic.as_str(),
            format!("gv2mqtt/light/{id}/command/3")
        );
    }
}
