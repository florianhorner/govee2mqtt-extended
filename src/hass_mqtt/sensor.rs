use crate::commands::serve::POLL_INTERVAL;
use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::humidifier::DEVICE_CLASS_HUMIDITY;
use crate::hass_mqtt::instance::{
    discovery_config, publish_entity_config, DiscoveryConfig, EntityInstance,
};
use crate::platform_api::DeviceCapability;
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{availability_topic, topic_safe_id, topic_safe_string, HassClient};
use crate::service::quirks::{HumidityUnits, Quirk};
use crate::service::state::StateHandle;
use crate::temperature::{TemperatureUnits, TemperatureValue, DEVICE_CLASS_TEMPERATURE};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value as JsonValue};

#[derive(Serialize, Clone, Debug)]
pub struct SensorConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    pub state_topic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_class: Option<StateClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_of_measurement: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_attributes_topic: Option<String>,
}

#[allow(unused)]
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateClass {
    #[serde(rename = "measurement")]
    Measurement,
    #[serde(rename = "total")]
    Total,
    #[serde(rename = "total_increasing")]
    TotalIncreasing,
}

impl SensorConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("sensor", state, client, &self.base, self).await
    }

    pub async fn notify_state(&self, client: &HassClient, value: &str) -> anyhow::Result<()> {
        client.publish(&self.state_topic, value).await
    }
}

#[derive(Clone)]
pub struct GlobalFixedDiagnostic {
    sensor: SensorConfig,
    value: String,
}

#[async_trait]
impl EntityInstance for GlobalFixedDiagnostic {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.notify_state(client, &self.value).await
    }
}

impl GlobalFixedDiagnostic {
    pub fn new<NAME: Into<String>, VALUE: Into<String>>(name: NAME, value: VALUE) -> Self {
        let name = name.into();
        let unique_id = format!("global-{}", topic_safe_string(&name));

        Self {
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some(name),
                    entity_category: Some("diagnostic".to_string()),
                    origin: Origin::default(),
                    device: Device::this_service(),
                    unique_id: unique_id.clone(),
                    device_class: None,
                    icon: None,
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class: None,
                unit_of_measurement: None,
                json_attributes_topic: None,
            },
            value: value.into(),
        }
    }
}

/// Resolve the exact string a capability publishes to Home Assistant.
///
/// Lifted out of `CapabilitySensor::notify_state` so the *dispatch* is
/// testable, not just its pieces. Testing `scalar_state_value` alone proves
/// the helper works while saying nothing about whether anything calls it --
/// reverting the default arm to `cap_state.to_string()` left a suite of
/// helper-only tests fully green, which is the fake-coverage shape this
/// project has been bitten by before.
///
/// `target_scale` is resolved by the caller because reading it is async and
/// this needs to stay a plain function.
fn capability_state_value(
    instance_name: &str,
    cap_state: &JsonValue,
    quirk: Option<&Quirk>,
    target_scale: TemperatureUnits,
) -> String {
    match instance_name {
        "sensorTemperature" => {
            let units = quirk
                .and_then(|q| q.platform_temperature_sensor_units)
                .unwrap_or(TemperatureUnits::Fahrenheit);

            match cap_state
                .pointer("/value")
                .and_then(|v| v.as_f64())
                .map(|v| TemperatureValue::new(v, units))
            {
                Some(v) => {
                    let value = v.as_unit(target_scale).value();
                    format!("{value:.2}")
                }
                None => "".to_string(),
            }
        }
        "sensorHumidity" => {
            let units = quirk
                .and_then(|q| q.platform_humidity_sensor_units)
                .unwrap_or(HumidityUnits::RelativePercent);
            match cap_state
                .pointer("/value")
                .and_then(|v| v.as_f64())
                .map(|v| units.from_reading_to_relative_percent(v))
            {
                Some(v) => format!("{v:.2}"),
                None => "".to_string(),
            }
        }
        _ => scalar_state_value(cap_state),
    }
}

/// What Home Assistant reads as "this numeric sensor has no current value".
///
/// Publishing this clears a stale reading without adding an invalid sample to
/// long-term statistics. An empty payload would simply be ignored, leaving the
/// previous value in place.
const UNKNOWN_MEASUREMENT: &str = "None";

/// Whether a value must be withheld from a statistics sensor.
///
/// A `state_class` sensor is a recorder source: Home Assistant rejects a
/// non-numeric state and logs it on every statistics cycle. The scalar
/// fallback deliberately publishes the whole object for a shape it does not
/// recognise, which is right for a plain diagnostic and wrong here.
///
/// Extracted rather than left inline in `notify_state`, which needs a live
/// broker and so cannot be tested -- the same reason `capability_state_value`
/// was pulled out.
fn should_skip_measurement(state_class: Option<StateClass>, value: &str) -> bool {
    if state_class.is_none() {
        return false;
    }
    // `f64: FromStr` accepts "NaN", "inf" and "infinity" -- precisely the
    // values Home Assistant's recorder rejects hardest -- so parsing alone is
    // not the test. Finiteness is.
    !value.parse::<f64>().is_ok_and(f64::is_finite)
}

