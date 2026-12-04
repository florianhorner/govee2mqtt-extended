use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::command_routes::{
    instantiate_route, MUSIC_SENSITIVITY_COMMAND_ROUTE, NUMBER_COMMAND_ROUTE,
};
use crate::hass_mqtt::instance::{
    discovery_config, publish_entity_config, DiscoveryConfig, EntityInstance,
};
use crate::hass_mqtt::work_mode::ParsedWorkMode;
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{
    availability_topic, topic_safe_id, topic_safe_string, HassClient, IdParameter,
};
use crate::service::state::StateHandle;
use anyhow::anyhow;
use async_trait::async_trait;
use mosquitto_rs::router::{Params, Payload, State};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::ops::Range;
use std::sync::Arc;

const MUSIC_SENSITIVITY_RESET_PAYLOAD: &str = "None";

#[derive(Serialize, Clone, Debug)]
pub struct NumberConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    pub command_topic: crate::hass_mqtt::command_routes::CommandTopic,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_reset: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f32>,
    pub step: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_of_measurement: Option<&'static str>,
}

impl NumberConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("number", state, client, &self.base, self).await
    }

    pub async fn notify_state(&self, client: &HassClient, value: &str) -> anyhow::Result<()> {
        client
            .publish(
                self.state_topic
                    .as_deref()
                    .ok_or_else(|| anyhow!("number has no state_topic"))?,
                value,
            )
            .await
    }
}

pub struct WorkModeNumber {
    number: NumberConfig,
    device_id: String,
    state: StateHandle,
    mode_name: String,
    work_mode: JsonValue,
}

impl WorkModeNumber {
    pub fn new(
        device: &ServiceDevice,
        state: &StateHandle,
        label: String,
        mode_name: &str,
        work_mode: JsonValue,
        range: Option<Range<i64>>,
    ) -> anyhow::Result<Self> {
        let range = range.ok_or_else(|| anyhow!("work-mode number has no numeric bounds"))?;
        anyhow::ensure!(range.start < range.end, "work-mode number has empty bounds");
        anyhow::ensure!(
            (range.start as f32) as i128 == i128::from(range.start)
                && ((range.end - 1) as f32) as i128 == i128::from(range.end - 1),
            "work-mode number bounds cannot be represented exactly"
        );
        let id = topic_safe_id(device);
        let mode = topic_safe_string(mode_name);
        let mode_num = work_mode
            .as_i64()
            .ok_or_else(|| anyhow!("work-mode number has a non-integer mode"))?
            .to_string();
        let command_topic = instantiate_route(
            NUMBER_COMMAND_ROUTE,
            &[("id", &id), ("mode_name", &mode), ("work_mode", &mode_num)],
        )?;
        let state_topic = format!("gv2mqtt/number/{id}/state/{mode}");

        let availability_topic = availability_topic();
        let unique_id = format!("gv2mqtt-{id}-{mode}-number");

        Ok(Self {
            number: NumberConfig {
                base: EntityConfig {
                    availability_topic,
                    name: Some(label),
                    device_class: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id,
                    entity_category: None,
                    icon: None,
                },
                command_topic,
                state_topic: Some(state_topic),
                payload_reset: None,
                min: Some(range.start as f32),
                max: Some((range.end - 1) as f32),
                step: 1f32,
                unit_of_measurement: None,
            },
            device_id: device.id.to_string(),
            state: state.clone(),
            mode_name: mode_name.to_string(),
            work_mode,
        })
    }
}

#[async_trait]
impl EntityInstance for WorkModeNumber {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("number", &self.number.base, &self.number)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.number.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let state_topic = self
            .number
            .state_topic
            .as_ref()
            .ok_or_else(|| anyhow!("state_topic is None!?"))?;

        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            log::warn!(
                "Device {} not found in state, skipping notify",
                self.device_id
            );
            return Ok(());
        };

        if let Some(cap) = device.get_state_capability_by_instance("workMode") {
            if let Some(work_mode) = cap.state.pointer("/value/workMode") {
                if *work_mode == self.work_mode {
                    // The current mode matches us, so it is valid to
                    // read the current parameter for that mode

                    if let Some(value) = cap.state.pointer("/value/modeValue") {
                        if let Some(n) = value.as_i64() {
                            client.publish(state_topic, n.to_string()).await?;
                            return Ok(());
                        }
                    }
                }
            }
        }

        if let Some(work_mode) = self.work_mode.as_i64() {
            // FIXME: assuming humidifier, rename that field?
            if let Some(n) = device.humidifier_param_by_mode.get(&(work_mode as u8)) {
                client.publish(state_topic, n.to_string()).await?;
                return Ok(());
            }
        }

        // We might get some data to report later, so this is just debug for now
        log::debug!(
            "Don't know how to report state for {} workMode {} value",
            self.device_id,
            self.mode_name
        );

        Ok(())
    }
}

#[derive(Deserialize)]
pub struct IdAndModeName {
    id: String,
    mode_name: String,
    work_mode: String,
}

