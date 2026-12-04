//! Home Assistant `fan` entity for Govee fans and air purifiers.
//!
//! Modelled on [`crate::hass_mqtt::humidifier`], which solves the same problem
//! for a different HA domain. Oscillation reuses the generic switch route and
//! presets reuse `set-work-mode`. Fan power keeps that same switch route except
//! on H7124, which needs its own handler to preserve the nightlight.
//! `set-percentage` handles the different speed shapes (see
//! [`crate::hass_mqtt::work_mode::SpeedAxis`]).
//!
//! <https://www.home-assistant.io/integrations/fan.mqtt/>

use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::command_routes::{
    instantiate_route, CommandTopic, FAN_COMMAND_ROUTE, FAN_SET_PERCENTAGE_ROUTE,
    SET_WORK_MODE_ROUTE, SWITCH_COMMAND_ROUTE,
};
use crate::hass_mqtt::instance::{discovery_config, DiscoveryConfig, EntityInstance};
use crate::hass_mqtt::work_mode::{ParsedWorkMode, SpeedAxis};
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{availability_topic, topic_safe_id, HassClient, IdParameter};
use crate::service::state::StateHandle;
use anyhow::{anyhow, Context};
use async_trait::async_trait;
use mosquitto_rs::router::{Params, Payload, State};
use serde::Serialize;
use serde_json::{json, Value as JsonValue};

/// The instance name Govee uses for a fan or purifier's oscillation toggle.
const OSCILLATION_INSTANCE: &str = "oscillationToggle";

/// Home Assistant's sentinel for "this axis has no value right now".
///
/// Published to whichever of percentage/preset is NOT currently in effect.
/// Govee's `workMode` is a single mutually-exclusive integer, but HA does not
/// clear one axis when the other is set (home-assistant/core#50435), so
/// without an explicit reset the entity reports a speed AND a preset at once.
const RESET_PAYLOAD: &str = "None";

/// HA reserves `speed_range_min - 1` for off. With `speed_range_min: 1` that
/// is 0, and the fan card publishes it when the user drags the slider to zero.
const SPEED_RANGE_MIN: u8 = 1;

/// One outbound state publish, carrying which axis it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FanPublish {
    Power(&'static str),
    Percentage(String),
    PresetMode(String),
}

/// <https://www.home-assistant.io/integrations/fan.mqtt/>
#[derive(Serialize, Clone, Debug)]
pub struct FanConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    /// Fan-only power, distinct from the device's generic master-power switch.
    pub command_topic: CommandTopic,
    pub state_topic: String,

    pub optimistic: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentage_command_topic: Option<CommandTopic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentage_state_topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_range_min: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_range_max: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_reset_percentage: Option<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_mode_command_topic: Option<CommandTopic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_mode_state_topic: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preset_modes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_reset_preset_mode: Option<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub oscillation_command_topic: Option<CommandTopic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oscillation_state_topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_oscillation_on: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_oscillation_off: Option<&'static str>,
}

#[derive(Clone)]
pub struct Fan {
    fan: FanConfig,
    state: StateHandle,
    device_id: String,
    /// Resolved once at discovery time so `notify_state` reads back ordinals
    /// with exactly the mapping the command topic advertises.
    axis: Option<SpeedAxis>,
}