/// Publish the scalar a capability carries, not the JSON wrapper around it.
///
/// Govee's Platform API reports property state as `{"value": 6}`. Publishing
/// that verbatim gives Home Assistant the literal string `{"value":6}` for an
/// entity it expects to be a number, which is why `airQuality` and
/// `filterLifeTime` have been unusable without a hand-written `value_template`
/// (upstream wez/govee2mqtt#369, #510, #667).
///
/// Anything that is not a scalar under `/value` -- a nested `workMode` struct,
/// a null, or a shape we do not recognise -- falls back to the whole object, so
/// an unfamiliar capability still shows *something* rather than going blank.
fn scalar_state_value(state: &JsonValue) -> String {
    match state.pointer("/value") {
        Some(JsonValue::String(s)) => s.clone(),
        Some(v @ JsonValue::Number(_)) | Some(v @ JsonValue::Bool(_)) => v.to_string(),
        _ => state.to_string(),
    }
}

#[derive(Clone)]
pub struct CapabilitySensor {
    sensor: SensorConfig,
    device_id: String,
    state: StateHandle,
    instance_name: String,
}

impl CapabilitySensor {
    pub async fn new(
        device: &ServiceDevice,
        state: &StateHandle,
        instance: &DeviceCapability,
    ) -> anyhow::Result<Self> {
        let unique_id = format!(
            "sensor-{id}-{inst}",
            id = topic_safe_id(device),
            inst = topic_safe_string(&instance.instance)
        );

        let unit_of_measurement = match instance.instance.as_str() {
            "sensorTemperature" => Some(state.get_temperature_scale().await.unit_of_measurement()),
            "sensorHumidity" => Some("%"),
            // Deliberately no unit for filterLifeTime. The instance name says
            // *time*, the one live H7124 reading was `100`, and nothing in the
            // repo pins the scale -- so `%` would be the same unverified claim
            // the airQuality arm below refuses to make. It matters more here:
            // `state_class: Measurement` makes this a long-term-statistics
            // source, and a wrong unit is written into HA's statistics tables
            // and needs a manual purge to correct.
            _ => None,
        };

        let device_class = match instance.instance.as_str() {
            "sensorTemperature" => Some(DEVICE_CLASS_TEMPERATURE),
            "sensorHumidity" => Some(DEVICE_CLASS_HUMIDITY),
            // Deliberately no `aqi` device class for airQuality: Govee reports a
            // vendor-specific index, and nobody has confirmed how it maps onto a
            // standard AQI scale (upstream wez/govee2mqtt#369). Claiming the class
            // would assert a mapping we have not verified.
            _ => None,
        };

        let state_class = match instance.instance.as_str() {
            "sensorTemperature" | "sensorHumidity" | "airQuality" | "filterLifeTime" => {
                Some(StateClass::Measurement)
            }
            _ => None,
        };

        let name = match instance.instance.as_str() {
            "sensorTemperature" => "Temperature".to_string(),
            "sensorHumidity" => "Humidity".to_string(),
            "online" => "Connected to Govee Cloud".to_string(),
            "airQuality" => "Air Quality".to_string(),
            "filterLifeTime" => "Filter Life".to_string(),
            _ => instance.instance.to_string(),
        };

        let icon = match instance.instance.as_str() {
            "airQuality" => Some("mdi:air-purifier".to_string()),
            "filterLifeTime" => Some("mdi:air-filter".to_string()),
            _ => None,
        };

        // Air quality is the reading a purifier owner actually looks at, so it
        // belongs on the device card rather than buried under Diagnostics.
        // Everything else here stays diagnostic -- including filter life, which
        // is consumable wear and is conventionally filed that way in HA.
        let entity_category = match instance.instance.as_str() {
            "airQuality" => None,
            _ => Some("diagnostic".to_string()),
        };

        Ok(Self {
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some(name),
                    entity_category,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class,
                    icon,
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class,
                unit_of_measurement,
                json_attributes_topic: None,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
            instance_name: instance.instance.to_string(),
        })
    }
}

#[async_trait]
impl EntityInstance for CapabilitySensor {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        let quirk = device.resolve_quirk();

        if let Some(cap) = device.get_state_capability_by_instance(&self.instance_name) {
            let value = capability_state_value(
                &self.instance_name,
                &cap.state,
                quirk.as_ref(),
                self.state.get_temperature_scale().await.into(),
            );

            // A `state_class` sensor is a statistics source: Home Assistant's
            // recorder rejects a non-numeric state and logs it on every
            // statistics cycle. The scalar fallback deliberately publishes the
            // whole object for a shape it does not recognise, which is the
            // right answer for a plain diagnostic and the wrong one here.
            if should_skip_measurement(self.sensor.state_class, &value) {
                // Publish `None` rather than nothing. Home Assistant reads it
                // as "unknown" on a numeric sensor, which clears the previous
                // reading without contributing an invalid statistics sample.
                // Skipping the publish instead leaves the last good value on
                // screen indefinitely, which is a worse lie than "unknown".
                // An empty string would be ignored outright.
                // Data is being dropped, not merely reformatted: at the
                // default `RUST_LOG=govee=info` a trace line is invisible, and
                // the user sees a sensor that never updates with no reason
                // given anywhere.
                log::warn!(
                    "{instance} reported {value:?}, which is not a finite \
                     number; reporting the measurement as unknown rather than \
                     feeding the recorder a value it will reject",
                    instance = self.instance_name
                );
                return self.sensor.notify_state(client, UNKNOWN_MEASUREMENT).await;
            }

            return self.sensor.notify_state(client, &value).await;
        }
        log::trace!(
            "CapabilitySensor::notify_state: didn't find state for {device} {instance}",
            instance = self.instance_name
        );
        Ok(())
    }
}