pub(crate) fn validate_work_mode_command(
    device: &ServiceDevice,
    mode_name: &str,
    work_mode: i64,
    value: i64,
) -> anyhow::Result<()> {
    let modes = ParsedWorkMode::with_device(device)?;
    let mode = modes
        .modes
        .values()
        .find(|mode| {
            topic_safe_string(&mode.name) == mode_name && mode.value.as_i64() == Some(work_mode)
        })
        .ok_or_else(|| anyhow!("unknown work-mode command {mode_name}/{work_mode}"))?;
    anyhow::ensure!(
        mode.accepts_value(value),
        "value {value} is not allowed for work mode {}",
        mode.name
    );
    Ok(())
}

pub async fn mqtt_number_command(
    Payload(value): Payload<i64>,
    Params(IdAndModeName {
        id,
        mode_name,
        work_mode,
    }): Params<IdAndModeName>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    log::info!("{mode_name} for {id}: {value}");
    let work_mode: i64 = work_mode.parse()?;
    // Validate before resolving for control, which schedules a follow-up
    // cloud poll; a refused value should not cost any API requests.
    let device = state.resolve_device_read_only(&id).await?;
    validate_work_mode_command(&device, &mode_name, work_mode, value)?;
    let device = state.resolve_device_for_control(&id).await?;

    state
        .humidifier_set_parameter(&device, work_mode, value)
        .await?;

    Ok(())
}

/// Sensitivity used the next time a `Music:` effect is selected.
///
/// Reports a stored preference rather than device state, because Govee exposes
/// no readback: `GET /user/devices` answers `""` for `musicMode` on lights, and
/// the `aa 05 13` BLE triple only tracks BLE/LAN writes. Writing the slider
/// therefore sends nothing to the device; see `Device::set_music_sensitivity`.
pub struct MusicSensitivityNumber {
    number: NumberConfig,
    device_id: String,
    state: StateHandle,
}

fn music_sensitivity_state_topic(device: &ServiceDevice) -> String {
    format!("gv2mqtt/{}/notify-music-sensitivity", topic_safe_id(device))
}

#[async_trait]
trait MusicSensitivityPublisher: Send + Sync {
    async fn publish_music_sensitivity(&self, topic: &str, value: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl MusicSensitivityPublisher for HassClient {
    async fn publish_music_sensitivity(&self, topic: &str, value: &str) -> anyhow::Result<()> {
        self.publish(topic, value).await
    }
}

async fn publish_music_sensitivity_value<P: MusicSensitivityPublisher>(
    publisher: &P,
    topic: &str,
    value: u8,
) -> anyhow::Result<()> {
    publisher
        .publish_music_sensitivity(topic, &value.to_string())
        .await
}

impl MusicSensitivityNumber {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> anyhow::Result<Self> {
        let id = topic_safe_id(device);
        // Built once: the discovery payload tells HA which topic to subscribe
        // to, and notifications publish through that same config field.
        let state_topic = music_sensitivity_state_topic(device);
        Ok(Self {
            number: NumberConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Music Sensitivity".to_string()),
                    device_class: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: format!("gv2mqtt-{id}-music-sensitivity"),
                    entity_category: Some("config".to_string()),
                    icon: Some("mdi:music-note".to_string()),
                },
                command_topic: instantiate_route(MUSIC_SENSITIVITY_COMMAND_ROUTE, &[("id", &id)])?,
                state_topic: Some(state_topic),
                payload_reset: Some(MUSIC_SENSITIVITY_RESET_PAYLOAD),
                min: Some(0.),
                max: Some(100.),
                step: 1f32,
                unit_of_measurement: Some("%"),
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        })
    }

    async fn notify_state_with<P: MusicSensitivityPublisher>(
        &self,
        publisher: &P,
    ) -> anyhow::Result<()> {
        publish_current_music_sensitivity_with(
            &self.state,
            &self.device_id,
            self.number
                .state_topic
                .as_deref()
                .ok_or_else(|| anyhow!("number has no state_topic"))?,
            publisher,
        )
        .await
    }
}

#[async_trait]
impl EntityInstance for MusicSensitivityNumber {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("number", &self.number.base, &self.number)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.number.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        self.notify_state_with(client).await
    }
}

fn parse_music_sensitivity(value: &str) -> anyhow::Result<u8> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| anyhow::anyhow!("music sensitivity must be a number, got {value:?}"))?;
    anyhow::ensure!(
        parsed.is_finite(),
        "music sensitivity must be a finite number, got {value:?}"
    );
    Ok(parsed.round().clamp(0.0, 100.0) as u8)
}

async fn publish_current_music_sensitivity_with<P: MusicSensitivityPublisher>(
    state: &StateHandle,
    device_id: &str,
    state_topic: &str,
    publisher: &P,
) -> anyhow::Result<()> {
    // Read after acquiring the publication lock. A notifier that started with
    // an old value may publish first, but the slider echo waiting behind it then
    // re-reads canonical state and necessarily publishes the newest value last.
    let _publication = state.lock_music_sensitivity_publication(device_id).await;
    let Some(value) = state.device_music_sensitivity_value(device_id).await else {
        log::warn!("Device {device_id} not found in state, skipping notify");
        return Ok(());
    };

    match value {
        Some(value) => publish_music_sensitivity_value(publisher, state_topic, value).await,
        None => {
            publisher
                .publish_music_sensitivity(state_topic, MUSIC_SENSITIVITY_RESET_PAYLOAD)
                .await
        }
    }
}