impl Fan {
    /// Build the fan entity for a device, or `Ok(None)` when there is nothing
    /// controllable to expose.
    ///
    /// Missing or unparseable `workMode` metadata still yields an on/off-only
    /// fan when platform metadata and `powerSwitch` are present. Returning an
    /// error would cost the device its switch and sensors too, because
    /// `publish_device_discovery` drops the whole device's entity list when
    /// enumeration fails.
    /// Upstream wez/govee2mqtt#713 is exactly this case: an H1310 ceiling fan
    /// has a power toggle and no usable `workMode`, and must gain a working
    /// on/off fan rather than lose everything. `Ok(None)` is reserved for a
    /// missing platform description or missing power switch.
    pub async fn new(device: &ServiceDevice, state: &StateHandle) -> anyhow::Result<Option<Self>> {
        if !device.is_controllable()
            || !matches!(
                device.device_type(),
                crate::platform_api::DeviceType::Fan | crate::platform_api::DeviceType::AirPurifier
            )
        {
            return Ok(None);
        }
        let Some(info) = &device.http_device_info else {
            return Ok(None);
        };
        // Without a power switch there is no fan to speak of: HA requires
        // `command_topic`, and we have nothing to point it at.
        if info.capability_by_instance("powerSwitch").is_none() {
            return Ok(None);
        }

        let id = topic_safe_id(device);

        // Only H7124 changes fan-power semantics. Other models keep the
        // switch route so existing MQTT automations still reach master power.
        let command_topic = if fan_power_preserves_nightlight(device) {
            instantiate_route(FAN_COMMAND_ROUTE, &[("id", &id)])?
        } else {
            instantiate_route(
                SWITCH_COMMAND_ROUTE,
                &[("id", &id), ("instance", "powerSwitch")],
            )?
        };

        // A device whose workMode cannot be parsed still gets an on/off fan.
        let parsed = ParsedWorkMode::with_device(device).ok();
        let (axis, preset_modes) = match &parsed {
            Some(parsed) => {
                let controls = parsed.classify_fan_controls();
                let mut presets: Vec<String> = controls
                    .presets
                    .iter()
                    .map(|mode| mode.name.clone())
                    // Home Assistant rejects the ENTIRE fan payload when
                    // `preset_modes` contains `payload_reset_preset_mode`, and
                    // these names are raw vendor strings.
                    .filter(|name| name != RESET_PAYLOAD)
                    .collect();
                presets.sort();
                (controls.axis, presets)
            }
            None => (None, vec![]),
        };

        // `classify_fan_controls` already bounds the axis to this bridge's
        // discovery representation. Degrade
        // rather than error if that ever stops holding: an `Err` here would
        // propagate through `advise_hass_of_light_state`, which re-enumerates
        // on EVERY state change, costing the device not just its fan but every
        // entity it has -- permanently, not just at discovery.
        let axis = axis.filter(|axis| {
            let expressible = u8::try_from(axis.max_ordinal()).is_ok() && axis.max_ordinal() >= 2;
            if !expressible {
                log::warn!(
                    "{device} produced a {n}-step fan speed axis, which this \
                     bridge cannot advertise; falling back to a preset-only fan",
                    n = axis.max_ordinal()
                );
            }
            expressible
        });

        let (
            percentage_command_topic,
            percentage_state_topic,
            speed_range_max,
            payload_reset_percentage,
        ) = match &axis {
            Some(axis) => (
                Some(instantiate_route(FAN_SET_PERCENTAGE_ROUTE, &[("id", &id)])?),
                Some(format!("gv2mqtt/fan/{id}/notify-percentage")),
                Some(axis.speed_range_max()),
                Some(RESET_PAYLOAD),
            ),
            None => (None, None, None, None),
        };

        let (preset_mode_command_topic, preset_mode_state_topic, payload_reset_preset_mode) =
            if preset_modes.is_empty() {
                (None, None, None)
            } else {
                (
                    Some(instantiate_route(SET_WORK_MODE_ROUTE, &[("id", &id)])?),
                    Some(format!("gv2mqtt/fan/{id}/notify-preset-mode")),
                    Some(RESET_PAYLOAD),
                )
            };

        // Oscillation reuses the generic toggle route, which already handles
        // any capability instance. Only advertise it when the device has one:
        // HA renders the control unconditionally once the topic is present.
        let oscillates = info.capability_by_instance(OSCILLATION_INSTANCE).is_some();
        let (
            oscillation_command_topic,
            oscillation_state_topic,
            payload_oscillation_on,
            payload_oscillation_off,
        ) = if oscillates {
            (
                Some(instantiate_route(
                    SWITCH_COMMAND_ROUTE,
                    &[("id", &id), ("instance", OSCILLATION_INSTANCE)],
                )?),
                Some(format!("gv2mqtt/fan/{id}/notify-oscillation")),
                // `mqtt_switch_command` parses ON/OFF, not HA's
                // `oscillate_on`/`oscillate_off` defaults.
                Some("ON"),
                Some("OFF"),
            )
        } else {
            (None, None, None, None)
        };

        Ok(Some(Self {
            fan: FanConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    // The fan IS the device's primary control, so it takes the
                    // device name rather than adding a suffix.
                    name: None,
                    device_class: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: format!("gv2mqtt-{id}-fan"),
                    entity_category: None,
                    icon: None,
                },
                command_topic,
                state_topic: format!("gv2mqtt/fan/{id}/state"),
                // Only device observations update HA; accepting a publish does
                // not establish that Govee accepted the requested setting.
                optimistic: false,
                percentage_command_topic,
                percentage_state_topic,
                speed_range_min: speed_range_max.map(|_| SPEED_RANGE_MIN),
                speed_range_max,
                payload_reset_percentage,
                preset_mode_command_topic,
                preset_mode_state_topic,
                preset_modes,
                payload_reset_preset_mode,
                oscillation_command_topic,
                oscillation_state_topic,
                payload_oscillation_on,
                payload_oscillation_off,
            },
            state: state.clone(),
            device_id: device.id.to_string(),
            axis,
        }))
    }

    /// Which topics to publish, **in the order they must reach the broker**.
    ///
    /// Govee's `workMode` is one mutually-exclusive integer, so a device is
    /// either on a speed or in a preset, never both. Home Assistant does not
    /// clear one axis when the other is set (home-assistant/core#50435), so the
    /// inactive axis is explicitly reset -- and the reset is emitted BEFORE the
    /// live value, so HA never observes an instant where both are populated.
    ///
    /// Returned as a list rather than published inline so both the decision and
    /// the ordering are testable without a broker.
    fn state_publishes(
        &self,
        is_on: Option<bool>,
        reported: Option<(i64, Option<i64>)>,
        parsed: Option<&ParsedWorkMode>,
    ) -> Vec<FanPublish> {
        // No observation is not an OFF observation. Keep HA's state unknown
        // until a source reports power instead of publishing a fabricated OFF.
        let Some(is_on) = is_on else {
            return vec![];
        };

        let mut percentage = None;
        let mut preset = None;

        if is_on {
            if let Some((work_mode, mode_value)) = reported {
                percentage = self
                    .axis
                    .as_ref()
                    .and_then(|axis| axis.ordinal_for_state(work_mode, mode_value));

                if percentage.is_none() {
                    preset = parsed
                        .and_then(|parsed| {
                            parsed
                                .mode_for_value(&json!(work_mode))
                                .map(|mode| mode.name.clone())
                        })
                        // Publishing a preset that is not in `preset_modes`
                        // makes HA log an error on every single update.
                        .filter(|name| self.fan.preset_modes.contains(name));
                }
            }
        }

        let mut publishes = vec![FanPublish::Power(if is_on { "ON" } else { "OFF" })];

        if percentage.is_none() {
            publishes.push(FanPublish::Percentage(RESET_PAYLOAD.to_string()));
        }
        if preset.is_none() {
            publishes.push(FanPublish::PresetMode(RESET_PAYLOAD.to_string()));
        }
        if let Some(ordinal) = percentage {
            publishes.push(FanPublish::Percentage(ordinal.to_string()));
        }
        if let Some(name) = preset {
            publishes.push(FanPublish::PresetMode(name));
        }

        publishes
    }

    /// Map one publish onto the topic it belongs to.
    ///
    /// Separate from `notify_state` so the wiring is testable: swapping the
    /// percentage and preset topics here would be invisible to every
    /// `state_publishes` test, because none of them reach this mapping.
    fn topic_and_payload<'a>(&'a self, publish: &'a FanPublish) -> Option<(&'a str, &'a str)> {
        match publish {
            FanPublish::Power(payload) => Some((self.fan.state_topic.as_str(), payload)),
            FanPublish::Percentage(payload) => Some((
                self.fan.percentage_state_topic.as_deref()?,
                payload.as_str(),
            )),
            FanPublish::PresetMode(payload) => Some((
                self.fan.preset_mode_state_topic.as_deref()?,
                payload.as_str(),
            )),
        }
    }

    /// The reported `(workMode, modeValue)` pair, when the device has told us.
    fn reported_work_mode(device: &ServiceDevice) -> Option<(i64, Option<i64>)> {
        let cap = device.get_state_capability_by_instance("workMode")?;
        let work_mode = cap.state.pointer("/value/workMode")?.as_i64()?;
        let mode_value = cap
            .state
            .pointer("/value/modeValue")
            .and_then(|v| v.as_i64());
        Some((work_mode, mode_value))
    }
}

#[async_trait]
impl EntityInstance for Fan {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("fan", &self.fan.base, &self.fan)
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        let is_on = device.device_state().map(|state| state.on);
        let parsed = ParsedWorkMode::with_device(&device).ok();

        for publish in
            self.state_publishes(is_on, Self::reported_work_mode(&device), parsed.as_ref())
        {
            // An axis with no advertised state topic is skipped rather than
            // published to a topic Home Assistant never subscribed to.
            let Some((topic, payload)) = self.topic_and_payload(&publish) else {
                continue;
            };
            client.publish(topic, payload).await?;
        }

        if let Some(topic) = &self.fan.oscillation_state_topic {
            if let Some(cap) = device.get_state_capability_by_instance(OSCILLATION_INSTANCE) {
                if let Some(payload) = oscillation_payload(&cap.state) {
                    client.publish(topic, payload).await?;
                }
            }
        }

        Ok(())
    }
}

/// Govee reports a toggle as an integer; anything non-zero is on.
///
/// `None` when the capability carries no integer under `/value`, so a
/// malformed reading leaves the previous state rather than forcing "OFF".
fn oscillation_payload(cap_state: &JsonValue) -> Option<&'static str> {
    let value = cap_state.pointer("/value")?.as_i64()?;
    Some(if value != 0 { "ON" } else { "OFF" })
}

/// Resolve a Home Assistant fan percentage ordinal into a Govee work-mode
/// command.
///
/// Split out of the MQTT handler so the mapping is testable without a broker
/// or a live device.
pub fn fan_percentage_command(axis: &SpeedAxis, ordinal: i64) -> anyhow::Result<(i64, i64)> {
    anyhow::ensure!(
        ordinal > 0,
        "fan speed ordinal must be positive, got {ordinal}"
    );
    let ordinal = usize::try_from(ordinal)?;
    let (work_mode, mode_value) = axis.command_for_ordinal(ordinal).ok_or_else(|| {
        anyhow!(
            "fan speed ordinal {ordinal} is outside 1..={max}",
            max = axis.max_ordinal()
        )
    })?;

    Ok((work_mode, mode_value))
}