/// The Status sensor's state ("Available", "Missing" or "Unknown") and its attribute block.
///
/// Every device-state projection carries an `updated` stamp that moves on each poll. Left in
/// the attributes, it made Home Assistant record a new state row (with the whole 2-6 KB block)
/// every 20-30 seconds for a device whose content had not changed. The stamps stay out of the
/// attributes so the block only changes when the device's real state does; the summary still
/// reads `updated`, so Available/Missing keeps its meaning.
fn status_report(device: &ServiceDevice, now: DateTime<Utc>) -> (String, serde_json::Value) {
    let device_state = device.device_state();

    let threshold = *POLL_INTERVAL + chrono::Duration::seconds(30);

    let summary = match &device_state {
        Some(state) => {
            if now - state.updated > threshold {
                "Missing".to_string()
            } else {
                "Available".to_string()
            }
        }
        None => "Unknown".to_string(),
    };

    let mut attributes = json!({
        "iot": device.compute_iot_device_state(),
        "lan": device.compute_lan_device_state(),
        "http": device.compute_http_device_state(),
        "platform_metadata": &device.http_device_info,
        "platform_state": &device.http_device_state,
        "overall": device_state,
    });

    for projection in ["iot", "lan", "http", "overall"] {
        if let Some(fields) = attributes
            .get_mut(projection)
            .and_then(|value| value.as_object_mut())
        {
            fields.remove("updated");
        }
    }

    (summary, attributes)
}

pub struct DeviceStatusDiagnostic {
    sensor: SensorConfig,
    device_id: String,
    state: StateHandle,
}

impl DeviceStatusDiagnostic {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!("sensor-{id}-gv2mqtt-status", id = topic_safe_id(device),);

        Self {
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Status".to_string()),
                    entity_category: Some("diagnostic".to_string()),
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: None,
                    icon: None,
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class: None,
                json_attributes_topic: Some(format!("gv2mqtt/sensor/{unique_id}/attributes")),
                unit_of_measurement: None,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for DeviceStatusDiagnostic {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        let (summary, attributes) = status_report(&device, Utc::now());

        self.sensor.notify_state(client, &summary).await?;
        if let Some(topic) = &self.sensor.json_attributes_topic {
            client.publish_obj(topic, attributes).await?;
        }
        Ok(())
    }
}

pub struct SceneInfoSensor {
    sensor: SensorConfig,
    device_id: String,
    device_topic_id: String,
    state: StateHandle,
}

impl SceneInfoSensor {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!("sensor-{id}-gv2mqtt-scene-info", id = topic_safe_id(device));