async fn store_music_sensitivity(
    state: &StateHandle,
    device: &ServiceDevice,
    value: u8,
) -> anyhow::Result<()> {
    // Share the device's control semaphore without scheduling a device poll:
    // preferences send no device command, but still need ordering against a
    // concurrent scene selection and other slider writes.
    let permit = state.acquire_device_update_permit(device).await?;
    log::info!(
        "Storing music sensitivity {value} for {device}; \
         it applies on the next Music: effect"
    );
    {
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_music_sensitivity(value);
    }
    drop(permit);

    Ok(())
}

fn spawn_music_sensitivity_echo_with_hook<
    P: MusicSensitivityPublisher + 'static,
    H: FnOnce() + Send + 'static,
>(
    state: StateHandle,
    device: &ServiceDevice,
    publisher: Arc<P>,
    before_publish: H,
) -> tokio::task::JoinHandle<()> {
    let device_id = device.id.clone();
    let state_topic = music_sensitivity_state_topic(device);
    tokio::spawn(async move {
        before_publish();
        if let Err(error) = publish_current_music_sensitivity_with(
            &state,
            &device_id,
            &state_topic,
            publisher.as_ref(),
        )
        .await
        {
            log::error!(
                "Unable to publish music sensitivity state for device {device_id}: {error:#}"
            );
        }
    })
}

async fn handle_music_sensitivity_command_with<P: MusicSensitivityPublisher + 'static>(
    state: &StateHandle,
    id: &str,
    value: &str,
    publisher: Option<Arc<P>>,
) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    handle_music_sensitivity_command_with_hook(state, id, value, publisher, || {}).await
}

async fn handle_music_sensitivity_command_with_hook<
    P: MusicSensitivityPublisher + 'static,
    H: FnOnce() + Send + 'static,
>(
    state: &StateHandle,
    id: &str,
    value: &str,
    publisher: Option<Arc<P>>,
    before_publish: H,
) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    let device = state.resolve_device_read_only(id).await?;
    let clamped = parse_music_sensitivity(value)?;
    store_music_sensitivity(state, &device, clamped).await?;

    // Do not keep this device's FIFO dispatch lane behind broker I/O. The
    // publication lock orders background notifications, and each task re-reads
    // canonical state after acquiring it, so the newest value is still last.
    Ok(publisher.map(|publisher| {
        spawn_music_sensitivity_echo_with_hook(state.clone(), &device, publisher, before_publish)
    }))
}

async fn clear_music_sensitivity(
    state: &StateHandle,
    device: &ServiceDevice,
) -> anyhow::Result<()> {
    // Same permit the slider write takes, so a clear cannot interleave with a
    // concurrent store and leave the two disagreeing about the stored value.
    let permit = state.acquire_device_update_permit(device).await?;
    log::info!(
        "Clearing the stored music sensitivity for {device}; \
         the next Music: effect uses the default"
    );
    state
        .device_mut(&device.sku, &device.id)
        .await
        .clear_music_sensitivity();
    drop(permit);

    Ok(())
}

/// Button press: forget the stored sensitivity and echo the reset to Home
/// Assistant. A button rather than a payload on the number's command topic,
/// because HA reads `payload_reset` on the *state* topic and never publishes it
/// to the command topic, so a number alone offers no route back to "unknown".
pub async fn mqtt_clear_music_sensitivity_command(
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let device = state.resolve_device_read_only(&id).await?;
    clear_music_sensitivity(&state, &device).await?;

    if let Some(client) = state.get_hass_client().await {
        let client = Arc::new(client);
        spawn_music_sensitivity_echo_with_hook(state.clone(), &device, client, || {});
    }

    Ok(())
}