/// What an inbound percentage ordinal means for the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanSpeedAction {
    /// Home Assistant published `speed_range_min - 1`, i.e. the slider was
    /// dragged to zero. That is a power-off request, not an invalid speed.
    PowerOff,
    SetSpeed {
        work_mode: i64,
        mode_value: i64,
    },
}

/// Decide what an ordinal means, without needing a device or a broker.
///
/// Kept out of the MQTT handler so the 0-means-off rule is covered. Folded
/// into the handler it was invisible to the suite: deleting the branch
/// entirely left every test green while silently turning slide-to-off into an
/// error.
pub fn fan_speed_action(axis: Option<&SpeedAxis>, ordinal: i64) -> anyhow::Result<FanSpeedAction> {
    if ordinal == 0 {
        return Ok(FanSpeedAction::PowerOff);
    }
    let axis = axis.ok_or_else(|| anyhow!("device has no fan speed axis to set"))?;
    let (work_mode, mode_value) = fan_percentage_command(axis, ordinal)?;
    Ok(FanSpeedAction::SetSpeed {
        work_mode,
        mode_value,
    })
}

fn fan_power_preserves_nightlight(device: &ServiceDevice) -> bool {
    device.sku == "H7124"
}

async fn fan_power(state: &StateHandle, device: &ServiceDevice, on: bool) -> anyhow::Result<()> {
    // The H7124's master power changes both the fan and its nightlight. Keep
    // this measured quirk model-specific; other fans retain their transports.
    if !fan_power_preserves_nightlight(device) {
        return state.device_power_on(device, on).await;
    }

    let info = device
        .http_device_info
        .as_ref()
        .context("H7124 fan metadata unavailable")?;
    let nightlight = info
        .capability_by_instance("nightlightToggle")
        .context("H7124 nightlight capability unavailable; refusing master-power change")?;
    let light_on = nightlight
        .enum_parameter_by_name("on")
        .context("nightlight has no on value")?;
    let light_off = nightlight
        .enum_parameter_by_name("off")
        .context("nightlight has no off value")?;
    anyhow::ensure!(
        light_on != light_off,
        "nightlight on/off values are ambiguous"
    );
    let power = info
        .capability_by_instance("powerSwitch")
        .context("H7124 has no power switch")?;
    let power_value = power
        .enum_parameter_by_name(if on { "on" } else { "off" })
        .context("H7124 power switch has no requested value")?;
    let client = state
        .get_platform_client()
        .await
        .context("Platform API unavailable; cannot preserve the H7124 nightlight")?;

    // The Coordinator serializes bridge controls, but its Device snapshot can
    // predate an earlier queued command. Never restore from that stale cache.
    let before = client
        .get_device_state(info)
        .await
        .context("read nightlight before fan power")?;
    anyhow::ensure!(
        before.sku == info.sku && before.device == info.device,
        "nightlight readback belongs to a different device"
    );
    let value = before
        .capability_by_instance("nightlightToggle")
        .and_then(|cap| cap.state.get("value"))
        .filter(|value| **value == light_on || **value == light_off)
        .context("nightlight state is unknown; refusing master-power change")?;

    // Use the same ordered transport for both writes. Restore even if the
    // power response fails: the command may already have reached the device.
    // These are separate requests, not an atomic/no-flicker hardware primitive.
    let powered = client.control_device(info, power, power_value).await;
    let restored = client.control_device(info, nightlight, value.clone()).await;
    match (powered, restored) {
        (Ok(_), Ok(_)) => Ok(()),
        (Err(error), Ok(_)) => {
            Err(error.context("fan power failed; nightlight restoration acknowledged"))
        }
        (Ok(_), Err(error)) => {
            Err(error.context("fan power acknowledged, but nightlight restoration failed"))
        }
        (Err(power), Err(light)) => anyhow::bail!(
            "fan power failed: {power:#}; nightlight restoration also failed: {light:#}"
        ),
    }
}

pub async fn mqtt_fan_command(
    Payload(command): Payload<String>,
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let on = match command.as_str() {
        "ON" | "on" => true,
        "OFF" | "off" => false,
        _ => anyhow::bail!("invalid fan power command for {id}: {command}"),
    };
    log::info!("mqtt_fan_command: {id}: {command}");
    let device = state.resolve_device_for_control(&id).await?;
    Fan::new(&device, &state)
        .await?
        .context("device does not expose a fan entity")?;
    fan_power(&state, &device, on).await
}