        Self {
            device_topic_id: topic_safe_id(device),
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Scene Info".to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: None,
                    icon: Some("mdi:palette".to_string()),
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class: None,
                json_attributes_topic: Some(format!("gv2mqtt/sensor/{unique_id}/attributes")),
                unit_of_measurement: None,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for SceneInfoSensor {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await?;

        // Publish the scene catalog as a retained MQTT message whenever this
        // config goes out (registration, or first announcement at runtime),
        // not on every state change. HA automations can subscribe to it.
        if let Some(device) = self.state.device_by_id(&self.device_id).await {
            let catalog = self
                .state
                .device_list_scenes_categorized(&device)
                .await
                .unwrap_or_default();
            // This topic is not sent again when the DIY scenes are back, so a catalog
            // without them must not replace a complete one that is retained there.
            let device = self.state.device_by_id(&self.device_id).await;
            let lacks_diy = device.is_some_and(|device| device.scene_catalog_lacks_diy());
            if !catalog.is_empty() && !lacks_diy {
                let catalog_topic = format!("gv2mqtt/{}/scene-catalog", self.device_topic_id);
                if let Err(err) = client.publish_obj_retained(&catalog_topic, &catalog).await {
                    log::warn!("Failed to publish scene catalog: {err:#}");
                }
            }
        }

        Ok(())
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            return Ok(());
        };

        let active = device.active_scene_name();
        let scene_name = active.unwrap_or("None").to_string();

        let catalog = self
            .state
            .device_list_scenes_categorized(&device)
            .await
            .unwrap_or_default();

        // Build flat ordered list (entry + category) for index + thumbnail/hint lookup
        let flat: Vec<_> = catalog
            .iter()
            .flat_map(|cat| cat.scenes.iter().map(move |s| (s, cat.name.as_str())))
            .collect();

        // Only resolve an index when a scene is actually active; never match the
        // "None" sentinel against the catalog (a scene literally named "None" must
        // not look active when nothing is playing).
        let current_idx = active.and_then(|name| {
            flat.iter()
                .position(|(s, _)| s.name.eq_ignore_ascii_case(name))
        });

        // Keep `scene_name`, `category`, `index`, `total`, `next_scene`, `prev_scene`
        // exactly as before — existing HA automations, templates, and the user's
        // dashboard consume them. The new fields further down are strictly additive.
        let (category, index, next_scene, prev_scene) = if let Some(idx) = current_idx {
            let total = flat.len();
            let next_idx = (idx + 1) % total;
            let prev_idx = if idx == 0 { total - 1 } else { idx - 1 };
            (
                flat[idx].1.to_string(),
                idx,
                flat[next_idx].0.name.clone(),
                flat[prev_idx].0.name.clone(),
            )
        } else {
            let next = flat
                .first()
                .map(|(s, _)| s.name.clone())
                .unwrap_or_default();
            let prev = flat.last().map(|(s, _)| s.name.clone()).unwrap_or_default();
            ("Unknown".to_string(), 0, next, prev)
        };

        // Additive, render-ready fields for the v2 Scene Deck card. We publish data,
        // not UI strings — the card composes its display copy from `has_active_scene`,
        // `scene_name`, and `is_on`.
        let has_active_scene = active.is_some();
        let thumbnail = current_idx
            .and_then(|idx| flat[idx].0.icon_urls.first().cloned())
            .unwrap_or_default();
        let hint = current_idx
            .and_then(|idx| flat[idx].0.hint.clone())
            .unwrap_or_default();
        // Mirror the light entity's on/off semantics (see light.rs) so the card and the
        // light entity never disagree: an absent `light_on` (or no device state yet)
        // means "light off". Always a bool so consumers never see JSON null.
        let is_on = device
            .device_state()
            .and_then(|s| s.light_on)
            .unwrap_or(false);

        let attributes = json!({
            // existing contract — unchanged
            "scene_name": scene_name,
            "category": category,
            "index": index,
            "total": flat.len(),
            "next_scene": next_scene,
            "prev_scene": prev_scene,
            // additive
            "has_active_scene": has_active_scene,
            "thumbnail": thumbnail,
            "hint": hint,
            "is_on": is_on,
        });

        self.sensor.notify_state(client, &scene_name).await?;
        if let Some(topic) = &self.sensor.json_attributes_topic {
            client.publish_obj(topic, attributes).await?;
        }
        Ok(())
    }
}

/// What the rice cooker Program sensor publishes for a device, if anything.
///
/// The H7180 only reports on its account IoT topic while it is used, so
/// after a bridge restart `rice_cooker_program` is `None` until the next
/// report. An unknown program must not be published as an empty state:
/// it overwrites the value Home Assistant still holds, and a dashboard
/// card that treats any state other than Standby as cooking then shows a
/// cook in progress. `None` means "nothing to say", so the last published
/// value stays.
#[derive(Debug, PartialEq)]
struct RiceCookerProgramReport {
    state: Option<String>,
    attributes: Option<serde_json::Value>,
}

fn rice_cooker_program_report(device: &ServiceDevice) -> RiceCookerProgramReport {
    // Keep Warm is program 0 in phase 8, so the name depends on the phase too.
    let state = device
        .rice_cooker_program
        .map(|program| crate::ble::rice_cooker_state_name(program, device.rice_cooker_phase));

    // The attribute block is all-null until something is reported; publishing
    // that would blank the attributes Home Assistant already holds.
    let attributes = (device.rice_cooker_program.is_some() || device.rice_cooker_params.is_some())
        .then(|| {
            let params_hex = device.rice_cooker_params.as_ref().map(|p| {
                p.params
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            json!({
                "program": device.rice_cooker_program,
                "phase": device.rice_cooker_phase,
                "params_program": device.rice_cooker_params.as_ref().map(|p| p.program),
                "params_hex": params_hex,
                "set_temperature_centi_fahrenheit": device
                    .rice_cooker_params
                    .as_ref()
                    .and_then(|p| p.set_temperature_centi_fahrenheit()),
                "keep_warm_duration_minutes": device
                    .rice_cooker_params
                    .as_ref()
                    .and_then(|p| p.keep_warm_duration_minutes()),
                "scheduled_finish_in_minutes": device
                    .rice_cooker_params
                    .as_ref()
                    .and_then(|p| p.scheduled_finish_in_minutes()),
            })
        });

    RiceCookerProgramReport { state, attributes }
}

/// The rice cooker's active program, decoded from the `AA 05 00` /
/// `AA 19` report frames on the account IoT topic (see the rice
/// cooker codecs in ble.rs for the capture evidence). The state is the
/// program's name, or `Keep Warm` for program 0 in phase 8; an id with no
/// known name reads `Program <id>`. The
/// keep-warm duration and delayed finish ride along as attributes, together
/// with the raw parameter block so protocol work can continue from live
/// state.
pub struct RiceCookerProgramSensor {
    sensor: SensorConfig,
    device_id: String,
    state: StateHandle,
}

impl RiceCookerProgramSensor {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!(
            "sensor-{id}-gv2mqtt-cooker-program",
            id = topic_safe_id(device)
        );

        Self {
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Program".to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: None,
                    icon: Some("mdi:pot-steam".to_string()),
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class: None,
                json_attributes_topic: Some(format!("gv2mqtt/sensor/{unique_id}/attributes")),
                unit_of_measurement: None,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for RiceCookerProgramSensor {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        let report = rice_cooker_program_report(&device);
        if report.state.is_none() && report.attributes.is_none() {
            log::debug!(
                "Rice cooker {} has reported no program since the bridge started; \
                 publishing nothing",
                self.device_id
            );
            return Ok(());
        }

        if let Some(value) = &report.state {
            self.sensor.notify_state(client, value).await?;
        }
        if let (Some(topic), Some(attributes)) =
            (&self.sensor.json_attributes_topic, report.attributes)
        {
            client.publish_obj(topic, attributes).await?;
        }
        Ok(())
    }
}

/// The Set Temperature state to publish, or `None` when there is nothing to say.
///
/// `None` means no parameter block has arrived since the bridge started (the
/// cooker only reports when used): the last published value stays, rather than
/// being overwritten. A block that did arrive but whose program has no known
/// temperature field (or whose temperature is implausible) publishes the
/// unknown measurement, so a stale temperature from another program is not
/// left standing. An empty payload would not do that: Home Assistant ignores
/// an empty state on a numeric sensor.
fn rice_cooker_set_temperature_state(
    device: &ServiceDevice,
    scale: crate::temperature::TemperatureScale,
) -> Option<String> {
    let params = device.rice_cooker_params.as_ref()?;
    Some(match params.set_temperature_centi_fahrenheit() {
        Some(centi_f) => {
            let temperature =
                TemperatureValue::new(f64::from(centi_f) / 100.0, TemperatureUnits::Fahrenheit);
            format!("{:.2}", temperature.as_unit(scale.into()).value())
        }
        None => UNKNOWN_MEASUREMENT.to_string(),
    })
}

/// The set temperature of the rice cooker's current (or most recent)
/// program. The device reports hundredths of a degree Fahrenheit;
/// this converts to the service's configured temperature scale, the
/// same way the Platform API temperature sensors do.
pub struct RiceCookerSetTemperatureSensor {
    sensor: SensorConfig,
    device_id: String,
    state: StateHandle,
}

impl RiceCookerSetTemperatureSensor {
    pub async fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!(
            "sensor-{id}-gv2mqtt-cooker-set-temperature",
            id = topic_safe_id(device)
        );

        Self {
            sensor: SensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Set Temperature".to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: Some(DEVICE_CLASS_TEMPERATURE),
                    icon: None,
                },
                state_topic: format!("gv2mqtt/sensor/{unique_id}/state"),
                state_class: Some(StateClass::Measurement),
                json_attributes_topic: None,
                unit_of_measurement: Some(
                    state.get_temperature_scale().await.unit_of_measurement(),
                ),
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for RiceCookerSetTemperatureSensor {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("sensor", &self.sensor.base, &self.sensor)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        let scale = self.state.get_temperature_scale().await;
        let Some(value) = rice_cooker_set_temperature_state(&device, scale) else {
            log::debug!(
                "Rice cooker {} has reported no program parameters since the bridge started; \
                 publishing nothing",
                self.device_id
            );
            return Ok(());
        };

        self.sensor.notify_state(client, &value).await
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::lan_api::{DeviceColor, DeviceStatus as LanDeviceStatus};
    use crate::platform_api::DeviceCapabilityKind;
    use crate::service::state::State as ServiceState;
    use crate::temperature::TemperatureScale;
    use std::sync::Arc;

    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
    const SKU: &str = "H7121";

    fn test_device() -> ServiceDevice {
        ServiceDevice::new(SKU, DEVICE_ID)
    }

    fn empty_state() -> StateHandle {
        Arc::new(ServiceState::new())
    }

    fn property(instance: &str) -> DeviceCapability {
        DeviceCapability {
            kind: DeviceCapabilityKind::Property,
            instance: instance.to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        }
    }

    async fn discovery_payload_for(instance: &str) -> serde_json::Value {
        let entity = CapabilitySensor::new(&test_device(), &empty_state(), &property(instance))
            .await
            .expect("capability sensor is constructible");
        serde_json::to_value(&entity.sensor).expect("SensorConfig serializes")
    }

    /// A `state_class` sensor feeds Home Assistant's recorder, which rejects a
    /// non-numeric state and logs it on every statistics cycle. The scalar
    /// fallback still publishes a whole object for a shape it does not
    /// recognise, so such a value has to be withheld rather than published.
    #[test]
    fn non_numeric_values_are_withheld_from_measurement_sensors() {
        // airQuality carries a state_class, and `{}` is exactly what
        // `capability_state_value` produces for an unrecognised shape.
        assert!(should_skip_measurement(Some(StateClass::Measurement), "{}"));
        assert!(should_skip_measurement(
            Some(StateClass::Measurement),
            "{\"value\":null}"
        ));
        assert!(should_skip_measurement(Some(StateClass::Measurement), ""));

        // Numbers are fine, including the decimals temperature publishes.
        assert!(!should_skip_measurement(Some(StateClass::Measurement), "6"));

        // `f64::from_str` accepts these; Home Assistant's recorder does not.
        for non_finite in ["NaN", "inf", "-inf", "infinity"] {
            assert!(
                should_skip_measurement(Some(StateClass::Measurement), non_finite),
                "{non_finite} parses as f64 but is not a usable statistic"
            );
        }
        assert!(!should_skip_measurement(
            Some(StateClass::Measurement),
            "-5.83"
        ));

        // A plain diagnostic has no state_class and no recorder to upset, so
        // the object fallback must still reach Home Assistant.
        assert!(!should_skip_measurement(None, "{}"));
        assert!(!should_skip_measurement(None, "anything"));

        // The sentinel is what HA reads as "unknown" on a numeric sensor.
        // An empty payload would be ignored, leaving the stale value on screen.
        assert_eq!(UNKNOWN_MEASUREMENT, "None");
        assert!(!UNKNOWN_MEASUREMENT.is_empty());
    }

    /// A withheld measurement is reported as unknown, not silently dropped.
    ///
    /// Publishing nothing leaves the last good reading on screen forever,
    /// which is a worse lie than "unknown". An empty payload would be ignored
    /// by Home Assistant for the same reason. Raised by CodeRabbit on PR #56.
    #[test]
    fn a_withheld_measurement_is_cleared_not_left_stale() {
        assert_eq!(
            UNKNOWN_MEASUREMENT, "None",
            "Home Assistant reads this as unknown on a numeric sensor"
        );
        assert!(
            !UNKNOWN_MEASUREMENT.is_empty(),
            "an empty payload is ignored, leaving the stale value in place"
        );
        // And it must not itself look like a finite number, or it would be
        // published as a statistic.
        assert!(should_skip_measurement(
            Some(StateClass::Measurement),
            UNKNOWN_MEASUREMENT
        ));
    }

    /// Drives the real dispatch, not just the helper. Mutation-checked:
    /// reverting the default arm to `cap_state.to_string()` turns this red,
    /// which the helper-only tests below do NOT do.
    #[test]
    fn notify_dispatch_publishes_scalars_for_purifier_properties() {
        let scale = TemperatureUnits::Celsius;

        assert_eq!(
            capability_state_value("airQuality", &json!({"value": 6}), None, scale),
            "6"
        );
        assert_eq!(
            capability_state_value("filterLifeTime", &json!({"value": 78}), None, scale),
            "78"
        );
        assert_eq!(
            capability_state_value("online", &json!({"value": true}), None, scale),
            "true"
        );
        assert_eq!(
            capability_state_value("somethingNovel", &json!({"value": 3}), None, scale),
            "3"
        );
    }

    /// The two instances with bespoke arms keep their own formatting -- the
    /// extraction must not have folded them into the scalar path, which would
    /// publish a bare "21.5" and skip the unit conversion entirely.
    ///
    /// With no quirk the SOURCE units default to Fahrenheit (see the
    /// `unwrap_or` in `capability_state_value`), so 21.5 is 21.5 F. Asserting
    /// both directions pins that default: it is the reason a device without a
    /// `platform_temperature_sensor_units` quirk can report nonsense if Govee
    /// actually sent Celsius.
    #[test]
    fn notify_dispatch_keeps_temperature_and_humidity_formatting() {
        // 21.5 F -> F is the identity, and still gets 2-decimal formatting.
        assert_eq!(
            capability_state_value(
                "sensorTemperature",
                &json!({"value": 21.5}),
                None,
                TemperatureUnits::Fahrenheit
            ),
            "21.50"
        );
        // 21.5 F -> C actually converts: (21.5 - 32) * 5 / 9 = -5.833...
        assert_eq!(
            capability_state_value(
                "sensorTemperature",
                &json!({"value": 21.5}),
                None,
                TemperatureUnits::Celsius
            ),
            "-5.83"
        );
        // Humidity has no scale conversion, but keeps the same 2-decimal shape.
        assert_eq!(
            capability_state_value(
                "sensorHumidity",
                &json!({"value": 44.0}),
                None,
                TemperatureUnits::Celsius
            ),
            "44.00"
        );
    }

    /// A missing reading yields an empty string on the bespoke arms, but the
    /// scalar path falls back to the object. Pinning both so the extraction
    /// cannot quietly unify them.
    #[test]
    fn notify_dispatch_handles_absent_readings_per_arm() {
        let scale = TemperatureUnits::Celsius;
        assert_eq!(
            capability_state_value("sensorTemperature", &json!({}), None, scale),
            ""
        );
        assert_eq!(
            capability_state_value("sensorHumidity", &json!({}), None, scale),
            ""
        );
        assert_eq!(
            capability_state_value("airQuality", &json!({}), None, scale),
            "{}"
        );
    }

    /// The whole point of the change: Govee wraps property readings in
    /// `{"value": N}`, and Home Assistant wants the bare `N`.
    #[test]
    fn scalar_value_is_unwrapped_from_the_govee_envelope() {
        assert_eq!(scalar_state_value(&json!({"value": 6})), "6");
        assert_eq!(scalar_state_value(&json!({"value": 100})), "100");
        assert_eq!(scalar_state_value(&json!({"value": 78.5})), "78.5");
        assert_eq!(scalar_state_value(&json!({"value": false})), "false");
        assert_eq!(scalar_state_value(&json!({"value": "Auto"})), "Auto");
    }

    /// A string comes back unquoted. `Value::to_string()` on a JSON string
    /// keeps the quotes, which would surface in HA as `"Auto"` rather than
    /// `Auto`, so the String arm cannot be folded into the numeric one.
    #[test]
    fn string_values_are_published_without_json_quotes() {
        let published = scalar_state_value(&json!({"value": "Auto"}));
        assert!(
            !published.contains('"'),
            "string state must not carry JSON quotes: {published}"
        );
    }

    /// Anything we do not recognise still shows *something*. A nested struct
    /// (`workMode` is the real case) has no scalar at `/value`, so the whole
    /// object is published rather than a blank sensor.
    #[test]
    fn non_scalar_and_missing_values_fall_back_to_the_whole_object() {
        let nested = json!({"value": {"workMode": 3, "modeValue": 9}});
        assert_eq!(scalar_state_value(&nested), nested.to_string());

        let no_value_key = json!({"other": 1});
        assert_eq!(scalar_state_value(&no_value_key), no_value_key.to_string());

        let null_value = json!({ "value": null });
        assert_eq!(scalar_state_value(&null_value), null_value.to_string());

        let not_an_object = json!(5);
        assert_eq!(scalar_state_value(&not_an_object), "5");
    }

    /// Air quality is what a purifier owner opens the app to look at, so it
    /// gets the device card. `entity_category` must be ABSENT, not empty --
    /// HA files any diagnostic-categorised entity away from the main card.
    #[tokio::test]
    async fn air_quality_is_a_primary_measurement() {
        let json = discovery_payload_for("airQuality").await;

        assert!(
            json.get("entity_category").is_none(),
            "airQuality belongs on the device card, not under Diagnostics: {json}"
        );
        assert_eq!(json["name"], "Air Quality");
        assert_eq!(json["state_class"], "measurement");
        assert_eq!(json["icon"], "mdi:air-purifier");
        assert!(
            json.get("unit_of_measurement").is_none(),
            "Govee's air-quality index has no confirmed unit; claiming one would \
             assert a mapping we have not verified: {json}"
        );
        assert!(
            json.get("device_class").is_none(),
            "no `aqi` device class until the Govee index is mapped to a real AQI scale: {json}"
        );
    }

    /// Filter life is consumable wear. HA convention files that as a
    /// diagnostic, so unlike air quality it deliberately stays off the card.
    #[tokio::test]
    async fn filter_life_is_a_diagnostic_percentage() {
        let json = discovery_payload_for("filterLifeTime").await;

        assert_eq!(json["entity_category"], "diagnostic");
        assert_eq!(json["name"], "Filter Life");
        assert_eq!(json["state_class"], "measurement");
        assert_eq!(json["icon"], "mdi:air-filter");
        assert!(
            json.get("unit_of_measurement").is_none(),
            "the instance name says *time* and no live reading pins the scale, \
             so claiming `%` would be the same unverified assertion the \
             airQuality arm refuses to make -- and a wrong unit on a \
             statistics source needs a manual purge to correct: {json}"
        );
    }

    /// Regression guard: the new arms must not reclassify every other
    /// `Property` capability the bridge already exposes.
    #[tokio::test]
    async fn unrecognised_properties_keep_their_diagnostic_defaults() {
        let json = discovery_payload_for("somethingNovel").await;

        assert_eq!(json["entity_category"], "diagnostic");
        assert_eq!(json["name"], "somethingNovel");
        assert!(json.get("state_class").is_none(), "{json}");
        assert!(json.get("unit_of_measurement").is_none(), "{json}");
        assert!(json.get("icon").is_none(), "{json}");
        assert!(json.get("device_class").is_none(), "{json}");
    }

    /// Regression guard for the two instances that already had bespoke
    /// handling before this change.
    #[tokio::test]
    async fn temperature_and_humidity_metadata_is_unchanged() {
        let humidity = discovery_payload_for("sensorHumidity").await;
        assert_eq!(humidity["entity_category"], "diagnostic");
        assert_eq!(humidity["name"], "Humidity");
        assert_eq!(humidity["unit_of_measurement"], "%");
        assert_eq!(humidity["state_class"], "measurement");
        assert_eq!(humidity["device_class"], DEVICE_CLASS_HUMIDITY);

        let temperature = discovery_payload_for("sensorTemperature").await;
        assert_eq!(temperature["entity_category"], "diagnostic");
        assert_eq!(temperature["name"], "Temperature");
        assert_eq!(temperature["state_class"], "measurement");
        assert_eq!(temperature["device_class"], DEVICE_CLASS_TEMPERATURE);
    }

    fn cooker() -> ServiceDevice {
        ServiceDevice::new("H7180", "16:03:AA:BB:CC:DD:EE:FF")
    }

    /// Program 3 block of the 07:10:32 capture: set temperature 113.00 F (45 C).
    fn program_3_params() -> crate::ble::NotifyRiceCookerProgramParams {
        crate::ble::NotifyRiceCookerProgramParams {
            program: 3,
            params: [
                0x00, 0x46, 0x00, 0x00, 0x01, 0x2C, 0x24, 0x02, 0xD0, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x01, 0x00,
            ],
        }
    }

    /// A bridge restart leaves the cooker with no program until it is used again.
    /// That must publish nothing, not an empty state over the value Home Assistant holds.
    #[test]
    fn unknown_program_publishes_nothing() {
        let report = rice_cooker_program_report(&cooker());
        assert_eq!(report.state, None);
        assert_eq!(report.attributes, None);
    }

    /// Keep Warm arrives as program 0 with phase 8. It is a real state the cooker
    /// is in, so the Program sensor names it instead of reading Standby.
    #[test]
    fn keep_warm_is_named_not_standby() {
        let mut device = cooker();
        device.set_rice_cooker_program_phase(0, 8);
        let report = rice_cooker_program_report(&device);
        assert_eq!(report.state.as_deref(), Some("Keep Warm"));
        let attributes = report.attributes.expect("attributes with a known program");
        assert_eq!(attributes["program"], 0);
        assert_eq!(attributes["phase"], 8);
    }

    /// Steam finishes into Keep Warm, and cancelling it returns to Standby.
    #[test]
    fn program_end_to_keep_warm_to_standby() {
        let mut device = cooker();
        let states = [
            ((3, 1), "Steam"),
            ((3, 8), "Steam"),
            ((0, 8), "Keep Warm"),
            ((0, 0), "Standby"),
        ];
        for ((program, phase), expected) in states {
            device.set_rice_cooker_program_phase(program, phase);
            let report = rice_cooker_program_report(&device);
            assert_eq!(report.state.as_deref(), Some(expected), "{program}/{phase}");
        }
    }

    #[test]
    fn standby_is_a_real_value_and_is_published() {
        let mut device = cooker();
        device.set_rice_cooker_program(0);
        let report = rice_cooker_program_report(&device);
        assert_eq!(report.state.as_deref(), Some("Standby"));
        let attributes = report.attributes.expect("attributes with a known program");
        assert_eq!(attributes["program"], 0);
    }

    /// A parameter block without a program still has content worth publishing as
    /// attributes, but no state is invented for the program.
    #[test]
    fn params_without_a_program_publish_attributes_only() {
        let mut device = cooker();
        device.set_rice_cooker_params(program_3_params());
        let report = rice_cooker_program_report(&device);
        assert_eq!(report.state, None);
        let attributes = report.attributes.expect("attributes from the params block");
        assert_eq!(attributes["params_program"], 3);
        assert_eq!(attributes["set_temperature_centi_fahrenheit"], 11300);
    }

    #[test]
    fn unknown_set_temperature_publishes_nothing() {
        let device = cooker();
        for scale in [TemperatureScale::Celsius, TemperatureScale::Fahrenheit] {
            assert_eq!(rice_cooker_set_temperature_state(&device, scale), None);
        }
    }

    #[test]
    fn known_set_temperature_is_converted_to_the_scale() {
        let mut device = cooker();
        device.set_rice_cooker_params(program_3_params());
        let celsius = rice_cooker_set_temperature_state(&device, TemperatureScale::Celsius);
        let fahrenheit = rice_cooker_set_temperature_state(&device, TemperatureScale::Fahrenheit);
        assert_eq!(celsius.as_deref(), Some("45.00"));
        assert_eq!(fahrenheit.as_deref(), Some("113.00"));
    }

    /// The cooker did report, but for a program whose temperature field is not known:
    /// the unknown measurement is published, so no stale temperature from another
    /// program is left up. It must not be an empty payload, which Home Assistant
    /// ignores on a numeric sensor.
    #[test]
    fn reported_block_without_a_known_temperature_still_clears_it() {
        let mut device = cooker();
        let mut params = program_3_params();
        params.program = 9;
        device.set_rice_cooker_params(params);
        for scale in [TemperatureScale::Celsius, TemperatureScale::Fahrenheit] {
            let shown = rice_cooker_set_temperature_state(&device, scale);
            assert_eq!(shown.as_deref(), Some(UNKNOWN_MEASUREMENT));
        }
    }

    /// A known layout whose temperature field holds a value outside the
    /// plausible window is not a reading either: it clears the previous one
    /// the same way.
    #[test]
    fn implausible_temperature_on_a_known_layout_is_published_as_unknown() {
        for raw in [[0x00, 0x10], [0xFF, 0xFF]] {
            let mut device = cooker();
            let mut params = program_3_params();
            params.params[5..7].copy_from_slice(&raw);
            device.set_rice_cooker_params(params);
            let shown = rice_cooker_set_temperature_state(&device, TemperatureScale::Celsius);
            assert_eq!(
                shown.as_deref(),
                Some(UNKNOWN_MEASUREMENT),
                "raw {raw:02X?}"
            );
        }
    }

    /// The `0x02D0` field read 720 in every program and halved to 360 when the
    /// keep-warm window was changed from 12 h to 6 h, so it is the keep-warm
    /// duration. Published as `duration_minutes` it would read as the cook
    /// time to a dashboard or an automation.
    #[test]
    fn the_duration_attribute_is_named_for_keep_warm() {
        let mut device = cooker();
        device.set_rice_cooker_params(program_3_params());
        let attributes = rice_cooker_program_report(&device)
            .attributes
            .expect("attributes from the params block");
        assert_eq!(attributes["keep_warm_duration_minutes"], 720);
        assert!(attributes.get("duration_minutes").is_none(), "{attributes}");
    }

    fn frame(brightness: u8) -> LanDeviceStatus {
        LanDeviceStatus {
            on: true,
            brightness,
            color: DeviceColor { r: 1, g: 2, b: 3 },
            color_temperature_kelvin: 0,
            mode: None,
        }
    }

    /// Two polls that report the same thing, a moment apart, must give the same attribute
    /// block: Home Assistant writes a state row whenever the attributes differ.
    #[test]
    fn repeated_poll_leaves_attributes_unchanged() {
        let mut device = ServiceDevice::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(frame(100));
        let (first_summary, first) = status_report(&device, Utc::now());
        let first_stamp = device.device_state().expect("lan state").updated;

        std::thread::sleep(std::time::Duration::from_millis(5));
        device.set_lan_device_status(frame(100));
        let (second_summary, second) = status_report(&device, Utc::now());
        let second_stamp = device.device_state().expect("lan state").updated;

        assert!(second_stamp > first_stamp, "the poll moved its own stamp");
        assert_eq!(first, second);
        assert_eq!(first_summary, "Available");
        assert_eq!(second_summary, "Available");
    }

    /// The stamps are gone from every projection, and nothing else is.
    #[test]
    fn attributes_carry_no_poll_stamp_but_keep_the_content() {
        let mut device = ServiceDevice::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(frame(100));
        let (_, attributes) = status_report(&device, Utc::now());

        for projection in ["iot", "lan", "http", "overall"] {
            if let Some(fields) = attributes[projection].as_object() {
                assert!(
                    !fields.contains_key("updated"),
                    "{projection} still has `updated`"
                );
            }
        }
        assert_eq!(attributes["lan"]["brightness"], 100);
        assert_eq!(attributes["lan"]["source"], "LAN API");
        assert_eq!(attributes["overall"]["brightness"], 100);
        assert!(attributes["iot"].is_null());
    }

    /// A real change in the device still changes the block, so the sensor still updates.
    #[test]
    fn real_change_still_changes_attributes() {
        let mut device = ServiceDevice::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(frame(100));
        let (_, before) = status_report(&device, Utc::now());

        device.set_lan_device_status(frame(40));
        let (_, after) = status_report(&device, Utc::now());

        assert_ne!(before, after);
        assert_eq!(after["overall"]["brightness"], 40);
    }

    /// The summary still follows the age of the last poll, although that stamp is no longer
    /// part of the attributes.
    #[test]
    fn summary_follows_the_age_of_the_last_poll() {
        let unknown = ServiceDevice::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        assert_eq!(status_report(&unknown, Utc::now()).0, "Unknown");

        let mut device = ServiceDevice::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        device.set_lan_device_status(frame(100));
        let polled = device.device_state().expect("lan state").updated;

        let within = polled + *POLL_INTERVAL;
        assert_eq!(status_report(&device, within).0, "Available");

        let beyond = polled + *POLL_INTERVAL + chrono::Duration::seconds(31);
        assert_eq!(status_report(&device, beyond).0, "Missing");
    }
}