pub async fn mqtt_music_sensitivity_command(
    // `Payload<String>` + explicit parse, like `mqtt_set_temperature`: HA sends
    // integers, but a hand-published "55.0" would fail `Payload<i64>` before the
    // handler ever runs, losing the chance to say why.
    Payload(value): Payload<String>,
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    // Read-only resolver on purpose: this stores a preference and sends
    // nothing. Taking the control coordinator would hold the per-device permit
    // and schedule a `poll_after_control` Platform API request 5s after every
    // slider move.
    // A preference update only changes this entity. Publishing it directly
    // avoids rebuilding and notifying every entity for the device.
    let client = state.get_hass_client().await.map(Arc::new);
    handle_music_sensitivity_command_with(&state, &id, &value, client)
        .await
        .map(|_echo| ())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::hass_mqtt::command_routes::MUSIC_SENSITIVITY_CLEAR_ROUTE;
    use crate::service::state::State as ServiceState;
    use std::sync::Arc;

    #[derive(Default)]
    struct CapturingPublisher {
        messages: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl MusicSensitivityPublisher for CapturingPublisher {
        async fn publish_music_sensitivity(&self, topic: &str, value: &str) -> anyhow::Result<()> {
            self.messages
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((topic.to_string(), value.to_string()));
            Ok(())
        }
    }

    struct FailingPublisher;

    #[async_trait]
    impl MusicSensitivityPublisher for FailingPublisher {
        async fn publish_music_sensitivity(
            &self,
            _topic: &str,
            _value: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("synthetic publish failure")
        }
    }

    struct BlockingFirstPublisher {
        messages: std::sync::Mutex<Vec<(String, String)>>,
        first_gate: std::sync::Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
    }

    impl BlockingFirstPublisher {
        fn new() -> (
            Self,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
            let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
            (
                Self {
                    messages: std::sync::Mutex::new(vec![]),
                    first_gate: std::sync::Mutex::new(Some((first_started_tx, release_first_rx))),
                },
                first_started_rx,
                release_first_tx,
            )
        }
    }

    #[async_trait]
    impl MusicSensitivityPublisher for BlockingFirstPublisher {
        async fn publish_music_sensitivity(&self, topic: &str, value: &str) -> anyhow::Result<()> {
            let first_gate = self
                .first_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some((started, release)) = first_gate {
                let _ = started.send(());
                let _ = release.await;
            }

            self.messages
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((topic.to_string(), value.to_string()));
            Ok(())
        }
    }

    /// Deliberately colon-bearing: `topic_safe_id` must rewrite it, and the
    /// command topic the slider publishes to carries the rewritten form.
    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
    const SKU: &str = "H607C";

    fn test_device() -> ServiceDevice {
        ServiceDevice::new(SKU, DEVICE_ID)
    }

    fn empty_state() -> StateHandle {
        Arc::new(ServiceState::new())
    }

    /// `WorkModeNumber` is the slider shown for work modes that don't
    /// qualify for preset buttons. It shares `NUMBER_COMMAND_ROUTE` with
    /// `ButtonConfig::activate_work_mode_preset`, but is built by a
    /// completely separate constructor with its own chance to drift on
    /// segment order or param names -- and, unlike the rest of this file,
    /// had no test at all before this one.
    #[test]
    fn work_mode_number_command_topic_matches_the_number_route() {
        let device = test_device();
        let id = topic_safe_id(&device);

        let entity = WorkModeNumber::new(
            &device,
            &empty_state(),
            "Gentle".to_string(),
            "gentleMode",
            serde_json::json!(2),
            Some(1..4),
        )
        .expect("a well-formed work mode must build");

        assert_eq!(
            entity.number.command_topic.as_str(),
            format!("gv2mqtt/number/{id}/command/gentlemode/2")
        );
    }

    #[test]
    fn work_mode_number_rejects_invalid_modes_and_bounds() {
        let device = test_device();
        for (mode, bounds) in [
            (serde_json::json!("not-a-number"), Some(1..4)),
            (serde_json::json!(1), None),
            (serde_json::json!(1), Some(4..4)),
            (serde_json::json!(1), Some(16_777_217..16_777_220)),
            (serde_json::json!(1), Some((i64::MAX - 1)..i64::MAX)),
        ] {
            assert!(WorkModeNumber::new(
                &device,
                &empty_state(),
                "Mode".to_string(),
                "mode",
                mode,
                bounds,
            )
            .is_err());
        }
    }

    fn work_mode_device(sku: &str) -> ServiceDevice {
        #[derive(serde::Deserialize)]
        struct Fixture {
            data: Vec<crate::platform_api::HttpDeviceInfo>,
        }
        let fixture = if sku == "H7124" {
            include_str!("../../test-data/purifier-h7124.json")
        } else {
            include_str!("../../test-data/list_devices_issue4.json")
        };
        let info = serde_json::from_str::<Fixture>(fixture)
            .unwrap()
            .data
            .into_iter()
            .find(|device| device.sku == sku)
            .unwrap();
        let mut device = ServiceDevice::new(sku, DEVICE_ID);
        device.http_device_info = Some(info);
        device
    }

    #[test]
    fn numeric_discovery_uses_real_work_mode_bounds() {
        for (sku, name, min, max) in [
            ("H7124", "gearMode", 1, 3),
            ("H7111", "FanSpeed", 1, 8),
            ("H7141", "Auto", 40, 70),
        ] {
            let device = work_mode_device(sku);
            let modes = ParsedWorkMode::with_device(&device).unwrap();
            let mode = modes.mode_by_name(name).unwrap();
            let entity = WorkModeNumber::new(
                &device,
                &empty_state(),
                mode.label().to_string(),
                name,
                mode.value.clone(),
                mode.numeric_value_bounds(),
            )
            .unwrap();
            let json = serde_json::to_value(entity.number).unwrap();
            assert_eq!(json["min"], serde_json::json!(min as f32), "{sku}");
            assert_eq!(json["max"], serde_json::json!(max as f32), "{sku}");
            assert_eq!(
                json["unique_id"],
                format!(
                    "gv2mqtt-{}-{}-number",
                    topic_safe_id(&device),
                    topic_safe_string(name)
                ),
            );
        }
    }

    #[test]
    fn number_commands_reject_invalid_values_and_forged_mode_pairs() {
        let device = work_mode_device("H7124");
        for value in [1, 2, 3] {
            assert!(validate_work_mode_command(&device, "gearmode", 1, value).is_ok());
        }
        for value in [-1, 0, 4, 255] {
            assert!(validate_work_mode_command(&device, "gearmode", 1, value).is_err());
        }
        assert!(validate_work_mode_command(&device, "sleep", 1, 1).is_err());
        assert!(validate_work_mode_command(&device, "gearmode", 5, 0).is_err());
        assert!(validate_work_mode_command(&device, "missing", 1, 1).is_err());
        assert!(validate_work_mode_command(&device, "sleep", 5, 0).is_ok());
        assert!(validate_work_mode_command(&device, "sleep", 5, 1).is_err());

        // Heater preset buttons use this same route and retain all gears.
        let heater = work_mode_device("H7131");
        for value in [1, 2, 3] {
            assert!(validate_work_mode_command(&heater, "gearmode", 1, value).is_ok());
        }
    }

    #[tokio::test]
    async fn number_handler_checks_values_before_attempting_delivery() {
        let state = empty_state();
        let device = work_mode_device("H7124");
        state
            .device_mut(&device.sku, &device.id)
            .await
            .http_device_info = device.http_device_info.clone();
        let error = mqtt_number_command(
            Payload(0),
            Params(IdAndModeName {
                id: DEVICE_ID.to_string(),
                mode_name: "gearmode".to_string(),
                work_mode: "1".to_string(),
            }),
            State(state),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("value 0 is not allowed"),
            "{error:#}"
        );
    }

    async fn state_with_device() -> StateHandle {
        let state = empty_state();
        {
            let _device = state.device_mut(SKU, DEVICE_ID).await;
        }
        state
    }

    async fn stored_sensitivity(state: &StateHandle) -> ServiceDevice {
        state
            .device_by_id(DEVICE_ID)
            .await
            .expect("device is in state")
    }

    /// The entity is a config-category percent slider over Govee's own 0-100
    /// range. `entity_category` keeps it out of the main device card, and the
    /// unique_id is the identity Home Assistant keys the entity registry on:
    /// changing it orphans every existing slider.
    #[test]
    fn music_sensitivity_entity_is_a_config_percent_slider() {
        let device = test_device();
        let entity = MusicSensitivityNumber::new(&device, &empty_state())
            .expect("registered music sensitivity route");
        let cfg = &entity.number;

        assert_eq!(
            cfg.base.unique_id,
            format!("gv2mqtt-{}-music-sensitivity", topic_safe_id(&device))
        );
        assert_eq!(cfg.base.name.as_deref(), Some("Music Sensitivity"));
        assert_eq!(cfg.base.entity_category.as_deref(), Some("config"));
        assert_eq!(cfg.base.icon.as_deref(), Some("mdi:music-note"));
        assert_eq!(cfg.base.device_class, None);

        assert_eq!(cfg.min, Some(0.));
        assert_eq!(cfg.max, Some(100.));
        assert_eq!(cfg.step, 1f32);
        assert_eq!(cfg.unit_of_measurement, Some("%"));

        // notify_state resolves the device from state by raw id, not topic id.
        assert_eq!(entity.device_id, DEVICE_ID);
    }

    /// The slider is inert unless `hass.rs` subscribes to exactly the topic the
    /// discovery payload advertises. Renaming one side only is silent: HA shows
    /// a working slider that writes to a topic nobody reads.
    #[test]
    fn command_and_state_topics_match_the_registered_mqtt_route() {
        let device = test_device();
        let entity = MusicSensitivityNumber::new(&device, &empty_state())
            .expect("registered music sensitivity route");
        let id = topic_safe_id(&device);
        let expected_command_topic = format!("gv2mqtt/{id}/set-music-sensitivity");

        assert_eq!(
            entity.number.command_topic.as_str(),
            expected_command_topic.as_str()
        );
        let expected_state_topic = format!("gv2mqtt/{id}/notify-music-sensitivity");
        assert_eq!(
            entity.number.state_topic.as_deref(),
            Some(expected_state_topic.as_str())
        );

        let route = entity.number.command_topic.as_str().replacen(&id, ":id", 1);
        assert_eq!(route, MUSIC_SENSITIVITY_COMMAND_ROUTE);
    }

    /// What actually reaches Home Assistant's discovery topic.
    #[test]
    fn music_sensitivity_discovery_payload_carries_the_slider_bounds() {
        let device = test_device();
        let entity = MusicSensitivityNumber::new(&device, &empty_state())
            .expect("registered music sensitivity route");
        let json = serde_json::to_value(&entity.number).unwrap();

        assert_eq!(json["min"], 0.0);
        assert_eq!(json["max"], 100.0);
        assert_eq!(json["step"], 1.0);
        assert_eq!(json["unit_of_measurement"], "%");
        assert_eq!(json["payload_reset"], MUSIC_SENSITIVITY_RESET_PAYLOAD);
        assert_eq!(json["entity_category"], "config");
        assert_eq!(json["icon"], "mdi:music-note");
        assert_eq!(json["name"], "Music Sensitivity");
        assert!(
            json["command_topic"].is_string() && json["state_topic"].is_string(),
            "both topics must survive serialization: {json}"
        );
        assert!(
            json.get("device_class").is_none(),
            "a percent preference has no HA device class: {json}"
        );
    }

    /// The button exists because Home Assistant cannot drive a number entity
    /// back to "unknown": it reads `payload_reset` on the state topic and never
    /// publishes it to the command topic. Pressing clear must therefore restore
    /// both the unset marker and the default the next Music: effect will send.
    #[tokio::test]
    async fn clear_button_returns_the_preference_to_unset() {
        let state = state_with_device().await;
        state
            .device_mut(SKU, DEVICE_ID)
            .await
            .set_music_sensitivity(73);
        assert_eq!(
            stored_sensitivity(&state).await.music_sensitivity_value(),
            Some(73)
        );

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mqtt_clear_music_sensitivity_command(
                Params(IdParameter {
                    id: DEVICE_ID.to_string(),
                }),
                State(state.clone()),
            ),
        )
        .await
        .expect("the clear must release its device locks")
        .expect("clearing must not fail without a hass client");

        let device = stored_sensitivity(&state).await;
        assert_eq!(
            device.music_sensitivity_value(),
            None,
            "a clear returns the entity to unknown, not to a number"
        );
        assert_eq!(
            device.music_sensitivity(),
            crate::platform_api::DEFAULT_MUSIC_SENSITIVITY,
            "the next Music: effect falls back to the historical default"
        );
    }

    /// A clear publishes the reset sentinel on the state topic, which is the
    /// only place Home Assistant reads it.
    #[tokio::test]
    async fn clear_echoes_the_reset_sentinel_on_the_state_topic() {
        let state = state_with_device().await;
        let device = stored_sensitivity(&state).await;
        state
            .device_mut(SKU, DEVICE_ID)
            .await
            .set_music_sensitivity(73);

        let publisher = CapturingPublisher::default();
        clear_music_sensitivity(&state, &device)
            .await
            .expect("the clear stores");
        publish_current_music_sensitivity_with(
            &state,
            &device.id,
            &music_sensitivity_state_topic(&device),
            &publisher,
        )
        .await
        .expect("the echo publishes");

        let messages = publisher
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(
            messages.as_slice(),
            &[(
                music_sensitivity_state_topic(&device),
                MUSIC_SENSITIVITY_RESET_PAYLOAD.to_string()
            )]
        );
    }

    /// The button's command topic must be the route the bridge actually
    /// registers. Nothing else ties the two together, so a rename in either
    /// place would leave a button in Home Assistant that reaches no handler.
    #[test]
    fn clear_button_topic_matches_the_registered_route() {
        let device = test_device();
        let button =
            crate::hass_mqtt::button::ButtonConfig::clear_music_sensitivity_for_device(&device)
                .expect("registered clear sensitivity route");
        let id = topic_safe_id(&device);
        let expected_command_topic = format!("gv2mqtt/{id}/clear-music-sensitivity");
        assert_eq!(
            button.command_topic.as_str(),
            expected_command_topic.as_str()
        );
        assert_eq!(
            button.command_topic.as_str().replacen(&id, ":id", 1),
            MUSIC_SENSITIVITY_CLEAR_ROUTE
        );
    }

    /// The HA slider write path, end to end minus the broker.
    #[tokio::test]
    async fn slider_write_stores_the_preference() {
        let state = state_with_device().await;

        // Bounded so a leaked device permit becomes a named failure instead
        // of a hung test process.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mqtt_music_sensitivity_command(
                Payload("55".to_string()),
                Params(IdParameter {
                    id: DEVICE_ID.to_string(),
                }),
                State(state.clone()),
            ),
        )
        .await
        .expect("the preference update must release its device locks")
        .expect("storing a preference must not fail without a hass client");

        let device = stored_sensitivity(&state).await;
        assert_eq!(device.music_sensitivity(), 55);
        assert_eq!(device.music_sensitivity_value(), Some(55));
    }

    #[tokio::test]
    async fn sensitivity_state_echo_has_the_exact_topic_and_payload() {
        let state = state_with_device().await;
        let entity = MusicSensitivityNumber::new(&test_device(), &state)
            .expect("registered music sensitivity route");
        let publisher = CapturingPublisher::default();

        entity
            .notify_state_with(&publisher)
            .await
            .expect("an unset preference must reset stale HA state");

        state
            .device_mut(SKU, DEVICE_ID)
            .await
            .set_music_sensitivity(60);
        entity
            .notify_state_with(&publisher)
            .await
            .expect("a stored preference must publish");

        assert_eq!(
            *publisher
                .messages
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            vec![
                (
                    format!(
                        "gv2mqtt/{}/notify-music-sensitivity",
                        topic_safe_id(&test_device())
                    ),
                    MUSIC_SENSITIVITY_RESET_PAYLOAD.to_string(),
                ),
                (
                    format!(
                        "gv2mqtt/{}/notify-music-sensitivity",
                        topic_safe_id(&test_device())
                    ),
                    "60".to_string(),
                ),
            ]
        );
    }

    #[tokio::test]
    async fn stale_notify_cannot_publish_after_a_newer_slider_echo() {
        let state = state_with_device().await;
        let device = stored_sensitivity(&state).await;
        let entity = MusicSensitivityNumber::new(&device, &state)
            .expect("registered music sensitivity route");
        let (publisher, first_started, release_first) = BlockingFirstPublisher::new();
        let publisher = Arc::new(publisher);

        let notify_publisher = publisher.clone();
        let notify =
            tokio::spawn(async move { entity.notify_state_with(notify_publisher.as_ref()).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), first_started)
            .await
            .expect("the old notification reaches its publish")
            .expect("the old notification reports startup");

        let (echo_attempted_tx, echo_attempted_rx) = tokio::sync::oneshot::channel();
        let mut echo = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            handle_music_sensitivity_command_with_hook(
                &state,
                &device.id,
                "73",
                Some(publisher.clone()),
                move || {
                    let _ = echo_attempted_tx.send(());
                },
            ),
        )
        .await
        .expect("the slider handler must not await broker publication")
        .expect("the slider command stores its value")
        .expect("a configured publisher schedules an echo");
        assert_eq!(
            stored_sensitivity(&state).await.music_sensitivity_value(),
            Some(73),
            "the handler must return after storing while the old publication is blocked"
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), echo_attempted_rx)
            .await
            .expect("the background echo reaches the publication boundary")
            .expect("the background echo reports its attempt");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut echo)
                .await
                .is_err(),
            "the newer slider echo must wait until the old notification publishes"
        );

        let current_device = stored_sensitivity(&state).await;
        let update_permit = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.acquire_device_update_permit(&current_device),
        )
        .await
        .expect("broker publication must not block device controls")
        .expect("the device update permit remains available");
        drop(update_permit);

        let _ = release_first.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), notify)
            .await
            .expect("the old notification completes after release")
            .expect("the notification task does not panic")
            .expect("the old notification publishes successfully");
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut echo)
            .await
            .expect("the slider proceeds after the notification")
            .expect("the slider echo task does not panic");

        let messages = publisher
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(
            messages
                .iter()
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>(),
            vec![MUSIC_SENSITIVITY_RESET_PAYLOAD, "73"],
            "the final MQTT state must be the newest sensitivity"
        );
        assert_eq!(
            stored_sensitivity(&state).await.music_sensitivity_value(),
            Some(73)
        );
    }

    #[tokio::test]
    async fn queued_echo_reads_sensitivity_only_after_acquiring_publication_lock() {
        let state = state_with_device().await;
        let device = stored_sensitivity(&state).await;
        let publisher = CapturingPublisher::default();
        let publication = state.lock_music_sensitivity_publication(&device.id).await;
        let state_topic = music_sensitivity_state_topic(&device);

        let echo =
            publish_current_music_sensitivity_with(&state, &device.id, &state_topic, &publisher);
        tokio::pin!(echo);
        tokio::select! {
            biased;
            result = &mut echo => {
                panic!("the echo bypassed the held publication lock: {result:?}");
            }
            _ = tokio::task::yield_now() => {}
        }

        store_music_sensitivity(&state, &device, 73)
            .await
            .expect("the newer sensitivity is stored while the echo waits");
        drop(publication);
        tokio::time::timeout(std::time::Duration::from_secs(1), echo)
            .await
            .expect("the queued echo proceeds after lock release")
            .expect("the queued echo publishes successfully");

        assert_eq!(
            publisher
                .messages
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>(),
            vec!["73"],
            "the queued echo must read the new value after acquiring the lock"
        );
    }

    #[tokio::test]
    async fn unset_sensitivity_reset_propagates_publish_failures() {
        let state = state_with_device().await;
        let entity = MusicSensitivityNumber::new(&test_device(), &state)
            .expect("registered music sensitivity route");

        let error = entity
            .notify_state_with(&FailingPublisher)
            .await
            .expect_err("MQTT reset failures must reach the caller");
        assert!(error.to_string().contains("synthetic publish failure"));
    }

    #[tokio::test]
    async fn sensitivity_state_echo_propagates_publish_failures() {
        let state = state_with_device().await;
        state
            .device_mut(SKU, DEVICE_ID)
            .await
            .set_music_sensitivity(60);
        let entity = MusicSensitivityNumber::new(&test_device(), &state)
            .expect("registered music sensitivity route");

        let error = entity
            .notify_state_with(&FailingPublisher)
            .await
            .expect_err("MQTT publication failures must reach the caller");
        assert!(error.to_string().contains("synthetic publish failure"));
    }

    #[tokio::test]
    async fn slider_handler_waits_for_the_device_update_permit() {
        let state = state_with_device().await;
        let device = stored_sensitivity(&state).await;
        let permit = state
            .acquire_device_update_permit(&device)
            .await
            .expect("test holds the device permit");

        let command_state = state.clone();
        let mut command = tokio::spawn(async move {
            mqtt_music_sensitivity_command(
                Payload("73".to_string()),
                Params(IdParameter {
                    id: DEVICE_ID.to_string(),
                }),
                State(command_state),
            )
            .await
        });

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut command)
                .await
                .is_err(),
            "the real handler must wait behind an in-flight device control"
        );
        assert_eq!(
            stored_sensitivity(&state).await.music_sensitivity_value(),
            None,
            "the preference must not mutate before the permit is acquired"
        );

        drop(permit);
        tokio::time::timeout(std::time::Duration::from_secs(1), command)
            .await
            .expect("the handler proceeds after permit release")
            .expect("handler task does not panic")
            .expect("handler stores the preference");
        assert_eq!(
            stored_sensitivity(&state).await.music_sensitivity_value(),
            Some(73)
        );
    }

    /// Home Assistant publishes to `gv2mqtt/<topic_safe_id>/...`, so the `:id`
    /// the router hands the command is the topic-safe form — colons rewritten.
    /// `resolve_device_read_only` has to accept that form or every slider write
    /// fails with "device not found".
    #[tokio::test]
    async fn slider_write_resolves_the_topic_safe_id_from_the_command_topic() {
        let state = state_with_device().await;
        let topic_id = topic_safe_id(&test_device());
        assert_ne!(
            topic_id, DEVICE_ID,
            "the fixture id must differ from its topic-safe form, or this \
             test proves nothing"
        );

        mqtt_music_sensitivity_command(
            Payload("30".to_string()),
            Params(IdParameter { id: topic_id }),
            State(state.clone()),
        )
        .await
        .unwrap();

        assert_eq!(stored_sensitivity(&state).await.music_sensitivity(), 30);
    }

    /// The command topic is open to anything on the broker, so the handler
    /// clamps instead of trusting the HA min/max. The `as u8` cast after the
    /// clamp is only sound because the clamp ran first.
    #[tokio::test]
    async fn slider_write_clamps_payloads_outside_the_govee_range() {
        let state = state_with_device().await;

        for (payload, expected) in [
            (0i64, 0u8),
            (100, 100),
            (-5, 0),
            (1000, 100),
            (i64::MIN, 0),
            (i64::MAX, 100),
        ] {
            mqtt_music_sensitivity_command(
                Payload(payload.to_string()),
                Params(IdParameter {
                    id: DEVICE_ID.to_string(),
                }),
                State(state.clone()),
            )
            .await
            .unwrap();

            assert_eq!(
                stored_sensitivity(&state).await.music_sensitivity(),
                expected,
                "payload {payload} must clamp to {expected}"
            );
        }
    }

    #[test]
    fn slider_write_rounds_fractional_payloads() {
        for (payload, expected) in [
            ("55.0", 55),
            ("55.4", 55),
            ("55.5", 56),
            ("-0.6", 0),
            ("99.6", 100),
        ] {
            assert_eq!(
                parse_music_sensitivity(payload).expect("finite decimal must parse"),
                expected,
                "payload {payload}"
            );
        }
    }

    #[test]
    fn slider_write_rejects_non_finite_and_non_numeric_payloads() {
        for payload in [
            "NaN",
            "nan",
            "inf",
            "+inf",
            "-inf",
            "Infinity",
            "1e999",
            "not-a-number",
            "",
        ] {
            let err = parse_music_sensitivity(payload)
                .expect_err("non-finite and non-numeric values must be rejected");
            assert!(
                err.to_string().contains("must be"),
                "payload {payload:?}: {err:#}"
            );
        }
    }

    #[test]
    fn sensitivity_state_is_unknown_until_the_user_sets_it() {
        let mut device = test_device();

        assert_eq!(device.music_sensitivity_value(), None);
        device.set_music_sensitivity(60);
        assert_eq!(device.music_sensitivity_value(), Some(60));
    }

    /// `device_mut` creates a device for any id it is handed. The handler must
    /// resolve first, so a stray publish to an unknown id cannot conjure a
    /// phantom device into the state map (which would then be published to HA).
    #[tokio::test]
    async fn slider_write_for_an_unknown_device_errors_without_creating_one() {
        let state = empty_state();

        let err = mqtt_music_sensitivity_command(
            Payload("50".to_string()),
            Params(IdParameter {
                id: "no-such-device".to_string(),
            }),
            State(state.clone()),
        )
        .await
        .expect_err("an unknown device must not resolve");

        assert!(err.to_string().contains("not found"), "{err:#}");
        assert!(
            state.devices().await.is_empty(),
            "resolving must happen before device_mut, or an unknown id \
             conjures a device"
        );
    }
}