pub async fn mqtt_fan_set_percentage(
    Payload(ordinal): Payload<i64>,
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    log::info!("mqtt_fan_set_percentage: {id}: {ordinal}");
    let device = state.resolve_device_for_control(&id).await?;

    let fan = Fan::new(&device, &state)
        .await?
        .context("device does not expose a fan entity")?;
    let axis = fan.axis;

    match fan_speed_action(axis.as_ref(), ordinal)? {
        FanSpeedAction::PowerOff => fan_power(&state, &device, false).await,
        FanSpeedAction::SetSpeed {
            work_mode,
            mode_value,
        } => {
            state
                .humidifier_set_parameter(&device, work_mode, mode_value)
                .await
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::platform_api::{
        from_json, DeviceCapability, DeviceCapabilityKind, DeviceParameters, EnumOption,
        HttpDeviceInfo,
    };
    use crate::service::state::State as ServiceState;
    use std::collections::HashMap;
    use std::sync::Arc;

    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";

    fn empty_state() -> StateHandle {
        Arc::new(ServiceState::new())
    }

    #[derive(serde::Deserialize)]
    struct DeviceListFixture {
        data: Vec<HttpDeviceInfo>,
    }

    /// Pull one SKU's real metadata out of the shared device-list fixture.
    fn device_info_for(sku: &str) -> HttpDeviceInfo {
        let resp: DeviceListFixture =
            from_json(include_str!("../../test-data/list_devices_issue4.json")).unwrap();
        resp.data
            .into_iter()
            .find(|device| device.sku == sku)
            .unwrap_or_else(|| panic!("{sku} is in list_devices_issue4.json"))
    }

    /// The H7124 purifier this feature was built for, captured from a live
    /// unit's Platform API metadata.
    fn h7124() -> ServiceDevice {
        let resp: DeviceListFixture =
            from_json(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let mut device = ServiceDevice::new("H7124", DEVICE_ID);
        device.http_device_info = Some(resp.data.into_iter().next().unwrap());
        device
    }

    /// A `ServiceDevice` carrying real fixture capabilities, so the entity is
    /// built from metadata Govee actually sent rather than a hand-made shape.
    fn device_from_fixture(sku: &str) -> ServiceDevice {
        let mut device = ServiceDevice::new(sku, DEVICE_ID);
        device.http_device_info = Some(device_info_for(sku));
        device
    }

    fn on_off(instance: &str) -> DeviceCapability {
        DeviceCapability {
            kind: DeviceCapabilityKind::OnOff,
            instance: instance.to_string(),
            parameters: Some(DeviceParameters::Enum {
                options: vec![
                    EnumOption {
                        name: "on".to_string(),
                        value: 1.into(),
                        extras: HashMap::new(),
                    },
                    EnumOption {
                        name: "off".to_string(),
                        value: 0.into(),
                        extras: HashMap::new(),
                    },
                ],
            }),
            alarm_type: None,
            event_state: None,
        }
    }

    /// A device with only the capabilities named -- no workMode at all. This is
    /// the upstream #713 (H1310 ceiling fan) shape.
    fn device_with_capabilities(caps: Vec<DeviceCapability>) -> ServiceDevice {
        let mut device = ServiceDevice::new("H1310", DEVICE_ID);
        let mut info = device_info_for("H7121");
        info.sku = "H1310".to_string();
        info.capabilities = caps;
        device.http_device_info = Some(info);
        device
    }

    async fn config_for(device: &ServiceDevice) -> serde_json::Value {
        let fan = Fan::new(device, &empty_state())
            .await
            .expect("fan construction must not fail")
            .expect("device yields a fan entity");
        serde_json::to_value(&fan.fan).expect("FanConfig serializes")
    }

    /// Model the observed H7124 coupling: master power changes BOTH actuators,
    /// while nightlightToggle changes only the light. No device/cloud credentials.
    struct PowerBackend {
        power: bool,
        nightlight: Option<JsonValue>,
        work_mode: i64,
        mode_value: i64,
        requests: Vec<(String, JsonValue)>,
        fail: Option<&'static str>,
    }

    type Backend = Arc<tokio::sync::Mutex<PowerBackend>>;

    struct PowerFixture {
        state: StateHandle,
        backend: Backend,
        server: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl Drop for PowerFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn power_readback(power: bool, nightlight: Option<JsonValue>, work_mode: i64) -> JsonValue {
        let mut caps = vec![
            json!({"type": "devices.capabilities.on_off", "instance": "powerSwitch",
                   "state": {"value": u8::from(power)}}),
            json!({"type": "devices.capabilities.work_mode", "instance": "workMode",
                   "state": {"value": {"workMode": work_mode, "modeValue": 1}}}),
        ];
        if let Some(value) = nightlight {
            caps.push(
                json!({"type": "devices.capabilities.toggle", "instance": "nightlightToggle",
                             "state": {"value": value}}),
            );
        }
        json!({"sku": "H7124", "device": DEVICE_ID, "capabilities": caps})
    }

    async fn power_fixture(power: bool, nightlight: bool) -> anyhow::Result<PowerFixture> {
        use axum::{extract::State as AxumState, http::StatusCode, routing::post, Json, Router};

        async fn read(AxumState(backend): AxumState<Backend>) -> (StatusCode, Json<JsonValue>) {
            let mut backend = backend.lock().await;
            backend.requests.push(("read".into(), JsonValue::Null));
            if backend.fail == Some("read") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"code": 400, "msg": "test read failure"})),
                );
            }
            let mut payload =
                power_readback(backend.power, backend.nightlight.clone(), backend.work_mode);
            payload["capabilities"][1]["state"]["value"]["modeValue"] = json!(backend.mode_value);
            (
                StatusCode::OK,
                Json(
                    json!({"requestId": "test", "code": 200, "msg": "success", "payload": payload}),
                ),
            )
        }

        async fn control(
            AxumState(backend): AxumState<Backend>,
            Json(body): Json<JsonValue>,
        ) -> (StatusCode, Json<JsonValue>) {
            let cap = &body["payload"]["capability"];
            let instance = cap["instance"].as_str().unwrap_or("unknown");
            let value = cap["value"].clone();
            let mut backend = backend.lock().await;
            backend.requests.push((instance.into(), value.clone()));
            if instance == "powerSwitch" {
                // A failed response can still follow an applied power change.
                backend.power = value == json!(1);
                backend.nightlight = Some(value.clone());
            } else if instance == "nightlightToggle" && backend.fail != Some(instance) {
                backend.nightlight = Some(value.clone());
            }
            if instance == "workMode" && backend.fail != Some(instance) {
                backend.work_mode = value["workMode"].as_i64().unwrap();
                backend.mode_value = value["modeValue"].as_i64().unwrap();
            }
            if backend.fail == Some(instance) || backend.fail == Some("both-controls") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"code": 400, "msg": "test control failure"})),
                );
            }
            (
                StatusCode::OK,
                Json(json!({"requestId": "test", "code": 200, "msg": "success",
                "capability": {"type": cap["type"], "instance": instance, "value": value, "state": {}}})),
            )
        }

        let backend = Arc::new(tokio::sync::Mutex::new(PowerBackend {
            power,
            nightlight: Some(json!(u8::from(nightlight))),
            work_mode: 1,
            mode_value: 1,
            requests: vec![],
            fail: None,
        }));
        let app = Router::new()
            .route("/router/api/v1/device/state", post(read))
            .route("/router/api/v1/device/control", post(control))
            .with_state(backend.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let state = empty_state();
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key",
                format!("http://{addr}"),
            ))
            .await;
        let mut device = h7124();
        let info = device
            .http_device_info
            .as_mut()
            .ok_or_else(|| anyhow!("fixture metadata missing"))?;
        info.device = DEVICE_ID.into();
        // Deliberately stale cache: using this instead of reading the backend
        // would restore the wrong light state and still look internally coherent.
        device.set_http_device_state(serde_json::from_value(power_readback(
            !power,
            Some(json!(u8::from(!nightlight))),
            7,
        ))?);
        *state.device_mut(&device.sku, &device.id).await = device.clone();
        Ok(PowerFixture {
            state,
            backend,
            server,
        })
    }

    async fn power_command(fixture: &PowerFixture, command: &str) -> anyhow::Result<()> {
        if command == "ZERO" {
            mqtt_fan_set_percentage(
                Payload(0),
                Params(IdParameter {
                    id: DEVICE_ID.into(),
                }),
                State(fixture.state.clone()),
            )
            .await
        } else {
            mqtt_fan_command(
                Payload(command.into()),
                Params(IdParameter {
                    id: DEVICE_ID.into(),
                }),
                State(fixture.state.clone()),
            )
            .await
        }
    }

    #[tokio::test]
    async fn regression_fan_power_preserves_fresh_nightlight_for_on_off_and_zero(
    ) -> anyhow::Result<()> {
        for command in ["ON", "OFF", "ZERO"] {
            for nightlight in [false, true] {
                for work_mode in [1, 7] {
                    let on = command == "ON";
                    let fixture = power_fixture(!on, nightlight).await?;
                    fixture.backend.lock().await.work_mode = work_mode;
                    power_command(&fixture, command).await?;
                    let backend = fixture.backend.lock().await;
                    assert_eq!(backend.power, on, "fan {command}");
                    assert_eq!(backend.nightlight, Some(json!(u8::from(nightlight))),
                        "{command} must preserve immediate nightlight={nightlight}, mode={work_mode}");
                    assert_eq!(
                        backend.requests,
                        vec![
                            ("read".into(), JsonValue::Null),
                            ("powerSwitch".into(), json!(u8::from(on))),
                            ("nightlightToggle".into(), json!(u8::from(nightlight))),
                        ]
                    );
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_unknown_nightlight_refuses_power_writes() -> anyhow::Result<()> {
        for value in [None, Some(json!("")), Some(json!(2)), Some(json!(null))] {
            let fixture = power_fixture(false, false).await?;
            fixture.backend.lock().await.nightlight = value;
            assert!(power_command(&fixture, "ON").await.is_err());
            let backend = fixture.backend.lock().await;
            assert!(!backend.power);
            assert_eq!(backend.requests, vec![("read".into(), JsonValue::Null)]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_read_failure_refuses_power_writes() -> anyhow::Result<()> {
        let fixture = power_fixture(false, false).await?;
        fixture.backend.lock().await.fail = Some("read");
        assert!(power_command(&fixture, "ON").await.is_err());
        let backend = fixture.backend.lock().await;
        assert!(!backend.power);
        assert_eq!(backend.requests, vec![("read".into(), JsonValue::Null)]);
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_restores_even_when_power_response_fails() -> anyhow::Result<()> {
        let fixture = power_fixture(false, false).await?;
        fixture.backend.lock().await.fail = Some("powerSwitch");
        assert!(power_command(&fixture, "ON").await.is_err());
        let backend = fixture.backend.lock().await;
        assert!(
            backend.power,
            "the failed response followed an applied command"
        );
        assert_eq!(backend.nightlight, Some(json!(0)));
        assert_eq!(
            backend.requests.last(),
            Some(&("nightlightToggle".into(), json!(0)))
        );
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_restoration_failure_is_not_success() -> anyhow::Result<()> {
        for fail in ["nightlightToggle", "both-controls"] {
            let fixture = power_fixture(false, false).await?;
            fixture.backend.lock().await.fail = Some(fail);
            let error = power_command(&fixture, "ON")
                .await
                .err()
                .ok_or_else(|| anyhow!("expected failure"))?;
            assert!(format!("{error:#}").contains("nightlight"), "{error:#}");
            assert_eq!(
                fixture.backend.lock().await.requests.last(),
                Some(&("nightlightToggle".into(), json!(0)))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_generic_master_power_is_unchanged() -> anyhow::Result<()> {
        let fixture = power_fixture(false, false).await?;
        let device = fixture.state.resolve_device_read_only(DEVICE_ID).await?;
        fixture.state.device_power_on(&device, true).await?;
        let backend = fixture.backend.lock().await;
        assert!(backend.power);
        assert_eq!(
            backend.nightlight,
            Some(json!(1)),
            "master switch still controls the whole device"
        );
        assert_eq!(backend.requests, vec![("powerSwitch".into(), json!(1))]);
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_other_models_keep_existing_power_path() -> anyhow::Result<()> {
        let fixture = power_fixture(false, false).await?;
        // An unverified model, even one reporting a nightlight, keeps its transport.
        fixture.state.device_mut("H7124", DEVICE_ID).await.sku = "H1310".into();
        power_command(&fixture, "on").await?;
        assert_eq!(
            fixture.backend.lock().await.requests,
            vec![("powerSwitch".into(), json!(1))]
        );
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_invalid_power_command_does_not_touch_device() -> anyhow::Result<()> {
        let fixture = power_fixture(false, false).await?;
        assert!(power_command(&fixture, "invalid").await.is_err());
        assert!(fixture.backend.lock().await.requests.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_incomplete_metadata_refuses_master_power() -> anyhow::Result<()> {
        for missing in [
            "metadata",
            "nightlightToggle",
            "nightlight values",
            "powerSwitch",
        ] {
            let fixture = power_fixture(false, false).await?;
            {
                let mut device = fixture.state.device_mut("H7124", DEVICE_ID).await;
                if missing == "metadata" {
                    device.http_device_info = None;
                } else {
                    let info = device
                        .http_device_info
                        .as_mut()
                        .ok_or_else(|| anyhow!("fixture metadata missing"))?;
                    if missing == "nightlight values" {
                        for cap in &mut info.capabilities {
                            if cap.instance == "nightlightToggle" {
                                cap.parameters = None;
                            }
                        }
                    } else {
                        info.capabilities.retain(|cap| cap.instance != missing);
                    }
                }
            }
            assert!(power_command(&fixture, "ON").await.is_err(), "{missing}");
            assert!(
                fixture.backend.lock().await.requests.is_empty(),
                "{missing}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn regression_fan_missing_platform_client_fails_closed() -> anyhow::Result<()> {
        let state = empty_state();
        let device = h7124();
        *state.device_mut(&device.sku, &device.id).await = device.clone();
        let error = mqtt_fan_command(
            Payload("ON".into()),
            Params(IdParameter {
                id: DEVICE_ID.into(),
            }),
            State(state),
        )
        .await
        .err()
        .ok_or_else(|| anyhow!("expected missing-client error"))?;
        assert!(
            format!("{error:#}").contains("cannot preserve"),
            "{error:#}"
        );
        Ok(())
    }

    /// H7111's speeds live in one mode's own value range, so the fan advertises
    /// an 8-step percentage plus the remaining modes as presets.
    #[tokio::test]
    async fn fan_discovery_never_assumes_a_command_succeeded() {
        for sku in ["H7111", "H7121"] {
            assert_eq!(
                config_for(&device_from_fixture(sku)).await["optimistic"],
                false
            );
        }
        assert_eq!(config_for(&h7124()).await["optimistic"], false);
    }

    async fn observed_fan(fixture: &PowerFixture) -> anyhow::Result<Vec<FanPublish>> {
        let device = fixture.state.resolve_device_read_only(DEVICE_ID).await?;
        let fan = Fan::new(&device, &fixture.state).await?.context("fan")?;
        let parsed = ParsedWorkMode::with_device(&device)?;
        Ok(fan.state_publishes(
            device.device_state().map(|state| state.on),
            Fan::reported_work_mode(&device),
            Some(&parsed),
        ))
    }

    #[tokio::test]
    async fn sleep_sends_one_mode_command_without_power_or_speed_steps() -> anyhow::Result<()> {
        let fixture = power_fixture(true, false).await?;
        crate::hass_mqtt::humidifier::mqtt_device_set_work_mode(
            Payload("Sleep".to_string()),
            Params(IdParameter {
                id: DEVICE_ID.into(),
            }),
            State(fixture.state.clone()),
        )
        .await?;
        assert_eq!(
            fixture.backend.lock().await.requests,
            vec![("workMode".into(), json!({"workMode": 5, "modeValue": 0}))]
        );
        fixture
            .state
            .poll_platform_api(&fixture.state.resolve_device_read_only(DEVICE_ID).await?)
            .await?;
        let publishes = observed_fan(&fixture).await?;
        assert!(publishes.contains(&FanPublish::PresetMode("Sleep".into())));
        assert!(publishes.contains(&FanPublish::Percentage("None".into())));
        assert!(publishes.contains(&FanPublish::Power("ON")));
        Ok(())
    }

    #[tokio::test]
    async fn speed_requests_change_reported_state_only_after_observation() -> anyhow::Result<()> {
        for fail in [false, true] {
            let fixture = power_fixture(true, false).await?;
            // Establish an observation of Low, independent of pending commands.
            fixture
                .state
                .poll_platform_api(&fixture.state.resolve_device_read_only(DEVICE_ID).await?)
                .await?;
            let before = observed_fan(&fixture).await?;
            assert!(before.contains(&FanPublish::Percentage("1".into())));
            if fail {
                fixture.backend.lock().await.fail = Some("workMode");
            }
            let result = mqtt_fan_set_percentage(
                Payload(3),
                Params(IdParameter {
                    id: DEVICE_ID.into(),
                }),
                State(fixture.state.clone()),
            )
            .await;
            assert_eq!(result.is_err(), fail);
            assert_eq!(
                observed_fan(&fixture).await?,
                before,
                "a requested speed is not a device observation"
            );
            fixture
                .state
                .poll_platform_api(&fixture.state.resolve_device_read_only(DEVICE_ID).await?)
                .await?;
            let expected = if fail { "1" } else { "3" };
            assert!(observed_fan(&fixture)
                .await?
                .contains(&FanPublish::Percentage(expected.into())));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_non_fan_cannot_use_fan_power_or_percentage_routes() -> anyhow::Result<()> {
        for sku in ["H7141", "H7131"] {
            let state = empty_state();
            let device = device_from_fixture(sku);
            *state.device_mut(sku, DEVICE_ID).await = device.clone();
            assert!(Fan::new(&device, &state).await?.is_none());
            for ordinal in [0, 1] {
                let error = mqtt_fan_set_percentage(
                    Payload(ordinal),
                    Params(IdParameter {
                        id: DEVICE_ID.into(),
                    }),
                    State(state.clone()),
                )
                .await
                .expect_err("other appliance must not get fan controls");
                assert!(error.to_string().contains("does not expose a fan"));
            }
            let error = mqtt_fan_command(
                Payload("ON".into()),
                Params(IdParameter {
                    id: DEVICE_ID.into(),
                }),
                State(state.clone()),
            )
            .await
            .expect_err("other appliance must not get fan power");
            assert!(error.to_string().contains("does not expose a fan"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn range_shape_advertises_percentage_and_presets() {
        let json = config_for(&device_from_fixture("H7111")).await;

        assert_eq!(json["speed_range_min"], 1);
        assert_eq!(json["speed_range_max"], 8);
        assert_eq!(json["payload_reset_percentage"], "None");
        assert_eq!(json["payload_reset_preset_mode"], "None");
        assert_eq!(
            json["preset_modes"],
            serde_json::json!(["Auto", "Custom", "Nature", "Sleep", "Storm"])
        );
        assert!(json["percentage_command_topic"]
            .as_str()
            .unwrap()
            .ends_with("/set-percentage"));
        assert!(
            json["command_topic"].as_str().unwrap().contains("/switch/"),
            "non-H7124 fan power must keep the master-power switch route: {json}"
        );
    }

    /// H7111 has an `oscillationToggle`, so the fan advertises oscillation --
    /// pointed at the generic switch route with ON/OFF payloads, because
    /// `mqtt_switch_command` does not parse HA's `oscillate_on` default.
    #[tokio::test]
    async fn oscillation_is_advertised_only_when_the_capability_exists() {
        let with = config_for(&device_from_fixture("H7111")).await;
        assert!(with["oscillation_command_topic"]
            .as_str()
            .unwrap()
            .contains("oscillationToggle"));
        assert_eq!(with["payload_oscillation_on"], "ON");
        assert_eq!(with["payload_oscillation_off"], "OFF");

        let without = config_for(&device_from_fixture("H7121")).await;
        assert!(
            without.get("oscillation_command_topic").is_none(),
            "H7121 has no oscillationToggle, so HA must not render the control: {without}"
        );
        assert!(without.get("payload_oscillation_on").is_none());
    }

    /// The purifier case. Its speeds are top-level work modes, so it still gets
    /// a real 3-step slider -- the outcome the whole Step 3 rule exists for.
    #[tokio::test]
    async fn purifier_top_level_modes_still_get_a_speed_slider() {
        let json = config_for(&device_from_fixture("H7121")).await;

        assert_eq!(json["speed_range_min"], 1);
        assert_eq!(json["speed_range_max"], 3, "Low, Medium, High");
        assert_eq!(
            json["preset_modes"],
            serde_json::json!(["Sleep"]),
            "Sleep=16 breaks the contiguous run, so it is a preset"
        );
    }

    /// Upstream wez/govee2mqtt#713: a power toggle and nothing else. The device
    /// must gain a working on/off fan and must NOT advertise controls it cannot
    /// honour.
    #[tokio::test]
    async fn a_device_without_work_mode_gets_an_on_off_only_fan() {
        let device = device_with_capabilities(vec![on_off("powerSwitch")]);
        let json = config_for(&device).await;

        assert!(json["command_topic"].is_string());
        assert!(json["state_topic"].is_string());
        for absent in [
            "percentage_command_topic",
            "percentage_state_topic",
            "speed_range_min",
            "speed_range_max",
            "preset_mode_command_topic",
            "preset_modes",
            "oscillation_command_topic",
        ] {
            assert!(
                json.get(absent).is_none(),
                "{absent} must be absent on an on/off-only fan: {json}"
            );
        }
    }

    /// No power switch means no `command_topic`, which HA requires. Returning
    /// `Ok(None)` keeps the device's other entities: an `Err` here would abort
    /// the whole device's enumeration and cost it the sensors it already had.
    #[tokio::test]
    async fn a_device_without_a_power_switch_yields_no_fan() {
        let device = device_with_capabilities(vec![on_off("someOtherToggle")]);
        let fan = Fan::new(&device, &empty_state())
            .await
            .expect("must not be an error");
        assert!(fan.is_none());
    }

    /// No Platform API metadata at all -- also `Ok(None)`, never `Err`.
    #[tokio::test]
    async fn a_device_without_platform_metadata_yields_no_fan() {
        let device = ServiceDevice::new("H7121", DEVICE_ID);
        assert!(Fan::new(&device, &empty_state()).await.unwrap().is_none());
    }

    async fn fan_for(sku: &str) -> Fan {
        Fan::new(&device_from_fixture(sku), &empty_state())
            .await
            .unwrap()
            .unwrap()
    }

    fn parsed_for(sku: &str) -> ParsedWorkMode {
        let info = device_info_for(sku);
        let cap = info
            .capabilities
            .iter()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        ParsedWorkMode::with_capability(cap).unwrap()
    }

    /// Row 1 of the reset table: off. Both axes reset, nothing else.
    #[tokio::test]
    async fn an_off_device_resets_both_axes() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        assert_eq!(
            fan.state_publishes(Some(false), Some((1, Some(3))), Some(&parsed)),
            vec![
                FanPublish::Power("OFF"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("None".to_string()),
            ],
            "an off fan reports no speed and no preset, whatever workMode says"
        );
    }

    /// Missing source state must not be invented as OFF. This is distinct from
    /// a real `Some(false)` observation, which resets both axes above.
    #[tokio::test]
    async fn an_unknown_power_state_publishes_nothing() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        assert!(
            fan.state_publishes(None, Some((1, Some(3))), Some(&parsed))
                .is_empty(),
            "unknown power must leave the fan unknown instead of fabricating OFF"
        );
    }

    /// Row 2: on the speed axis. The preset is reset, and -- the part that
    /// matters -- the reset is emitted BEFORE the live percentage.
    #[tokio::test]
    async fn a_device_on_the_speed_axis_resets_the_preset_first() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        assert_eq!(
            fan.state_publishes(Some(true), Some((1, Some(3))), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::PresetMode("None".to_string()),
                FanPublish::Percentage("3".to_string()),
            ],
            "reset must precede the live value so HA never sees both set"
        );
    }

    /// Row 3: in a preset. Mirror image -- the percentage resets first.
    #[tokio::test]
    async fn a_device_in_a_preset_resets_the_percentage_first() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        // workMode 3 is "Auto" on the H7111, which is a preset not a speed.
        assert_eq!(
            fan.state_publishes(Some(true), Some((3, None)), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("Auto".to_string()),
            ]
        );
    }

    /// Row 4: on, but the device has told us nothing usable. Reset both rather
    /// than leaving a stale speed on screen.
    #[tokio::test]
    async fn an_unknown_work_mode_resets_both_axes() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        assert_eq!(
            fan.state_publishes(Some(true), None, Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("None".to_string()),
            ]
        );
    }

    /// A mode that resolves but is not in the advertised `preset_modes` must not
    /// be published: HA logs an error on every update for an unknown preset.
    #[tokio::test]
    async fn a_mode_outside_the_advertised_presets_is_not_published() {
        let fan = fan_for("H7121").await;
        let parsed = parsed_for("H7121");

        // H7121's Low=1 is part of the speed axis, so it resolves to a mode
        // name but is deliberately absent from preset_modes.
        let publishes = fan.state_publishes(Some(true), Some((1, None)), Some(&parsed));
        assert!(
            !publishes
                .iter()
                .any(|p| matches!(p, FanPublish::PresetMode(name) if name == "Low")),
            "Low is a speed, not a preset: {publishes:?}"
        );
        assert!(
            publishes.contains(&FanPublish::Percentage("1".to_string())),
            "it is reported as speed 1 instead: {publishes:?}"
        );
    }

    /// The device reports a `modeValue` outside the range we advertised -- a
    /// firmware change, or a mode Govee added after discovery ran. The speed
    /// lookup fails, so preset resolution runs and finds the AXIS mode's own
    /// name ("FanSpeed"), which is deliberately not an advertised preset.
    ///
    /// Publishing it would make Home Assistant log an error on every update.
    /// Both axes reset instead: "we do not know" is the honest report.
    #[tokio::test]
    async fn an_unadvertised_mode_name_is_filtered_out_not_published() {
        let fan = fan_for("H7111").await;
        let parsed = parsed_for("H7111");

        assert!(
            !fan.fan.preset_modes.contains(&"FanSpeed".to_string()),
            "FanSpeed is the speed axis, so it is not among the presets"
        );

        assert_eq!(
            fan.state_publishes(Some(true), Some((1, Some(99))), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("None".to_string()),
            ],
            "modeValue 99 is outside the advertised 1..=8, and FanSpeed is not \
             a valid preset, so neither axis gets a value"
        );
    }

    /// The purifier's Sleep=16 IS an advertised preset, and selects it.
    #[tokio::test]
    async fn the_purifier_reports_sleep_as_a_preset() {
        let fan = fan_for("H7121").await;
        let parsed = parsed_for("H7121");

        assert_eq!(
            fan.state_publishes(Some(true), Some((16, None)), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("Sleep".to_string()),
            ]
        );
    }

    /// End-to-end for the real device: what Home Assistant is actually handed.
    ///
    /// Before this change the purifier had a switch, a 0-255 `number` for
    /// gearMode, three preset buttons and two JSON-string sensors -- verified
    /// live against the unit. It gains a `fan` entity with a three-step slider
    /// and the three real presets.
    #[tokio::test]
    async fn the_h7124_purifier_gets_a_three_step_fan_with_three_presets() {
        let json = config_for(&h7124()).await;

        assert_eq!(json["speed_range_min"], 1);
        assert_eq!(
            json["speed_range_max"], 3,
            "Low/Medium/High -- the old number entity advertised 0..255"
        );
        assert_eq!(
            json["preset_modes"],
            serde_json::json!(["Auto", "Sleep", "Turbo"])
        );
        assert_eq!(json["payload_reset_percentage"], "None");
        assert_eq!(json["payload_reset_preset_mode"], "None");
        assert!(
            json.get("oscillation_command_topic").is_none(),
            "the H7124 has no oscillationToggle: {json}"
        );
        assert!(json["percentage_command_topic"]
            .as_str()
            .unwrap()
            .ends_with("/set-percentage"));
        assert_eq!(
            json["command_topic"].as_str().unwrap(),
            format!("gv2mqtt/fan/{}/command", topic_safe_id(&h7124())),
            "H7124 fan power must not share the master-power switch topic"
        );
    }

    /// The live device was in Sleep (`{workMode: 5, modeValue: 0}`) when this
    /// was written. That must read back as the Sleep preset with the speed
    /// axis explicitly cleared, not as a stale speed.
    #[tokio::test]
    async fn the_h7124_reports_its_live_sleep_state_as_a_preset() {
        let device = h7124();
        let fan = Fan::new(&device, &empty_state()).await.unwrap().unwrap();
        let parsed = ParsedWorkMode::with_device(&device).unwrap();

        assert_eq!(
            fan.state_publishes(Some(true), Some((5, Some(0))), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::Percentage("None".to_string()),
                FanPublish::PresetMode("Sleep".to_string()),
            ]
        );

        // And gearMode 2 reads back as speed 2.
        assert_eq!(
            fan.state_publishes(Some(true), Some((1, Some(2))), Some(&parsed)),
            vec![
                FanPublish::Power("ON"),
                FanPublish::PresetMode("None".to_string()),
                FanPublish::Percentage("2".to_string()),
            ]
        );
    }

    /// Dragging the HA slider to zero publishes `speed_range_min - 1`. That is
    /// a power-off, not an invalid speed. Mutation-checked: deleting the branch
    /// used to leave every test green while breaking slide-to-off.
    #[test]
    fn ordinal_zero_is_a_power_off_not_a_speed() {
        let axis = owned_axis();
        assert_eq!(
            fan_speed_action(Some(&axis), 0).unwrap(),
            FanSpeedAction::PowerOff
        );
        // Still a power-off on a fan that has no speed axis at all, which is
        // the only control such a device has.
        assert_eq!(fan_speed_action(None, 0).unwrap(), FanSpeedAction::PowerOff);
    }

    #[test]
    fn a_real_ordinal_becomes_a_speed_command() {
        let axis = owned_axis();
        assert_eq!(
            fan_speed_action(Some(&axis), 2).unwrap(),
            FanSpeedAction::SetSpeed {
                work_mode: 1,
                mode_value: 2
            }
        );
        assert!(
            fan_speed_action(None, 2).is_err(),
            "a non-zero speed on an axis-less fan is an error, not a silent no-op"
        );
    }

    /// The wiring `state_publishes` tests cannot see: which topic each publish
    /// lands on. Swapping percentage and preset here would be invisible to
    /// every ordering test.
    #[tokio::test]
    async fn each_publish_maps_to_its_own_topic() {
        let fan = fan_for("H7111").await;

        let (topic, payload) = fan.topic_and_payload(&FanPublish::Power("ON")).unwrap();
        assert_eq!(topic, fan.fan.state_topic);
        assert_eq!(payload, "ON");

        // Bound so the borrow outlives the call.
        let percentage = FanPublish::Percentage("3".to_string());
        let (topic, payload) = fan.topic_and_payload(&percentage).unwrap();
        assert!(topic.ends_with("/notify-percentage"), "got {topic}");
        assert_eq!(payload, "3");

        let preset = FanPublish::PresetMode("Auto".to_string());
        let (topic, payload) = fan.topic_and_payload(&preset).unwrap();
        assert!(topic.ends_with("/notify-preset-mode"), "got {topic}");
        assert_eq!(payload, "Auto");
    }

    /// An on/off-only fan advertises neither axis topic, so those publishes are
    /// dropped rather than sent somewhere Home Assistant never subscribed.
    #[tokio::test]
    async fn publishes_for_unadvertised_axes_are_dropped() {
        let device = device_with_capabilities(vec![on_off("powerSwitch")]);
        let fan = Fan::new(&device, &empty_state()).await.unwrap().unwrap();

        assert!(fan.topic_and_payload(&FanPublish::Power("OFF")).is_some());
        let percentage = FanPublish::Percentage("None".to_string());
        assert!(
            fan.topic_and_payload(&percentage).is_none(),
            "no percentage topic was advertised, so nothing may be published to one"
        );
        let preset = FanPublish::PresetMode("None".to_string());
        assert!(fan.topic_and_payload(&preset).is_none());
    }

    /// Govee reports toggles as integers. A malformed reading publishes
    /// nothing rather than asserting "OFF" on no evidence.
    #[test]
    fn oscillation_readback_maps_integers_and_ignores_junk() {
        assert_eq!(oscillation_payload(&json!({"value": 1})), Some("ON"));
        assert_eq!(oscillation_payload(&json!({"value": 2})), Some("ON"));
        assert_eq!(oscillation_payload(&json!({"value": 0})), Some("OFF"));
        assert_eq!(oscillation_payload(&json!({"value": "on"})), None);
        assert_eq!(oscillation_payload(&json!({})), None);
    }

    /// A Govee mode literally named "None" would collide with
    /// `payload_reset_preset_mode`, and Home Assistant discards the ENTIRE fan
    /// payload when `preset_modes` contains it. These are raw vendor strings.
    #[tokio::test]
    async fn a_mode_named_none_is_kept_out_of_the_preset_list() {
        let mut device = device_from_fixture("H7111");
        let info = device.http_device_info.as_mut().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        if let Some(crate::platform_api::DeviceParameters::Struct { fields }) = &mut cap.parameters
        {
            for field in fields.iter_mut() {
                if let crate::platform_api::DeviceParameters::Enum { options } =
                    &mut field.field_type
                {
                    for option in options.iter_mut() {
                        if option.name == "Auto" {
                            option.name = "None".to_string();
                        }
                    }
                }
            }
        }

        let json = config_for(&device).await;
        let presets = json["preset_modes"].as_array().unwrap();
        assert!(
            !presets.iter().any(|p| p == "None"),
            "a preset named None would make HA drop the whole payload: {presets:?}"
        );
    }

    /// An oversized `modeValue` range is dropped as a speed axis, and the
    /// device still ends up with a usable control surface rather than a
    /// power-only stub.
    ///
    /// Widening H7111's `FanSpeed` past what a u8 can command makes
    /// `classify_fan_controls` reject that mode as an axis; it then finds the
    /// contiguous top-level run instead. The device keeps a slider and its
    /// presets, which is the whole point of bounding the axis rather than
    /// erroring on it.
    ///
    /// Note on `Fan::new`'s own `.filter()` guard: `classify_fan_controls` is
    /// the only producer of a `SpeedAxis` and now enforces `2..=255` on every
    /// path, so that filter is unreachable by construction and no test can
    /// distinguish it. It is kept as a second line because the invariant lives
    /// in a different module than the consumer -- the same trade, and the same
    /// disclosure, as the `checked_add` in the contiguity walk.
    #[tokio::test]
    async fn an_inexpressible_axis_degrades_instead_of_erroring() {
        let mut device = device_from_fixture("H7111");
        let info = device.http_device_info.as_mut().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();

        if let Some(crate::platform_api::DeviceParameters::Struct { fields }) = &mut cap.parameters
        {
            for field in fields.iter_mut() {
                if field.field_name != "modeValue" {
                    continue;
                }
                if let crate::platform_api::DeviceParameters::Enum { options } =
                    &mut field.field_type
                {
                    for option in options.iter_mut() {
                        if option.name == "FanSpeed" {
                            option
                                .extras
                                .insert("range".to_string(), json!({"min": 0, "max": 4000}));
                        }
                    }
                }
            }
        }

        let fan = Fan::new(&device, &empty_state())
            .await
            .expect("an inexpressible axis must never be an error")
            .expect("the device still has a power switch, so it still gets a fan");

        let json = serde_json::to_value(&fan.fan).unwrap();
        assert_ne!(
            json["speed_range_max"], 4001,
            "the 4001-step range must not reach Home Assistant: {json}"
        );
        assert!(
            fan.axis.as_ref().map(|a| a.max_ordinal()).unwrap_or(0) <= 255,
            "whatever axis survives must be commandable"
        );
        // `preset_modes` carries `skip_serializing_if = "Vec::is_empty"`, so
        // an empty list means the key is ABSENT, not `[]`. Indexing and
        // unwrapping would panic here and the diagnostic below would never
        // print -- in precisely the case this assertion exists to catch.
        let presets = json.get("preset_modes").and_then(|v| v.as_array());
        assert!(
            presets.is_some_and(|p| !p.is_empty()),
            "losing BOTH the axis and the presets would leave a power-only fan, \
             which is what bounding the classifier exists to prevent: {json}"
        );
    }

    fn owned_axis() -> SpeedAxis {
        SpeedAxis {
            owner: Some(1),
            steps: vec![(1, 1), (1, 2), (1, 3)],
        }
    }

    #[test]
    fn percentage_ordinals_map_to_work_mode_commands() {
        let axis = owned_axis();
        assert_eq!(fan_percentage_command(&axis, 1).unwrap(), (1, 1));
        assert_eq!(fan_percentage_command(&axis, 3).unwrap(), (1, 3));
    }

    /// 0 is HA's "off" and is handled by the caller as a power-off, so it must
    /// never reach this mapping as a speed. Negative and over-range are hard
    /// errors rather than being clamped into a speed the user did not pick.
    #[test]
    fn out_of_range_ordinals_are_rejected_not_clamped() {
        let axis = owned_axis();
        for bad in [0, -1, 4, i64::MAX] {
            assert!(
                fan_percentage_command(&axis, bad).is_err(),
                "ordinal {bad} must be rejected"
            );
        }
    }

    /// Large values are commanded, not refused.
    ///
    /// This test previously asserted the opposite, on the stated grounds that
    /// `humidifier_set_parameter` encodes both fields as `u8`. That cast is on
    /// the BLE/IoT branch, whose codec is registered for `["H7160"]` only
    /// (`ble.rs`), so a fan or purifier never reaches it: the command goes to
    /// `set_work_mode(.., i64, i64)` and is serialized as full-range JSON.
    /// `mqtt_number_command` already sends such values through the same
    /// function unbounded.
    #[test]
    fn large_mode_values_are_commanded_not_refused() {
        let axis = SpeedAxis {
            owner: Some(1),
            steps: vec![(1, 300), (1, 301)],
        };
        assert_eq!(fan_percentage_command(&axis, 1).unwrap(), (1, 300));
        assert_eq!(fan_percentage_command(&axis, 2).unwrap(), (1, 301));
    }
}
