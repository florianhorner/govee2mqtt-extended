use crate::hass_mqtt::climate::mqtt_set_temperature;
use crate::hass_mqtt::command_routes::{
    canonical_entity_command_topic, device_id_segment, CommandTopic, FAN_COMMAND_ROUTE,
    FAN_SET_PERCENTAGE_ROUTE, HUMIDIFIER_SET_MODE_ROUTE, HUMIDIFIER_SET_TARGET_ROUTE,
    LIGHT_COMMAND_ROUTE, LIGHT_SEGMENT_COMMAND_ROUTE, MUSIC_SENSITIVITY_CLEAR_ROUTE,
    MUSIC_SENSITIVITY_COMMAND_ROUTE, NUMBER_COMMAND_ROUTE, ONECLICK_ROUTE, PURGE_CACHES_ROUTE,
    REQUEST_PLATFORM_DATA_ROUTE, SCENE_NEXT_ROUTE, SCENE_PREV_ROUTE, SET_MODE_SCENE_ROUTE,
    SET_MUSIC_PALETTE_ROUTE, SET_TEMPERATURE_ROUTE, SET_WORK_MODE_ROUTE, SWITCH_COMMAND_ROUTE,
};
use crate::hass_mqtt::enumerator::{
    enumerate_command_entities_for_device, enumerate_entities_for_device,
    enumerate_global_entities, enumerate_scenes,
};
use crate::hass_mqtt::humidifier::{mqtt_device_set_work_mode, mqtt_humidifier_set_target};
use crate::hass_mqtt::instance::{
    DiscoveryPublisher, DiscoveryRegistry, EntityInstance, EntityList,
};
use crate::hass_mqtt::number::mqtt_number_command;
use crate::hass_mqtt::select::mqtt_set_mode_scene;
use crate::lan_api::DeviceColor;
use crate::opt_env_var;
use crate::platform_api::{from_json, DeviceType};
use crate::service::device::Device as ServiceDevice;
use crate::service::mqtt_link::{connect_to_broker, next_event, BrokerConnect, ConnectTiming};
use crate::service::quirks::dream_view_over_ptreal;
use crate::service::state::StateHandle;
use crate::temperature::TemperatureScale;
use anyhow::Context;
use async_channel::Receiver;
use mosquitto_rs::router::{MakeDispatcher, MqttRouter, Params, Payload, State};
use mosquitto_rs::{Client, Event, QoS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

const HASS_REGISTER_DELAY: tokio::time::Duration = tokio::time::Duration::from_secs(15);
const MUSIC_PALETTE_ENV_VAR: &str = "GOVEE_MUSIC_PALETTE";

/// Placeholder pattern for the Home Assistant birth/status topic.
/// Resolved at registration time with the configured discovery prefix.
const HASS_STATUS_ROUTE_PATTERN: &str = "{hass_disco_prefix}/status";

/// Resolve a table pattern to the topic template passed to `MqttRouter::route`.
fn resolve_mqtt_route_pattern(pattern: &str, disco_prefix: &str) -> String {
    if pattern == HASS_STATUS_ROUTE_PATTERN {
        format!("{disco_prefix}/status")
    } else {
        pattern.to_string()
    }
}

/// Single source of truth for MQTT route -> handler bindings.
///
/// Every expansion receives the same route and handler tokens. This keeps the
/// live subscriptions and the test inventory tied together, so a swapped
/// handler or a route hidden behind a runtime condition cannot pass unnoticed.
macro_rules! mqtt_routes {
    ($m:ident) => {
        $m! {
            HASS_STATUS_ROUTE_PATTERN => mqtt_homeassitant_status,
            LIGHT_COMMAND_ROUTE => mqtt_light_command,
            LIGHT_SEGMENT_COMMAND_ROUTE => mqtt_light_segment_command,
            SWITCH_COMMAND_ROUTE => mqtt_switch_command,
            ONECLICK_ROUTE => mqtt_oneclick,
            PURGE_CACHES_ROUTE => mqtt_purge_caches,
            REQUEST_PLATFORM_DATA_ROUTE => mqtt_request_platform_data,
            SCENE_NEXT_ROUTE => mqtt_scene_next,
            SCENE_PREV_ROUTE => mqtt_scene_prev,
            NUMBER_COMMAND_ROUTE => mqtt_number_command,
            HUMIDIFIER_SET_MODE_ROUTE => mqtt_device_set_work_mode,
            SET_WORK_MODE_ROUTE => mqtt_device_set_work_mode,
            MUSIC_SENSITIVITY_COMMAND_ROUTE =>
                crate::hass_mqtt::number::mqtt_music_sensitivity_command,
            MUSIC_SENSITIVITY_CLEAR_ROUTE =>
                crate::hass_mqtt::number::mqtt_clear_music_sensitivity_command,
            HUMIDIFIER_SET_TARGET_ROUTE => mqtt_humidifier_set_target,
            SET_TEMPERATURE_ROUTE => mqtt_set_temperature,
            SET_MODE_SCENE_ROUTE => mqtt_set_mode_scene,
            SET_MUSIC_PALETTE_ROUTE => mqtt_set_music_palette,
            FAN_SET_PERCENTAGE_ROUTE => crate::hass_mqtt::fan::mqtt_fan_set_percentage,
            FAN_COMMAND_ROUTE => crate::hass_mqtt::fan::mqtt_fan_command,
        }
    };
}

#[cfg(test)]
macro_rules! emit_mqtt_route_pairings {
    ($($pattern:expr => $handler:path),+ $(,)?) => {
        /// `(pattern, handler_label)` for every registered MQTT route.
        /// Generated from the same table as the live `.route()` calls.
        pub(crate) const MQTT_ROUTE_PAIRINGS: &[(&str, &str)] = &[
            $(($pattern, stringify!($handler)),)+
        ];
    };
}

#[cfg(test)]
mqtt_routes!(emit_mqtt_route_pairings);

/// Production registers on a live `MqttRouter`; tests record patterns without
/// a broker. Both go through `bind_mqtt_command_routes`, so each route is
/// always present in the effective registration path.
enum MqttRouteBind<'a> {
    Live(&'a mut MqttRouter<StateHandle>),
    #[cfg(test)]
    Record(&'a mut Vec<String>),
}

async fn bind_one_mqtt_route<T, F>(
    bind: &mut MqttRouteBind<'_>,
    path: String,
    handler: F,
) -> anyhow::Result<()>
where
    F: MakeDispatcher<T, StateHandle>,
{
    match bind {
        MqttRouteBind::Live(router) => {
            router.route(path, handler).await?;
            Ok(())
        }
        #[cfg(test)]
        MqttRouteBind::Record(patterns) => {
            let _ = handler;
            patterns.push(path);
            Ok(())
        }
    }
}

/// Register every command topic. Feature flags belong in handlers, not here.
async fn bind_mqtt_command_routes(
    bind: &mut MqttRouteBind<'_>,
    disco_prefix: &str,
) -> anyhow::Result<()> {
    macro_rules! register_mqtt_routes {
        ($($pattern:expr => $handler:path),+ $(,)?) => {
            $(
                bind_one_mqtt_route(
                    bind,
                    resolve_mqtt_route_pattern($pattern, disco_prefix),
                    $handler,
                )
                .await?;
            )+
        };
    }
    mqtt_routes!(register_mqtt_routes);
    Ok(())
}

type MqttDispatchTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

async fn ensure_entity_command_is_advertised(
    state: &StateHandle,
    topic: &str,
) -> anyhow::Result<()> {
    if canonical_entity_command_topic(topic, "").is_none() {
        return Ok(());
    }
    let label = device_id_segment(topic).context("entity command has no device id")?;
    let device = state.resolve_device_read_only(label).await?;
    let device_id = topic_safe_id(&device);
    let canonical = canonical_entity_command_topic(topic, &device_id)
        .context("entity command route could not be normalized")?;
    let mut entities = EntityList::new();
    if let Err(err) = enumerate_command_entities_for_device(&device, state, &mut entities).await {
        // One malformed capability must not block every control of the
        // device, power included; the handlers still validate their input.
        log::warn!("Cannot check which controls {device} offers, passing {topic} on: {err:#}");
        return Ok(());
    }
    // An incomplete list skipped a control that Home Assistant keeps, so a
    // missing topic is not proof that the device lacks it.
    if !entities.lists_every_readable_command() {
        log::debug!("Controls of {device} are incomplete, passing {topic} on");
        return Ok(());
    }
    let advertised = entities.command_topics()?.into_iter().any(|advertised| {
        canonical_entity_command_topic(&advertised, &device_id).as_deref()
            == Some(canonical.as_str())
    });
    // The gate sees only cached scene names, which a purge or a failed
    // lookup empties while Home Assistant still shows the select. Only a
    // device with a scene or mode capability can have that select, and
    // Govee rejects a scene name the device does not have.
    let scene_select_cold = device.device_type() != DeviceType::Light
        && device.cached_scene_names().is_empty()
        && canonical == SET_MODE_SCENE_ROUTE.replace(":id", &device_id)
        && device.may_have_scenes();
    anyhow::ensure!(
        advertised || scene_select_cold,
        "device does not advertise MQTT command {topic}"
    );
    Ok(())
}

async fn dispatch_entity_command<F, Fut>(
    state: &StateHandle,
    topic: &str,
    dispatch: F,
) -> anyhow::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    ensure_entity_command_is_advertised(state, topic).await?;
    dispatch().await
}

/// Reserve MQTT command order before the command futures are spawned.
///
/// The device control semaphore prevents overlapping hardware requests, but tasks
/// spawned from consecutive broker messages can reach that semaphore out of order.
/// A small queue per normalized device id preserves broker arrival order without
/// making a slow device block commands for every other device.
#[derive(Default)]
struct MqttDispatchQueues {
    by_device: HashMap<String, tokio::sync::mpsc::UnboundedSender<MqttDispatchTask>>,
}

impl MqttDispatchQueues {
    async fn enqueue_boxed(&mut self, topic: &str, state: &StateHandle, task: MqttDispatchTask) {
        let Some(device_key) = mqtt_device_dispatch_key(state, topic).await else {
            tokio::spawn(task);
            return;
        };

        let sender = self
            .by_device
            .entry(device_key.clone())
            .or_insert_with(|| start_mqtt_dispatch_queue(device_key.clone()))
            .clone();

        if let Err(error) = sender.send(task) {
            // The worker only exits when all senders are dropped, so this is a
            // shutdown/recovery path. Restart the lane rather than violating
            // device ordering with an independent fallback task.
            self.by_device.remove(&device_key);
            log::error!(
                "MQTT dispatch queue for device {device_key} closed unexpectedly; \
                 restarting it"
            );
            let replacement = start_mqtt_dispatch_queue(device_key.clone());
            match replacement.send(error.0) {
                Ok(()) => {
                    self.by_device.insert(device_key, replacement);
                }
                Err(_) => {
                    log::error!(
                        "Replacement MQTT dispatch queue for device {device_key} \
                         also closed; dropping the current message"
                    );
                }
            }
        }
    }
}

struct MqttDispatchRequest {
    topic: String,
    task: MqttDispatchTask,
}

fn start_mqtt_dispatch_scheduler(
    state: StateHandle,
) -> tokio::sync::mpsc::UnboundedSender<MqttDispatchRequest> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(run_mqtt_dispatch_scheduler(state, receiver));
    sender
}

async fn run_mqtt_dispatch_scheduler(
    state: StateHandle,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<MqttDispatchRequest>,
) {
    let mut queues = MqttDispatchQueues::default();
    while let Some(request) = receiver.recv().await {
        queues
            .enqueue_boxed(&request.topic, &state, request.task)
            .await;
    }
}

fn start_mqtt_dispatch_queue(
    device_key: String,
) -> tokio::sync::mpsc::UnboundedSender<MqttDispatchTask> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(run_mqtt_dispatch_queue(device_key, receiver));
    sender
}

async fn run_mqtt_dispatch_queue(
    device_key: String,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<MqttDispatchTask>,
) {
    while let Some(task) = receiver.recv().await {
        // Isolate panics to the current command so one bad handler cannot drop
        // every later command already queued for this device.
        if let Err(error) = tokio::spawn(task).await {
            log::error!("MQTT dispatch task for device {device_key} panicked: {error}");
        }
    }
}

fn mqtt_device_dispatch_label(topic: &str) -> Option<&str> {
    device_id_segment(topic)
}

async fn mqtt_device_dispatch_key(state: &StateHandle, topic: &str) -> Option<String> {
    let label = mqtt_device_dispatch_label(topic)?;
    let device = state.resolve_device(label).await?;

    let normalized: String = device
        .id
        .chars()
        .filter(|character| *character != ':' && *character != ' ')
        .map(|character| character.to_ascii_lowercase())
        .collect();

    (!normalized.is_empty()).then_some(normalized)
}

#[derive(clap::Parser, Debug)]
pub struct HassArguments {
    /// The mqtt broker hostname or address.
    /// You may also set this via the GOVEE_MQTT_HOST environment variable.
    #[arg(long, global = true)]
    mqtt_host: Option<String>,

    /// The mqtt broker port
    /// You may also set this via the GOVEE_MQTT_PORT environment variable.
    /// If unspecified, uses 1883
    #[arg(long, global = true)]
    mqtt_port: Option<u16>,

    /// The username to authenticate against the broker
    /// You may also set this via the GOVEE_MQTT_USER environment variable.
    #[arg(long, global = true)]
    mqtt_username: Option<String>,

    /// The password to authenticate against the broker
    /// You may also set this via the GOVEE_MQTT_PASSWORD environment variable.
    #[arg(long, global = true)]
    mqtt_password: Option<String>,

    #[arg(long, global = true)]
    mqtt_bind_address: Option<String>,

    #[arg(long, global = true, default_value = "homeassistant")]
    hass_discovery_prefix: String,

    /// The temperature scale to use when showing temperature values as
    /// entities in home assistant. Can be either "C" or "F" for Celsius
    /// or Fahrenheit respectively.
    /// You may also set this via the GOVEE_TEMPERATURE_SCALE environment
    /// variable.
    #[arg(long, global = true)]
    temperature_scale: Option<String>,
}

impl HassArguments {
    pub fn opt_mqtt_host(&self) -> anyhow::Result<Option<String>> {
        match &self.mqtt_host {
            Some(h) => Ok(Some(h.to_string())),
            None => opt_env_var("GOVEE_MQTT_HOST"),
        }
    }

    pub fn mqtt_host(&self) -> anyhow::Result<String> {
        self.opt_mqtt_host()?.ok_or_else(|| {
            anyhow::anyhow!(
                "Please specify the mqtt broker either via the \
                --mqtt-host parameter or by setting $GOVEE_MQTT_HOST"
            )
        })
    }

    pub fn mqtt_port(&self) -> anyhow::Result<u16> {
        match self.mqtt_port {
            Some(p) => Ok(p),
            None => Ok(opt_env_var("GOVEE_MQTT_PORT")?.unwrap_or(1883)),
        }
    }

    pub fn mqtt_username(&self) -> anyhow::Result<Option<String>> {
        match self.mqtt_username.clone() {
            Some(u) => Ok(Some(u)),
            None => opt_env_var("GOVEE_MQTT_USER"),
        }
    }

    pub fn mqtt_password(&self) -> anyhow::Result<Option<String>> {
        match self.mqtt_password.clone() {
            Some(u) => Ok(Some(u)),
            None => opt_env_var("GOVEE_MQTT_PASSWORD"),
        }
    }

    pub fn temperature_scale(&self) -> anyhow::Result<TemperatureScale> {
        match &self.temperature_scale {
            Some(s) => Ok(s.parse()?),
            None => {
                Ok(opt_env_var("GOVEE_TEMPERATURE_SCALE")?.unwrap_or(TemperatureScale::Celsius))
            }
        }
    }
}

#[derive(Clone)]
pub struct HassClient {
    client: Client,
    discovery: Arc<DiscoveryRegistry>,
}

#[async_trait::async_trait]
impl DiscoveryPublisher for HassClient {
    async fn publish_discovery(
        &self,
        entity: &(dyn EntityInstance + Send + Sync),
        state: &StateHandle,
        _registration: bool,
    ) -> anyhow::Result<()> {
        // One path for registration and later announcements, so an entity
        // that publishes more than its config (the retained scene catalog)
        // does so whenever its config goes out.
        entity.publish_config(state, self).await?;
        // Avoid flooding Home Assistant, and give it time to subscribe to a
        // new entity's state topic before its state goes out.
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    }

    async fn remove_discovery(&self, topic: &str) -> anyhow::Result<()> {
        self.client
            .publish(topic, "", QoS::AtMostOnce, true)
            .await?;
        Ok(())
    }

    async fn announce_available(&self) -> anyhow::Result<()> {
        self.publish(availability_topic(), "online")
            .await
            .context("online -> availability_topic")
    }
}

impl HassClient {
    /// Refresh the bridge's own entities and the Tap-to-Run scenes outside a
    /// registration, once the Govee account becomes usable after startup.
    pub async fn refresh_account_entities(&self, state: &StateHandle) -> anyhow::Result<()> {
        let mut globals = EntityList::new();
        enumerate_global_entities(state, &mut globals).await?;
        enumerate_scenes(state, &mut globals).await?;
        let _permit = self.discovery.acquire("gv2mqtt").await;
        self.discovery
            .refresh(&globals, state, self, false, None)
            .await
    }

    async fn register_with_hass(&self, state: &StateHandle) -> anyhow::Result<()> {
        let mut globals = EntityList::new();
        enumerate_global_entities(state, &mut globals).await?;
        enumerate_scenes(state, &mut globals).await?;
        {
            let _permit = self.discovery.acquire("gv2mqtt").await;
            self.discovery
                .refresh(&globals, state, self, true, None)
                .await?;
        }
        let mut count = globals.len();
        for device in state.devices().await {
            match self
                .publish_device_discovery(&device, state, true, false)
                .await
            {
                Ok(published) => count += published,
                Err(error) => log::error!("Skipping discovery for device {device}: {error:#}"),
            }
        }

        // Allow hass extra time to register the entities before
        // we mark them as available
        let delay = tokio::time::Duration::from_millis((10 * count) as u64);
        log::info!(
            "Wait {delay:?} for hass to settle on {} entity configs",
            count
        );
        tokio::time::sleep(delay).await;

        // Mark as available
        log::trace!("register_with_hass: mark as online");
        self.publish(availability_topic(), "online")
            .await
            .context("online -> availability_topic")?;

        // report initial state
        log::trace!("register_with_hass: reporting state");
        globals.notify_state(self).await.context("notify_state")?;
        for device in state.devices().await {
            if let Err(error) = self.advise_hass_of_light_state(&device, state).await {
                log::error!("Skipping state for device {device}: {error:#}");
            }
        }

        log::trace!("register_with_hass: done");

        Ok(())
    }

    pub async fn publish<T: AsRef<str> + std::fmt::Display, P: AsRef<[u8]> + std::fmt::Display>(
        &self,
        topic: T,
        payload: P,
    ) -> anyhow::Result<()> {
        log::trace!("{topic} -> {payload}");
        self.client
            .publish(topic, payload, QoS::AtMostOnce, false)
            .await?;
        Ok(())
    }

    pub async fn publish_obj<T: AsRef<str> + std::fmt::Display, P: Serialize>(
        &self,
        topic: T,
        payload: P,
    ) -> anyhow::Result<()> {
        let payload = serde_json::to_string(&payload)?;
        log::trace!("{topic} -> {payload}");
        self.client
            .publish(topic, payload, QoS::AtMostOnce, false)
            .await?;
        Ok(())
    }

    pub async fn publish_obj_retained<T: AsRef<str> + std::fmt::Display, P: Serialize>(
        &self,
        topic: T,
        payload: P,
    ) -> anyhow::Result<()> {
        let payload = serde_json::to_string(&payload)?;
        log::trace!("{topic} -> {payload} (retained)");
        self.client
            .publish(topic, payload, QoS::AtMostOnce, true)
            .await?;
        Ok(())
    }

    pub async fn advise_hass_of_light_state(
        &self,
        device: &ServiceDevice,
        state: &StateHandle,
    ) -> anyhow::Result<()> {
        self.publish_device_discovery(device, state, false, true)
            .await?;
        Ok(())
    }

    /// Whether a published control of this device waits for a later device
    /// list to confirm its removal.
    pub async fn has_pending_removal(&self, device_id: &str) -> bool {
        let identifier = format!("gv2mqtt-{}", topic_safe_device_id(device_id));
        self.discovery.has_pending_removal(&identifier).await
    }

    async fn publish_device_discovery(
        &self,
        device: &ServiceDevice,
        state: &StateHandle,
        force: bool,
        notify: bool,
    ) -> anyhow::Result<usize> {
        let identifier = format!("gv2mqtt-{}", topic_safe_id(device));
        // A caller can wait behind a newer metadata update. Re-read only
        // after taking this permit so stale snapshots cannot republish over it.
        let (_permit, current) = self
            .discovery
            .current_device(state, &identifier, &device.id)
            .await;
        let Some(device) = current else {
            return Ok(0);
        };
        if force {
            // Home Assistant may have lost every config. Mark them stale
            // first, so a failed enumeration cannot leave them unsent once
            // the device enumerates again.
            self.discovery.mark_stale(&identifier).await;
        }
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, state, &mut entities).await?;
        let refreshed = self
            .discovery
            .refresh(&entities, state, self, force, Some(&identifier))
            .await;
        if notify {
            // A failed discovery publish is retried on the next update; the
            // state of entities Home Assistant already knows still goes out.
            entities.notify_state(self).await?;
        }
        refreshed?;
        Ok(entities.len())
    }
}

pub fn topic_safe_string(s: &str) -> String {
    let mut result = String::new();
    for c in s.chars() {
        if c == ':' || c == ' ' || c == '\\' || c == '/' || c == '\'' || c == '"' {
            result.push('_');
        } else {
            result.push(c.to_ascii_lowercase());
        }
    }
    result
}

pub fn topic_safe_id(device: &ServiceDevice) -> String {
    topic_safe_device_id(&device.id)
}

fn topic_safe_device_id(device_id: &str) -> String {
    let mut id = device_id.to_string();
    id.retain(|c| c != ':');
    id.retain(|c| c != ' ');
    id
}

pub fn switch_instance_state_topic(device: &ServiceDevice, instance: &str) -> String {
    format!(
        "gv2mqtt/switch/{id}/{instance}/state",
        id = topic_safe_id(device)
    )
}

pub fn light_state_topic(device: &ServiceDevice) -> String {
    format!("gv2mqtt/light/{id}/state", id = topic_safe_id(device))
}

pub fn light_segment_state_topic(device: &ServiceDevice, segment: u32) -> String {
    format!(
        "gv2mqtt/light/{id}/state/{segment}",
        id = topic_safe_id(device)
    )
}

/// All entities use the same topic so that we can mark unavailable
/// via last-will
pub fn availability_topic() -> String {
    "gv2mqtt/availability".to_string()
}

pub fn oneclick_topic() -> anyhow::Result<CommandTopic> {
    crate::hass_mqtt::command_routes::instantiate_route(ONECLICK_ROUTE, &[])
}

pub fn purge_cache_topic() -> anyhow::Result<CommandTopic> {
    crate::hass_mqtt::command_routes::instantiate_route(PURGE_CACHES_ROUTE, &[])
}

#[derive(Deserialize)]
pub struct IdParameter {
    pub id: String,
}

#[derive(Deserialize)]
struct MusicPaletteCommand {
    style: String,
    colors: Vec<String>,
    #[serde(default = "default_music_sensitivity")]
    sensitivity: u8,
}

fn default_music_sensitivity() -> u8 {
    crate::platform_api::DEFAULT_MUSIC_SENSITIVITY
}

fn music_palette_enabled(value: Option<&str>) -> bool {
    value == Some("true")
}

/// `gv2mqtt/<id>/set-music-palette` with a JSON payload like
/// `{"style": "Rhythm", "colors": ["#0000ff", "#ff0000"], "sensitivity": 99}`.
///
/// Programs music mode with a caller-chosen palette over LAN, for the SKUs
/// mapped in `src/music.rs`. Opt-in: the topic only acts when
/// `GOVEE_MUSIC_PALETTE=true` is set. Documented in docs/MUSIC_MODE.md.
async fn mqtt_set_music_palette(
    Payload(payload): Payload<String>,
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let configured = std::env::var(MUSIC_PALETTE_ENV_VAR).ok();
    let enabled = music_palette_enabled(configured.as_deref());
    anyhow::ensure!(
        enabled,
        "set-music-palette is opt-in: set GOVEE_MUSIC_PALETTE=true to enable it"
    );

    let command: MusicPaletteCommand = serde_json::from_str(&payload)
        .with_context(|| format!("parsing set-music-palette payload {payload:?}"))?;

    set_music_palette(&state, &id, command).await
}

async fn set_music_palette(
    state: &StateHandle,
    id: &str,
    command: MusicPaletteCommand,
) -> anyhow::Result<()> {
    let device = state.coordinate_device_control(id).await?;
    let profile = crate::music::music_profile(&device.sku, &command.style).ok_or_else(|| {
        match crate::music::music_styles(&device.sku) {
            Some(styles) => anyhow::anyhow!(
                "style {:?} is not mapped for {}; mapped styles: {}",
                command.style,
                device.sku,
                styles.join(", ")
            ),
            None => anyhow::anyhow!(
                "{} has no music profile table entry yet; \
                 docs/MUSIC_MODE.md describes how to map a new SKU",
                device.sku
            ),
        }
    })?;

    let colors = command
        .colors
        .iter()
        .map(|color| crate::music::parse_hex_color(color))
        .collect::<anyhow::Result<Vec<_>>>()?;

    state
        .device_set_music_palette(
            &device,
            &crate::ble::SetMusicPalette {
                profile,
                colors,
                sensitivity: command.sensitivity,
            },
        )
        .await
}

/// Someone pressed the "Scene Next" button
async fn mqtt_scene_next(
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    scene_cycle(&state, &id, 1).await
}

/// Someone pressed the "Scene Previous" button
async fn mqtt_scene_prev(
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    scene_cycle(&state, &id, -1).await
}

/// Computes the target scene index for cycling.
/// Returns the index into `scenes` to activate.
fn compute_scene_cycle_index(
    scenes: &[String],
    current_name: Option<&str>,
    direction: i32,
) -> usize {
    let total = scenes.len() as i32;
    match current_name.and_then(|name| scenes.iter().position(|n| n.eq_ignore_ascii_case(name))) {
        Some(idx) => ((idx as i32 + direction).rem_euclid(total)) as usize,
        None => {
            if direction > 0 {
                0
            } else {
                (total - 1) as usize
            }
        }
    }
}

/// Shared logic for scene next/prev cycling
async fn scene_cycle(state: &StateHandle, id: &str, direction: i32) -> anyhow::Result<()> {
    // Acquire Coordinator first to prevent races with concurrent scene changes
    let coord = state.coordinate_device_control(id).await?;

    let catalog = state.device_list_scenes_categorized(&coord).await?;
    let flat: Vec<String> = catalog
        .into_iter()
        .flat_map(|cat| cat.scenes.into_iter().map(|s| s.name))
        .collect();

    if flat.is_empty() {
        anyhow::bail!("No scenes available for device {id}");
    }

    let current_name = coord.active_scene_name().map(|s| s.to_string());
    let new_idx = compute_scene_cycle_index(&flat, current_name.as_deref(), direction);

    let target_scene = &flat[new_idx];

    log::info!(
        "Scene cycle {}: {} -> {} (index {} of {})",
        if direction > 0 { "next" } else { "prev" },
        current_name.as_deref().unwrap_or("None"),
        target_scene,
        new_idx,
        flat.len()
    );

    state.device_set_scene(&coord, target_scene).await?;

    Ok(())
}

/// Someone clicked the "Request Platform API State" button
async fn mqtt_request_platform_data(
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let device = state.resolve_device_read_only(&id).await?;
    log::info!("Request Platform API State for {device}");
    if !state.poll_platform_api(&device).await? {
        log::warn!("Unable to poll platform API for {device}");
    }
    Ok(())
}

#[derive(Deserialize, Debug, Clone)]
struct HassLightCommand {
    state: String,
    color_temp: Option<u32>,
    color: Option<DeviceColor>,
    effect: Option<String>,
    brightness: Option<u8>,
}

/// HASS is sending a command to a light
async fn mqtt_light_command(
    Payload(payload): Payload<String>,
    Params(IdParameter { id }): Params<IdParameter>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let device = state.coordinate_device_control(&id).await?;

    let command: HassLightCommand = serde_json::from_str(&payload)?;
    log::info!("Command for {device}: {payload}");

    let is_light = device.device_type() == DeviceType::Light;

    if command.state == "OFF" {
        if is_light {
            state
                .device_light_power_on(&device, false)
                .await
                .context("mqtt_light_command: state.device_power_on")?;
        } else {
            state
                .device_set_brightness(&device, 0)
                .await
                .context("mqtt_light_command: state.device_set_brightness")?;
        }
    } else {
        let mut power_on = true;

        if let Some(brightness) = command.brightness {
            state
                .device_set_brightness(&device, brightness)
                .await
                .context("mqtt_light_command: state.device_set_brightness")?;
            power_on = false;
        }

        if let Some(effect) = &command.effect {
            state
                .device_set_scene_with_music_color(&device, effect, command.color)
                .await
                .context("mqtt_light_command: state.device_set_scene")?;
            // A Music effect can carry one RGB colour in the same Platform API
            // struct; its presence disables autoColor. Ordinary scenes still
            // ignore colour and temperature, as before. Brightness is okay.
            return Ok(());
        }

        if let Some(color) = &command.color {
            state
                .device_set_color_rgb(&device, color.r, color.g, color.b)
                .await
                .context("mqtt_light_command: state.device_set_color_rgb")?;
            power_on = false;
        }
        if let Some(color_temp) = command.color_temp {
            state
                .device_set_color_temperature(&device, mired_to_kelvin(color_temp))
                .await
                .context("mqtt_light_command: state.device_set_color_temperature")?;
            power_on = false;
        }

        if power_on {
            if is_light {
                state
                    .device_light_power_on(&device, true)
                    .await
                    .context("mqtt_light_command: state.device_power_on")?;
            } else if command.brightness.is_none() {
                // The device is not primarily a light and we don't have
                // a guaranteed way to power it on without setting the
                // brightness to something, and we know we didn't set
                // the brightness just now, so let's turn it on 100%
                state
                    .device_set_brightness(&device, 100)
                    .await
                    .context("mqtt_light_command: state.device_set_brightness")?;
            }
        }
    }

    Ok(())
}

#[derive(Deserialize)]
struct IdAndSeg {
    id: String,
    segment: String,
}

async fn mqtt_light_segment_command(
    Payload(payload): Payload<String>,
    Params(IdAndSeg { id, segment }): Params<IdAndSeg>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let device = state.coordinate_device_control(&id).await?;
    let segment: u32 = segment.parse()?;

    let command: HassLightCommand = from_json(&payload)?;
    log::info!("Command for {device} segment {segment}: {payload}");

    if let Some(client) = state.get_platform_client().await {
        let info = device
            .http_device_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("HTTP device info is missing"))?;

        log::info!("Using Platform API to control {device} segment");

        let client = state.dispatch(&device).bind(&client);
        if let Some(brightness) = command.brightness {
            client
                .set_segment_brightness(info, segment, brightness)
                .await?;
        } else if command.state == "OFF" {
            // Do nothing here. We used to set brightness to zero,
            // but it is problematic:
            // * Some devices don't have a 0
            // * Setting it to 0 will power up the rest of the device,
            //   so if HASS is turning off all lights in an area, the
            //   effect is that they will turn off and then immediate
            //   on again when there are segments involved
            // client.set_segment_brightness(&info, segment, 0).await?;
        }
        if let Some(color) = &command.color {
            client
                .set_segment_rgb(info, segment, color.r, color.g, color.b)
                .await?;
            // A solid per-segment color ends any scene the bridge had applied,
            // and video mode; Home Assistant is told when that moved the latch.
            state.record_active_scene(&device, None).await?;
        }
    } else {
        anyhow::bail!("set segments for {device}: Platform API is not available");
    }

    Ok(())
}

async fn mqtt_purge_caches(State(state): State<StateHandle>) -> anyhow::Result<()> {
    log::info!("mqtt_purge_caches");
    crate::cache::purge_cache()?;
    state.clear_scene_catalogs().await;
    state
        .get_hass_client()
        .await
        .expect("have hass client")
        .register_with_hass(&state)
        .await
        .context("register_with_hass")
}

async fn mqtt_oneclick(
    Payload(name): Payload<String>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    log::info!("mqtt_oneclick: {name}");

    let undoc = state.get_undoc_client().await.ok_or_else(|| {
        anyhow::anyhow!("Govee cloud API unavailable: is your email/password configured?")
    })?;
    let items = undoc.parse_one_clicks().await?;
    let item = items
        .iter()
        .find(|item| item.name == name)
        .ok_or_else(|| anyhow::anyhow!("didn't find item {name}"))?;

    state.activate_one_click(item).await
}

#[derive(Deserialize)]
struct IdAndInst {
    id: String,
    instance: String,
}

async fn mqtt_switch_command(
    Payload(command): Payload<String>,
    Params(IdAndInst { id, instance }): Params<IdAndInst>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    log::info!("{instance} for {id}: {command}");
    let device = state.coordinate_device_control(&id).await?;

    let on = match command.as_str() {
        "ON" | "on" => true,
        "OFF" | "off" => false,
        _ => anyhow::bail!("invalid {command} for {id}"),
    };

    if instance == "powerSwitch" {
        state.device_power_on(&device, on).await?;
    } else if instance == "dreamViewToggle" && dream_view_over_ptreal(&device.sku) {
        // Govee's cloud answers this toggle with 400 "The device does not
        // has DreamView" on the H605C although the device advertises the
        // capability, so for that model the switch drives the BLE-style
        // video frame over ptReal instead; OFF writes the last colour back.
        // Every other model keeps the cloud call below.
        if on {
            state.device_set_video_mode(&device).await?;
        } else {
            state.device_leave_video_mode(&device).await?;
        }
    } else if let Some(client) = state.get_platform_client().await {
        if let Some(http_dev) = &device.http_device_info {
            state
                .dispatch(&device)
                .bind(&client)
                .set_toggle_state(http_dev, &instance, on)
                .await?;
        } else {
            anyhow::bail!("No platform state available to set {id} {instance} to {on}");
        }
    } else {
        anyhow::bail!("Unsupported command '{command}' for {id} {instance}");
    }

    Ok(())
}

pub fn mired_to_kelvin(mired: u32) -> u32 {
    1000000u32.checked_div(mired).unwrap_or(0)
}

pub fn kelvin_to_mired(kelvin: u32) -> u32 {
    1000000u32.checked_div(kelvin).unwrap_or(0)
}

/// HASS is advising us that its status has changed
async fn mqtt_homeassitant_status(
    Payload(status): Payload<String>,
    State(state): State<StateHandle>,
) -> anyhow::Result<()> {
    let client = state
        .get_hass_client()
        .await
        .expect("hass client to be present");

    log::info!("Home Assistant status changed: {status}, waiting {HASS_REGISTER_DELAY:?} before re-registering entities");
    tokio::time::sleep(HASS_REGISTER_DELAY).await;

    client.register_with_hass(&state).await?;

    Ok(())
}

async fn run_mqtt_loop(
    state: StateHandle,
    subscriber: Receiver<Event>,
    client: Client,
) -> anyhow::Result<()> {
    // Give LAN disco a chance to get current state before
    // we register with hass
    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

    async fn rebuild_router(
        client: &Client,
        state: &StateHandle,
    ) -> anyhow::Result<Arc<MqttRouter<StateHandle>>> {
        let disco_prefix = state.get_hass_disco_prefix().await;
        let mut router: MqttRouter<StateHandle> = MqttRouter::new(client.clone());
        bind_mqtt_command_routes(&mut MqttRouteBind::Live(&mut router), &disco_prefix).await?;

        tokio::time::sleep(HASS_REGISTER_DELAY).await;
        state
            .get_hass_client()
            .await
            .expect("have hass client")
            .register_with_hass(state)
            .await
            .context("register_with_hass")?;

        Ok(Arc::new(router))
    }

    let mut router = rebuild_router(&client, &state).await?;
    let mut need_rebuild = false;
    // Canonical device lookup needs the async state mutex. Keep it in a FIFO
    // scheduler task so the broker event loop can continue draining reconnect
    // events while a state mutation temporarily owns that mutex.
    let dispatch_scheduler = start_mqtt_dispatch_scheduler(state.clone());

    // Waits for the broker for as long as the library keeps reconnecting, because not
    // every install starts the bridge again after an exit.
    while let Some(event) = next_event(&subscriber).await? {
        match event {
            Event::Message(msg) => {
                let router = router.clone();
                let dispatch_state = state.clone();
                let topic = msg.topic.clone();
                dispatch_scheduler
                    .send(MqttDispatchRequest {
                        topic,
                        task: Box::pin(async move {
                            let topic = msg.topic.clone();
                            if let Err(err) =
                                dispatch_entity_command(&dispatch_state, &topic, || async {
                                    router.dispatch(msg.clone(), dispatch_state.clone()).await?;
                                    Ok(())
                                })
                                .await
                            {
                                log::error!("While dispatching {msg:?}: {err:#}");
                            }
                        }),
                    })
                    .map_err(|_| anyhow::anyhow!("MQTT dispatch scheduler stopped"))?;
            }
            Event::Disconnected(reason) => {
                log::warn!("MQTT disconnected with reason={reason}");
                need_rebuild = true;
            }
            Event::Connected(status) => {
                log::info!("MQTT connected with status={status}");
                if need_rebuild {
                    router = rebuild_router(&client, &state).await?;
                }
            }
        }
    }

    log::info!("subscriber.recv loop terminated");

    Ok(())
}

pub async fn spawn_hass_integration(
    state: StateHandle,
    args: &HassArguments,
) -> anyhow::Result<()> {
    state.set_temperature_scale(args.temperature_scale()?).await;

    let mqtt_host = args.mqtt_host()?;
    let mqtt_username = args.mqtt_username()?;
    let mqtt_password = args.mqtt_password()?;
    let mqtt_port = args.mqtt_port()?;

    if mqtt_username.is_some() != mqtt_password.is_some() {
        log::error!(
            "MQTT username and password either both need to be set, or both need to be unset"
        );
    }

    let client_id = format!("govee2mqtt/{}", uuid::Uuid::new_v4().simple());
    let will_topic = availability_topic();
    let (client, subscriber) = connect_to_broker(&BrokerConnect {
        host: &mqtt_host,
        port: mqtt_port,
        username: mqtt_username.as_deref(),
        password: mqtt_password.as_deref(),
        bind_address: args.mqtt_bind_address.as_deref(),
        client_id: &client_id,
        will_topic: &will_topic,
        timing: ConnectTiming::default(),
    })
    .await?;

    state
        .set_hass_client(HassClient {
            client: client.clone(),
            discovery: Arc::default(),
        })
        .await;

    let disco_prefix = args.hass_discovery_prefix.clone();
    state.set_hass_disco_prefix(disco_prefix).await;

    tokio::spawn(async move {
        let res = run_mqtt_loop(state, subscriber, client).await;
        if let Err(err) = res {
            log::error!("run_mqtt_loop: {err:#}");
            log::error!("FATAL: hass integration will not function.");
            log::error!("Pausing for 30 seconds before terminating.");
            tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
            std::process::exit(1);
        } else {
            log::error!(
                "run_mqtt_loop exited unexpectedly. Terminating so HA can restart the addon."
            );
            std::process::exit(1);
        }
    });

    Ok(())
}

pub fn camel_case_to_space_separated(camel: &str) -> String {
    let mut chars = camel.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut result = first.to_ascii_uppercase().to_string();
    for c in chars {
        if c.is_uppercase() {
            result.push(' ');
        }
        result.push(c);
    }
    result
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::hass_mqtt::instance::EntityInstance;
    use crate::platform_api::{
        DeviceCapability, DeviceCapabilityKind, DeviceParameters, EnumOption,
    };

    async fn state_with_fixture_device(sku: &str) -> (StateHandle, ServiceDevice) {
        let source = if sku == "H7124" {
            include_str!("../../test-data/purifier-h7124.json")
        } else {
            include_str!("../../test-data/list_devices_issue4.json")
        };
        let data: serde_json::Value = serde_json::from_str(source).unwrap();
        let mut info: crate::platform_api::HttpDeviceInfo = serde_json::from_value(
            data["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|value| value["sku"] == sku)
                .unwrap()
                .clone(),
        )
        .unwrap();
        info.device_name = "Fixture appliance".to_string();
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info);
        }
        let device = state
            .resolve_device_read_only("Fixture appliance")
            .await
            .unwrap();
        (state, device)
    }

    async fn state_with_kettle() -> (StateHandle, ServiceDevice) {
        let work_mode: DeviceCapability =
            serde_json::from_str(include_str!("../../test-data/work-mode-issue-100.json")).unwrap();
        let info = crate::platform_api::HttpDeviceInfo {
            sku: "H7173".to_string(),
            device: "AA:BB:CC:DD:EE:FF:11:22".to_string(),
            device_name: "Fixture kettle".to_string(),
            device_type: crate::platform_api::DeviceType::Kettle,
            capabilities: vec![work_mode],
        };
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .device_mut(&info.sku, &info.device)
            .await
            .set_http_device_info(info.clone());
        let device = state.device_by_id(&info.device).await.unwrap();
        (state, device)
    }

    /// Every control the bridge advertises must be accepted by the command
    /// gate, and every work-mode value it offers must pass the value check.
    /// A rejection is only logged, so a failure here is a silently dead
    /// control in Home Assistant.
    #[tokio::test]
    async fn every_advertised_control_passes_the_gate_and_value_checks() {
        let mut fixtures = vec![state_with_kettle().await];
        for sku in [
            "H7124", "H7111", "H7141", "H7131", "H7121", "H6052", "H6059", "H6057", "H618A",
            "H70B1",
        ] {
            fixtures.push(state_with_fixture_device(sku).await);
        }
        let mut gated = 0;
        let mut values = 0;
        for (state, device) in fixtures {
            let mut entities = EntityList::new();
            enumerate_command_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            let number_prefix = format!("gv2mqtt/number/{}/command/", topic_safe_id(&device));
            for payload in entities.discovery_payloads().unwrap() {
                let object = payload.as_object().unwrap();
                for (name, value) in object {
                    if name != "command_topic" && !name.ends_with("_command_topic") {
                        continue;
                    }
                    let topic = value.as_str().unwrap();
                    ensure_entity_command_is_advertised(&state, topic)
                        .await
                        .unwrap_or_else(|error| panic!("{} {topic}: {error:#}", device.sku));
                    gated += 1;
                }
                let Some(route) = payload["command_topic"]
                    .as_str()
                    .and_then(|topic| topic.strip_prefix(&number_prefix))
                else {
                    continue;
                };
                let (mode_name, work_mode) = route.rsplit_once('/').unwrap();
                let work_mode: i64 = work_mode.parse().unwrap();
                let offered: Vec<i64> = if let Some(press) = payload["payload_press"].as_str() {
                    vec![press.parse().unwrap()]
                } else {
                    ["min", "max"]
                        .iter()
                        .map(|key| payload[*key].as_f64().unwrap() as i64)
                        .collect()
                };
                for value in offered {
                    crate::hass_mqtt::number::validate_work_mode_command(
                        &device, mode_name, work_mode, value,
                    )
                    .unwrap_or_else(|error| {
                        panic!("{} {route} value {value}: {error:#}", device.sku)
                    });
                    values += 1;
                }
            }
        }
        assert!(gated > 30, "only {gated} command topics checked");
        assert!(values > 5, "only {values} work-mode values checked");
    }

    #[tokio::test]
    async fn command_gate_accepts_real_fan_switch_and_preset_controls_through_aliases() {
        let (state, device) = state_with_fixture_device("H7124").await;
        let id = topic_safe_id(&device);
        for alias in [
            id.to_ascii_lowercase(),
            device.id.clone(),
            device.computed_name(),
            "Fixture appliance".to_string(),
        ] {
            for topic in [
                format!("gv2mqtt/fan/{alias}/command"),
                format!("gv2mqtt/fan/{alias}/set-percentage"),
                format!("gv2mqtt/switch/{alias}/command/powerSwitch"),
                format!("gv2mqtt/switch/{alias}/command/nightlightToggle"),
                format!("gv2mqtt/{alias}/set-work-mode"),
                format!("gv2mqtt/number/{alias}/command/sleep/5"),
            ] {
                ensure_entity_command_is_advertised(&state, &topic)
                    .await
                    .unwrap_or_else(|error| panic!("{topic}: {error:#}"));
            }
        }
    }

    #[tokio::test]
    async fn command_gate_rejects_wrong_device_and_unadvertised_controls_before_dispatch() {
        let (state, device) = state_with_fixture_device("H7141").await;
        let id = topic_safe_id(&device);
        for topic in [
            format!("gv2mqtt/fan/{id}/set-percentage"),
            format!("gv2mqtt/fan/{id}/command"),
            format!("gv2mqtt/switch/{id}/command/missingToggle"),
            format!("gv2mqtt/number/{id}/command/unknownMode/999"),
            "gv2mqtt/fan/missing-device/set-percentage".to_string(),
        ] {
            let called = std::sync::atomic::AtomicBool::new(false);
            let result = dispatch_entity_command(&state, &topic, || async {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;
            assert!(result.is_err(), "{topic}");
            assert!(!called.load(std::sync::atomic::Ordering::SeqCst), "{topic}");
        }
    }

    #[tokio::test]
    async fn command_gate_reads_current_capabilities_after_a_metadata_change() {
        let (state, device) = state_with_fixture_device("H7124").await;
        let speed = format!("gv2mqtt/fan/{}/set-percentage", topic_safe_id(&device));
        ensure_entity_command_is_advertised(&state, &speed)
            .await
            .unwrap();
        {
            let mut current = state.device_mut(&device.sku, &device.id).await;
            current
                .http_device_info
                .as_mut()
                .unwrap()
                .capabilities
                .retain(|cap| cap.instance != "workMode");
        }
        assert!(ensure_entity_command_is_advertised(&state, &speed)
            .await
            .is_err());
        ensure_entity_command_is_advertised(
            &state,
            &format!("gv2mqtt/fan/{}/command", topic_safe_id(&device)),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn command_gate_passes_power_on_when_an_unrelated_capability_is_malformed() {
        let (state, device) = state_with_fixture_device("H7124").await;
        {
            let mut current = state.device_mut(&device.sku, &device.id).await;
            current
                .http_device_info
                .as_mut()
                .unwrap()
                .capabilities
                .push(DeviceCapability {
                    kind: crate::platform_api::DeviceCapabilityKind::TemperatureSetting,
                    instance: "targetTemperature".to_string(),
                    parameters: Some(crate::platform_api::DeviceParameters::Struct {
                        fields: vec![],
                    }),
                    alarm_type: None,
                    event_state: None,
                });
        }
        let current = state.device_by_id(&device.id).await.unwrap();
        let mut entities = EntityList::new();
        assert!(
            enumerate_command_entities_for_device(&current, &state, &mut entities)
                .await
                .is_err(),
            "the fixture must break enumeration"
        );
        ensure_entity_command_is_advertised(
            &state,
            &format!(
                "gv2mqtt/switch/{}/command/powerSwitch",
                topic_safe_id(&device)
            ),
        )
        .await
        .unwrap();
    }

    /// Config topics the loopback broker saw, with every payload sent to
    /// each, in order.
    fn configs_by_topic(
        published: &[crate::service::iot::test::Published],
    ) -> std::collections::BTreeMap<String, Vec<serde_json::Value>> {
        let mut configs = std::collections::BTreeMap::<String, Vec<_>>::new();
        for message in published {
            if message.topic.starts_with("homeassistant/") && message.topic.ends_with("/config") {
                configs
                    .entry(message.topic.clone())
                    .or_default()
                    .push(serde_json::from_slice(&message.payload).unwrap_or_default());
            }
        }
        configs
    }

    /// Issue 62 on the wire, against a loopback broker and a loopback
    /// account service that refuses the sign-in. The Platform devices are
    /// announced at registration and again when Home Assistant announces
    /// itself, under the same topics and ids, without a room; nothing is
    /// removed; and when the account answers, the room is sent without
    /// waiting for another Home Assistant start.
    #[tokio::test]
    async fn devices_are_announced_and_reannounced_while_the_account_sign_in_fails() {
        use crate::service::iot::test::{eventually, LoopbackBroker};
        use crate::undoc_api::test::{
            account_cache_guard, account_service, AccountReplies, SIGN_IN_NEEDS_2FA,
        };

        let _guard = account_cache_guard().await;
        let broker = LoopbackBroker::start();
        let (neighbour, affected) =
            crate::platform_api::test::devices_with_an_unreadable_control(None);
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_hass_disco_prefix("homeassistant".to_string())
            .await;
        for info in [&neighbour, &affected] {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info.clone());
            // No scene lookup leaves the process.
            device.set_scene_catalog(crate::service::state::SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }
        let (base, _replies, requested) = account_service(AccountReplies {
            login: (200, SIGN_IN_NEEDS_2FA.to_string()),
            devices: (500, "{}".to_string()),
        });
        state
            .set_undoc_client(
                crate::undoc_api::GoveeUndocumentedApi::new(
                    format!("{}@example.com", uuid::Uuid::new_v4().simple()),
                    uuid::Uuid::new_v4().to_string(),
                )
                .with_api_base_for_test(base)
                .without_verification_requests(),
            )
            .await;

        let client = Client::with_auto_id().unwrap();
        client
            .connect(
                "127.0.0.1",
                broker.port.into(),
                Duration::from_secs(60),
                None,
            )
            .await
            .unwrap();
        let hass = HassClient {
            client,
            discovery: Arc::default(),
        };
        state.set_hass_client(hass.clone()).await;

        // Registration at startup.
        hass.register_with_hass(&state).await.unwrap();
        eventually("the bridge is announced online", || {
            broker.published().iter().any(|message| {
                message.topic == availability_topic() && message.payload == b"online"
            })
        })
        .await;
        let first = configs_by_topic(&broker.published());
        let neighbour_id = topic_safe_device_id(&neighbour.device);
        let affected_id = topic_safe_device_id(&affected.device);
        let of = |id: &str| -> Vec<&String> {
            first.keys().filter(|topic| topic.contains(id)).collect()
        };
        assert!(of(&neighbour_id).len() > 3, "{:?}", first.keys());
        assert!(of(&affected_id).len() > 3, "{:?}", first.keys());
        for (topic, payloads) in &first {
            assert_eq!(payloads.len(), 1, "{topic}");
            let device = &payloads[0]["device"];
            assert!(
                device.get("suggested_area").is_none(),
                "{topic}: no room is suggested without account data"
            );
            if topic.contains(&neighbour_id) {
                assert_eq!(device["name"], "Fixture neighbour", "{topic}");
                assert_eq!(
                    device["identifiers"][0],
                    format!("gv2mqtt-{neighbour_id}"),
                    "{topic}"
                );
            }
        }
        assert!(
            first
                .keys()
                .any(|topic| topic.contains(&affected_id) && topic.contains("powerSwitch")),
            "the readable switch of the device with an unreadable control"
        );
        assert!(
            !first.keys().any(|topic| topic.contains("fixtureToggle")),
            "the unreadable control is not offered"
        );

        // Home Assistant restarts and announces itself: the same configs.
        hass.register_with_hass(&state).await.unwrap();
        eventually("every config is announced again", || {
            configs_by_topic(&broker.published())
                .values()
                .all(|payloads| payloads.len() == 2)
        })
        .await;
        let second = configs_by_topic(&broker.published());
        assert_eq!(
            second.keys().collect::<Vec<_>>(),
            first.keys().collect::<Vec<_>>(),
            "the same topics, none added and none missing"
        );
        for (topic, payloads) in &second {
            assert_eq!(payloads.len(), 2, "{topic} is announced again");
            assert_eq!(payloads[0], payloads[1], "{topic} is unchanged");
        }

        // The account answers and lists the neighbour in a room.
        let mut list: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/undoc-device-list.json")).unwrap();
        list["devices"][0]["device"] = neighbour.device.clone().into();
        list["devices"][0]["sku"] = neighbour.sku.clone().into();
        let entry: crate::undoc_api::DeviceEntry =
            serde_json::from_value(list["devices"][0].clone()).unwrap();
        state
            .device_mut(&neighbour.sku, &neighbour.device)
            .await
            .set_undoc_device_info(entry, Some("Fixture room"));
        crate::commands::serve::announce_account_recovery(&state).await;
        eventually("the neighbour's configs are refreshed", || {
            configs_by_topic(&broker.published())
                .iter()
                .filter(|(topic, _)| topic.contains(&neighbour_id))
                .all(|(_, payloads)| payloads.len() == 3)
        })
        .await;

        let published = broker.published();
        let third = configs_by_topic(&published);
        assert_eq!(
            third.keys().collect::<Vec<_>>(),
            first.keys().collect::<Vec<_>>(),
            "recovery adds and removes no topic"
        );
        for (topic, payloads) in &third {
            if topic.contains(&neighbour_id) {
                assert_eq!(payloads.len(), 3, "{topic} is refreshed without a restart");
                let mut refreshed = payloads[2].clone();
                assert_eq!(refreshed["device"]["suggested_area"], "Fixture room");
                refreshed["device"]
                    .as_object_mut()
                    .unwrap()
                    .remove("suggested_area");
                assert_eq!(refreshed, payloads[0], "{topic}: only the room is new");
            } else {
                assert_eq!(payloads.len(), 2, "{topic} is left alone");
            }
        }
        assert!(
            published
                .iter()
                .all(|message| !(message.retained && message.payload.is_empty())),
            "no config is removed at any point"
        );
        assert!(
            requested
                .lock()
                .unwrap()
                .iter()
                .all(|path| !path.ends_with("/verification")),
            "serving asks for no 2FA email"
        );
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    async fn state_with_an_unreadable_control(
        control_type: Option<&str>,
    ) -> (StateHandle, ServiceDevice) {
        let (_, info) = crate::platform_api::test::devices_with_an_unreadable_control(control_type);
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .device_mut(&info.sku, &info.device)
            .await
            .set_http_device_info(info.clone());
        let device = state.device_by_id(&info.device).await.unwrap();
        (state, device)
    }

    /// A control that could not be read gives no authority to pass its
    /// command on, and takes none away from the controls that were read.
    #[tokio::test]
    async fn command_gate_checks_a_device_with_an_unreadable_control_against_what_was_read() {
        for control_type in [None, Some("devices.capabilities.mode")] {
            let (state, device) = state_with_an_unreadable_control(control_type).await;
            let id = topic_safe_id(&device);
            for topic in [
                format!("gv2mqtt/switch/{id}/command/powerSwitch"),
                format!("gv2mqtt/switch/{id}/command/gradientToggle"),
                format!("gv2mqtt/light/{id}/command"),
            ] {
                ensure_entity_command_is_advertised(&state, &topic)
                    .await
                    .unwrap_or_else(|error| panic!("{control_type:?} {topic}: {error:#}"));
            }
            let topic = format!("gv2mqtt/switch/{id}/command/fixtureToggle");
            let called = std::sync::atomic::AtomicBool::new(false);
            let result = dispatch_entity_command(&state, &topic, || async {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;
            assert!(result.is_err(), "{control_type:?} {topic}");
            assert!(
                !called.load(std::sync::atomic::Ordering::SeqCst),
                "{control_type:?}: the unreadable control's command is not dispatched"
            );
        }
    }

    /// The command for a readable control of a device with an unreadable
    /// one goes all the way to Govee's control endpoint.
    #[tokio::test]
    async fn a_readable_control_beside_an_unreadable_one_still_reaches_the_device() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let (state, device) = state_with_an_unreadable_control(None).await;
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        let id = topic_safe_id(&device);
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        let topic = format!("gv2mqtt/switch/{id}/command/gradientToggle");
        dispatch_entity_command(&state, &topic, || {
            mqtt_switch_command(
                Payload("ON".to_string()),
                Params(IdAndInst {
                    id: id.clone(),
                    instance: "gradientToggle".to_string(),
                }),
                State(state.clone()),
            )
        })
        .await
        .expect("the readable toggle is served");

        let refused = format!("gv2mqtt/switch/{id}/command/fixtureToggle");
        let result = dispatch_entity_command(&state, &refused, || {
            mqtt_switch_command(
                Payload("ON".to_string()),
                Params(IdAndInst {
                    id: id.clone(),
                    instance: "fixtureToggle".to_string(),
                }),
                State(state.clone()),
            )
        })
        .await;
        assert!(result.is_err(), "the unreadable control is not guessed at");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one Platform request");
        assert_eq!(sent[before]["payload"]["device"], device.id);
        assert_eq!(sent[before]["payload"]["sku"], device.sku);
        assert_eq!(
            sent[before]["payload"]["capability"]["instance"],
            "gradientToggle"
        );
        assert_eq!(sent[before]["payload"]["capability"]["value"], 1);
    }

    /// A light that is held back, because a control that shapes it could
    /// not be read, still takes the commands its readable controls serve:
    /// the command goes all the way to Govee's control endpoint.
    #[tokio::test]
    async fn a_held_light_still_reaches_the_device() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let (state, device) =
            state_with_an_unreadable_control(Some("devices.capabilities.mode")).await;
        let mut entities = EntityList::new();
        enumerate_command_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert!(entities.held_len() > 0, "the light is held");
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        let id = topic_safe_id(&device);
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        let topic = format!("gv2mqtt/light/{id}/command");
        dispatch_entity_command(&state, &topic, || {
            mqtt_light_command(
                Payload(serde_json::json!({"state": "OFF"}).to_string()),
                Params(IdParameter { id: id.clone() }),
                State(state.clone()),
            )
        })
        .await
        .expect("the held light takes the command");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one Platform request");
        assert_eq!(sent[before]["payload"]["device"], device.id);
        assert_eq!(sent[before]["payload"]["sku"], device.sku);
        assert_eq!(
            sent[before]["payload"]["capability"]["instance"],
            "powerSwitch"
        );
        assert_eq!(sent[before]["payload"]["capability"]["value"], 0);
    }

    #[tokio::test]
    async fn command_gate_accepts_the_scene_select_with_or_without_cached_scenes() {
        let (state, device) = state_with_fixture_device("H7124").await;
        let topic = format!("gv2mqtt/{}/set-mode-scene", topic_safe_id(&device));
        // After a purge or a failed lookup Home Assistant still shows the
        // select, but the gate has no scene names.
        assert!(device.cached_scene_names().is_empty());
        ensure_entity_command_is_advertised(&state, &topic)
            .await
            .unwrap();

        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(crate::service::state::SceneCatalogCache {
                platform_signature: None,
                categories: vec![crate::service::state::SceneCatalogCategory {
                    name: "All".to_string(),
                    scenes: vec![crate::service::state::SceneCatalogEntry {
                        name: "Aurora".to_string(),
                        icon_urls: vec![],
                        hint: None,
                    }],
                }],
            });
        ensure_entity_command_is_advertised(&state, &topic)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn command_gate_passes_a_kept_number_whose_bounds_were_skipped() {
        let (state, device) = state_with_fixture_device("H7124").await;
        let mut info = device.http_device_info.clone().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        let mut json = serde_json::to_value(&*cap).unwrap();
        json["parameters"]["fields"][1]["options"][0]["options"] = serde_json::json!([
            {"name": "Low", "value": 16_777_217},
            {"name": "High", "value": 16_777_219}
        ]);
        *cap = serde_json::from_value(json).unwrap();
        state
            .device_mut(&info.sku, &info.device)
            .await
            .set_http_device_info(info);
        let topic = format!(
            "gv2mqtt/number/{}/command/gearmode/1",
            topic_safe_id(&device)
        );
        ensure_entity_command_is_advertised(&state, &topic)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn command_gate_refuses_the_scene_select_without_a_scene_capability() {
        let (state, device) = state_with_fixture_device("H7141").await;
        let topic = format!("gv2mqtt/{}/set-mode-scene", topic_safe_id(&device));
        assert!(device.cached_scene_names().is_empty());
        let err = ensure_entity_command_is_advertised(&state, &topic)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not advertise"));
    }

    /// The scene buttons are advertised only for colour lights, so a
    /// mistyped `scene-next` for an appliance must not cycle its scenes.
    #[tokio::test]
    async fn command_gate_refuses_scene_buttons_for_a_device_without_them() {
        let (state, humidifier) = state_with_fixture_device("H7141").await;
        for route in ["scene-next", "scene-prev"] {
            let topic = format!("gv2mqtt/{}/{route}", topic_safe_id(&humidifier));
            let mut called = false;
            let err = dispatch_entity_command(&state, &topic, || async {
                called = true;
                Ok(())
            })
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("does not advertise"), "{route}");
            assert!(!called, "{route} must not reach the handler");
        }
    }

    #[tokio::test]
    async fn command_gate_preserves_explicit_advanced_routes() {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        for topic in [
            "gv2mqtt/fixture/set-music-palette",
            "gv2mqtt/purge-caches",
            "gv2mqtt/fixture/request-platform-data",
        ] {
            let mut called = false;
            dispatch_entity_command(&state, topic, || async {
                called = true;
                Ok(())
            })
            .await
            .unwrap();
            assert!(called);
        }
    }

    #[tokio::test]
    async fn command_gate_does_not_fetch_uncached_scenes_for_purifier_or_lan_light() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let received = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                received.fetch_add(1, Ordering::SeqCst);
                let _ = socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let (state, purifier) = state_with_fixture_device("H7124").await;
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", url,
            ))
            .await;
        assert!(purifier.scene_catalog_cache().is_none());
        let light = {
            let mut light = state.device_mut("H6073", "AA:BB:CC:DD:EE:FF:11:22").await;
            let light_id = light.id.clone();
            light.set_lan_device(
                serde_json::from_value(serde_json::json!({
                    "sku": "H6073", "device": light_id, "ip": "127.0.0.1",
                    "bleVersionHard": "", "bleVersionSoft": "",
                    "wifiVersionHard": "", "wifiVersionSoft": ""
                }))
                .unwrap(),
            );
            light.clone()
        };
        for topic in [
            format!("gv2mqtt/fan/{}/set-percentage", topic_safe_id(&purifier)),
            format!("gv2mqtt/light/{}/command", topic_safe_id(&light)),
        ] {
            tokio::time::timeout(
                Duration::from_secs(1),
                ensure_entity_command_is_advertised(&state, &topic),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[test]
    fn test_camel_case_ascii() {
        assert_eq!(camel_case_to_space_separated("powerSwitch"), "Power Switch");
        assert_eq!(
            camel_case_to_space_separated("oscillationToggle"),
            "Oscillation Toggle"
        );
    }

    #[test]
    fn test_camel_case_chinese_no_panic() {
        assert_eq!(
            camel_case_to_space_separated("用于三灯头中的第二个"),
            "用于三灯头中的第二个"
        );
    }

    #[test]
    fn test_camel_case_empty() {
        assert_eq!(camel_case_to_space_separated(""), "");
    }

    #[test]
    fn test_camel_case_emoji() {
        assert_eq!(camel_case_to_space_separated("🔥lightMode"), "🔥light Mode");
    }

    fn mqtt_handler_basename(stringified: &str) -> &str {
        stringified
            .split("::")
            .map(str::trim)
            .last()
            .unwrap_or(stringified)
    }

    #[test]
    fn mqtt_route_handlers_match_their_patterns() {
        const EXPECTED: &[(&str, &str)] = &[
            ("{hass_disco_prefix}/status", "mqtt_homeassitant_status"),
            ("gv2mqtt/light/:id/command", "mqtt_light_command"),
            (
                "gv2mqtt/light/:id/command/:segment",
                "mqtt_light_segment_command",
            ),
            (
                "gv2mqtt/switch/:id/command/:instance",
                "mqtt_switch_command",
            ),
            ("gv2mqtt/oneclick", "mqtt_oneclick"),
            ("gv2mqtt/purge-caches", "mqtt_purge_caches"),
            (
                "gv2mqtt/:id/request-platform-data",
                "mqtt_request_platform_data",
            ),
            ("gv2mqtt/:id/scene-next", "mqtt_scene_next"),
            ("gv2mqtt/:id/scene-prev", "mqtt_scene_prev"),
            (
                "gv2mqtt/number/:id/command/:mode_name/:work_mode",
                "mqtt_number_command",
            ),
            (
                "gv2mqtt/humidifier/:id/set-mode",
                "mqtt_device_set_work_mode",
            ),
            ("gv2mqtt/:id/set-work-mode", "mqtt_device_set_work_mode"),
            (
                "gv2mqtt/:id/set-music-sensitivity",
                "mqtt_music_sensitivity_command",
            ),
            (
                "gv2mqtt/:id/clear-music-sensitivity",
                "mqtt_clear_music_sensitivity_command",
            ),
            (
                "gv2mqtt/humidifier/:id/set-target",
                "mqtt_humidifier_set_target",
            ),
            (
                "gv2mqtt/:id/set-temperature/:instance/:units",
                "mqtt_set_temperature",
            ),
            ("gv2mqtt/:id/set-mode-scene", "mqtt_set_mode_scene"),
            ("gv2mqtt/:id/set-music-palette", "mqtt_set_music_palette"),
            ("gv2mqtt/fan/:id/set-percentage", "mqtt_fan_set_percentage"),
            ("gv2mqtt/fan/:id/command", "mqtt_fan_command"),
        ];

        assert_eq!(MQTT_ROUTE_PAIRINGS.len(), EXPECTED.len());
        for (index, ((actual_pattern, actual_handler), (expected_pattern, expected_handler))) in
            MQTT_ROUTE_PAIRINGS.iter().zip(EXPECTED).enumerate()
        {
            assert_eq!(
                *actual_pattern, *expected_pattern,
                "pattern at index {index}"
            );
            assert_eq!(
                mqtt_handler_basename(actual_handler),
                *expected_handler,
                "handler for {expected_pattern} at index {index}"
            );
        }
    }

    /// Exercise the same binding helper used by `rebuild_router` without a
    /// broker. Every inventory topic must be registered even when an optional
    /// handler later rejects a command (for example, music palette opt-in).
    #[tokio::test]
    async fn mqtt_command_routes_register_the_complete_inventory() {
        let mut recorded = Vec::new();
        bind_mqtt_command_routes(&mut MqttRouteBind::Record(&mut recorded), "homeassistant")
            .await
            .expect("recording route bindings cannot fail");

        let mut expected = vec!["homeassistant/status".to_string()];
        expected.extend(
            crate::hass_mqtt::command_routes::REGISTERED_COMMAND_ROUTES
                .iter()
                .map(|route| (*route).to_string()),
        );
        assert_eq!(recorded, expected);
    }

    #[test]
    fn test_scene_cycle_next_from_middle() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("B"), 1), 2);
    }

    async fn cycle_catalog_fixture(names: &[&str]) -> StateHandle {
        use crate::service::state::{SceneCatalogCache, SceneCatalogCategory, SceneCatalogEntry};
        let state = Arc::new(crate::service::state::State::new());
        state
            .device_mut("H6062", "cycle-test")
            .await
            .set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![SceneCatalogCategory {
                    name: "Test scenes".into(),
                    scenes: names
                        .iter()
                        .map(|name| SceneCatalogEntry {
                            name: (*name).into(),
                            icon_urls: vec![],
                            hint: None,
                        })
                        .collect(),
                }],
            });
        state
    }

    #[tokio::test]
    async fn regression_scene_cycle_composes_with_the_executable_catalog() -> anyhow::Result<()> {
        let state = cycle_catalog_fixture(&["", "A", "", "B", ""]).await;
        let device = state.resolve_device_read_only("cycle-test").await?;
        let flat: Vec<String> = state
            .device_list_scenes_categorized(&device)
            .await?
            .into_iter()
            .flat_map(|cat| cat.scenes.into_iter().map(|scene| scene.name))
            .collect();
        assert_eq!(flat, ["A", "B"]);
        for (current, direction, expected) in [
            (None, 1, "A"),
            (None, -1, "B"),
            (Some("unknown"), 1, "A"),
            (Some("unknown"), -1, "B"),
            (Some(""), 1, "A"),
            (Some(""), -1, "B"),
            (Some("a"), 1, "B"),
            (Some("a"), -1, "B"),
            (Some("B"), 1, "A"),
            (Some("B"), -1, "A"),
        ] {
            assert_eq!(
                flat[compute_scene_cycle_index(&flat, current, direction)],
                expected
            );
        }
        assert_eq!(
            state.device_list_scenes(&device).await?,
            flat,
            "selectors and cycling must expose the same executable names"
        );
        Ok(())
    }

    #[tokio::test]
    async fn regression_scene_cycle_keeps_a_real_none_scene() -> anyhow::Result<()> {
        let state = cycle_catalog_fixture(&["", "None", ""]).await;
        let device = state.resolve_device_read_only("cycle-test").await?;
        let scenes = state.device_list_scenes(&device).await?;
        assert_eq!(scenes, ["None"]);
        for current in [None, Some("None"), Some("unknown")] {
            for direction in [-1, 1] {
                assert_eq!(compute_scene_cycle_index(&scenes, current, direction), 0);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn regression_scene_cycle_empty_only_catalog_is_not_executable() -> anyhow::Result<()> {
        let state = cycle_catalog_fixture(&["", ""]).await;
        let device = state.resolve_device_read_only("cycle-test").await?;
        assert!(state.device_list_scenes(&device).await?.is_empty());
        assert!(
            crate::hass_mqtt::select::SceneModeSelect::new(&device, &state)
                .await?
                .is_none()
        );
        for direction in [-1, 1] {
            let error = scene_cycle(&state, "cycle-test", direction)
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("empty catalog was accepted"))?;
            assert!(
                error.to_string().contains("No scenes available"),
                "{error:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_scene_cycle_prev_from_middle() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("B"), -1), 0);
    }

    #[test]
    fn test_scene_cycle_next_wraps_last_to_first() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("C"), 1), 0);
    }

    #[test]
    fn test_scene_cycle_prev_wraps_first_to_last() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("A"), -1), 2);
    }

    #[test]
    fn test_scene_cycle_no_active_scene_next() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, None, 1), 0);
    }

    #[test]
    fn test_scene_cycle_no_active_scene_prev() {
        let scenes: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, None, -1), 2);
    }

    #[test]
    fn test_scene_cycle_case_insensitive() {
        let scenes: Vec<String> = vec!["Sunset".into(), "Rainbow".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("sunset"), 1), 1);
    }

    #[test]
    fn test_scene_cycle_single_scene() {
        let scenes: Vec<String> = vec!["Only".into()];
        assert_eq!(compute_scene_cycle_index(&scenes, Some("Only"), 1), 0);
        assert_eq!(compute_scene_cycle_index(&scenes, Some("Only"), -1), 0);
    }

    #[test]
    fn test_scene_cycle_unknown_scene_treated_as_no_active() {
        let scenes: Vec<String> = vec!["A".into(), "B".into()];
        assert_eq!(
            compute_scene_cycle_index(&scenes, Some("nonexistent"), 1),
            0
        );
    }

    /// The add-on option must reach the bridge under the name the bridge reads.
    /// `music_palette` is declared in three files that nothing else ties
    /// together: a rename in any one of them leaves a toggle in the Home
    /// Assistant UI that silently does nothing.
    #[test]
    fn addon_music_palette_option_is_wired_to_the_env_var_the_bridge_reads() {
        const OPTION: &str = "music_palette";
        const CONFIG: &str = include_str!("../../addon/config.yaml");
        const RUN_SH: &str = include_str!("../../addon/run.sh");
        const TRANSLATIONS: &str = include_str!("../../addon/translations/en.yaml");

        assert!(
            CONFIG.contains(&format!("{OPTION}: \"bool?\"")),
            "addon/config.yaml must declare {OPTION} as an optional bool"
        );
        // Match against live shell only. `contains` on the raw file is
        // satisfied by a commented-out block, so the whole wiring could be
        // deleted with a `#` and this test would still pass.
        let live: Vec<&str> = RUN_SH
            .lines()
            .map(|line| line.split('#').next().unwrap_or("").trim_end())
            .filter(|line| !line.trim().is_empty())
            .collect();
        let live_contains =
            |needle: &str| -> bool { live.iter().any(|line| line.contains(needle)) };

        assert!(
            live_contains(&format!("bashio::config.has_value {OPTION}")),
            "addon/run.sh must read the {OPTION} option in live shell, not a comment"
        );
        assert!(
            live_contains(&format!(
                "{MUSIC_PALETTE_ENV_VAR}=\"$(bashio::config {OPTION})\""
            )),
            "addon/run.sh must read {OPTION} into {MUSIC_PALETTE_ENV_VAR}"
        );
        let export_at = live
            .iter()
            .position(|line| line.contains(&format!("export {MUSIC_PALETTE_ENV_VAR}")))
            .expect("addon/run.sh must export {MUSIC_PALETTE_ENV_VAR} in live shell");
        // An export placed after the bridge launches never reaches it.
        let launch_at = live
            .iter()
            .position(|line| line.contains("exec ") || line.contains("govee serve"))
            .expect("addon/run.sh must launch the bridge");
        assert!(
            export_at < launch_at,
            "addon/run.sh must export {MUSIC_PALETTE_ENV_VAR} before launching the bridge \
             (export at line {export_at}, launch at line {launch_at} of live shell)"
        );
        assert!(
            TRANSLATIONS.contains(&format!("{OPTION}:")),
            "addon/translations/en.yaml must label {OPTION}, or the add-on \
             config page shows a bare key"
        );
    }

    /// `bashio::config.has_value` is true for a boolean `false`, so switching
    /// the add-on toggle OFF exports `GOVEE_MUSIC_PALETTE=false` rather than
    /// leaving the variable unset. Anything but the exact string "true" has to
    /// keep the reverse-engineered LAN palette path disabled.
    #[test]
    fn music_palette_topic_requires_the_env_var_to_be_exactly_true() {
        for off in ["false", "False", "TRUE", "1", "yes", ""] {
            assert!(
                !music_palette_enabled(Some(off)),
                "{off:?} must not enable the topic"
            );
        }
        assert!(!music_palette_enabled(None));
        assert!(music_palette_enabled(Some("true")));
    }

    #[tokio::test]
    async fn mqtt_dispatch_keys_align_all_device_topic_layouts() {
        const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
        const DEVICE_IP: &str = "192.0.2.44";
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        let mut info = crate::platform_api::test::music_device();
        info.sku = "H9999".to_string();
        info.device = DEVICE_ID.to_string();
        info.device_name = "Dispatch Test Light".to_string();
        {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info);
            device.set_lan_device(crate::lan_api::LanDevice {
                ip: std::net::IpAddr::from([192, 0, 2, 44]),
                device: DEVICE_ID.to_string(),
                sku: "H9999".to_string(),
                ble_version_hard: String::new(),
                ble_version_soft: String::new(),
                wifi_version_hard: String::new(),
                wifi_version_soft: String::new(),
            });
        }

        let expected = Some("aabbccddeeff1122".to_string());
        for topic in [
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/request-platform-data",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/scene-next",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/scene-prev",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/set-work-mode",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/set-music-sensitivity",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/clear-music-sensitivity",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/set-temperature/manual/C",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/set-mode-scene",
            "gv2mqtt/AA:BB:CC:DD:EE:FF:11:22/set-music-palette",
            "gv2mqtt/light/AABBCCDDEEFF1122/command",
            "gv2mqtt/light/AABBCCDDEEFF1122/command/3",
            "gv2mqtt/switch/AABBCCDDEEFF1122/command/powerSwitch",
            "gv2mqtt/number/AABBCCDDEEFF1122/command/manual/1",
            "gv2mqtt/humidifier/AABBCCDDEEFF1122/set-mode",
            "gv2mqtt/humidifier/AABBCCDDEEFF1122/set-target",
        ] {
            assert_eq!(
                mqtt_device_dispatch_key(&state, topic).await,
                expected,
                "topic {topic} must join the same per-device queue"
            );
        }

        for alias in [
            DEVICE_ID,
            "AABBCCDDEEFF1122",
            "Dispatch Test Light",
            "H9999_1122",
            DEVICE_IP,
        ] {
            let topic = format!("gv2mqtt/{alias}/set-music-sensitivity");
            assert_eq!(
                mqtt_device_dispatch_key(&state, &topic).await,
                expected,
                "alias {alias} must resolve to the canonical device queue"
            );
        }

        for topic in [
            "homeassistant/status",
            "gv2mqtt/AABBCCDDEEFF1122/status",
            "gv2mqtt/availability",
            "gv2mqtt/oneclick",
            "gv2mqtt/purge-caches",
        ] {
            assert_eq!(
                mqtt_device_dispatch_key(&state, topic).await,
                None,
                "global topic {topic} must not be serialized behind a device"
            );
        }

        let mut queues = MqttDispatchQueues::default();
        let (unknown_done_tx, unknown_done_rx) = tokio::sync::oneshot::channel();
        queues
            .enqueue_boxed(
                "gv2mqtt/not-a-device/set-music-sensitivity",
                &state,
                Box::pin(async move {
                    let _ = unknown_done_tx.send(());
                }),
            )
            .await;
        assert!(
            queues.by_device.is_empty(),
            "unknown ids must not retain dispatch workers"
        );
        tokio::time::timeout(Duration::from_secs(1), unknown_done_rx)
            .await
            .expect("an unknown-id command is still dispatched")
            .expect("the unknown-id command reports completion");
    }

    #[tokio::test]
    async fn mqtt_dispatch_queue_keeps_devices_independent() {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        drop(state.device_mut("H0001", "device-a").await);
        drop(state.device_mut("H0002", "device-b").await);
        let scheduler = start_mqtt_dispatch_scheduler(state);
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
        let (same_device_tx, mut same_device_rx) = tokio::sync::oneshot::channel();
        let (other_device_tx, other_device_rx) = tokio::sync::oneshot::channel();

        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: "gv2mqtt/device-a/set-music-sensitivity".to_string(),
                    task: Box::pin(async move {
                        let _ = first_started_tx.send(());
                        let _ = release_first_rx.await;
                    }),
                })
                .is_ok(),
            "the dispatch scheduler accepts the first device-a command"
        );

        tokio::time::timeout(Duration::from_secs(1), first_started_rx)
            .await
            .expect("the first device-a command starts")
            .expect("the first device-a command reports startup");
        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: "gv2mqtt/light/device-a/command".to_string(),
                    task: Box::pin(async move {
                        let _ = same_device_tx.send(());
                    }),
                })
                .is_ok(),
            "the dispatch scheduler accepts the second device-a command"
        );
        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: "gv2mqtt/light/device-b/command".to_string(),
                    task: Box::pin(async move {
                        let _ = other_device_tx.send(());
                    }),
                })
                .is_ok(),
            "the dispatch scheduler accepts the device-b command"
        );
        tokio::time::timeout(Duration::from_secs(1), other_device_rx)
            .await
            .expect("device-b must not wait for device-a")
            .expect("the device-b command completes");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut same_device_rx)
                .await
                .is_err(),
            "the second device-a command must wait in FIFO order"
        );

        let _ = release_first_tx.send(());
        tokio::time::timeout(Duration::from_secs(1), same_device_rx)
            .await
            .expect("the queued device-a command proceeds after release")
            .expect("the queued device-a command completes");
    }

    #[tokio::test]
    async fn mqtt_dispatch_queue_survives_a_handler_panic() {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        drop(state.device_mut("H0001", "device-a").await);
        let scheduler = start_mqtt_dispatch_scheduler(state);
        let (after_panic_tx, after_panic_rx) = tokio::sync::oneshot::channel();

        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: "gv2mqtt/device-a/set-music-sensitivity".to_string(),
                    task: Box::pin(async move {
                        panic!("synthetic handler panic");
                    }),
                })
                .is_ok(),
            "the scheduler accepts the panicking command"
        );
        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: "gv2mqtt/light/device-a/command".to_string(),
                    task: Box::pin(async move {
                        let _ = after_panic_tx.send(());
                    }),
                })
                .is_ok(),
            "the scheduler accepts the command after the panic"
        );

        tokio::time::timeout(Duration::from_secs(1), after_panic_rx)
            .await
            .expect("the device lane continues after a handler panic")
            .expect("the command after the panic reports completion");
    }

    #[tokio::test]
    async fn mqtt_dispatch_applies_sensitivity_before_the_next_music_effect() {
        use crate::platform_api::test::{capture_server, live_path_guard, music_device};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let info = music_device();
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        {
            state
                .device_mut(&info.sku, &info.device)
                .await
                .set_http_device_info(info.clone());
        }

        let device = state
            .device_by_id(&info.device)
            .await
            .expect("the music device is in state");
        let topic_id = topic_safe_id(&device);
        let before = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let (release_sensitivity_tx, release_sensitivity_rx) = tokio::sync::oneshot::channel();
        let (sensitivity_started_tx, sensitivity_started_rx) = tokio::sync::oneshot::channel();
        let (effect_done_tx, mut effect_done_rx) = tokio::sync::oneshot::channel();
        let scheduler = start_mqtt_dispatch_scheduler(state.clone());

        let sensitivity_state = state.clone();
        let sensitivity_id = topic_id.clone();
        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: format!("gv2mqtt/{topic_id}/set-music-sensitivity"),
                    task: Box::pin(async move {
                        let _ = sensitivity_started_tx.send(());
                        let _ = release_sensitivity_rx.await;
                        crate::hass_mqtt::number::mqtt_music_sensitivity_command(
                            Payload("30".to_string()),
                            Params(IdParameter { id: sensitivity_id }),
                            State(sensitivity_state),
                        )
                        .await
                        .expect("the queued sensitivity command succeeds");
                    }),
                })
                .is_ok(),
            "the scheduler accepts the sensitivity command"
        );
        tokio::time::timeout(Duration::from_secs(1), sensitivity_started_rx)
            .await
            .expect("the sensitivity command starts")
            .expect("the sensitivity command reports startup");

        let effect_state = state.clone();
        let effect_id = topic_id.clone();
        assert!(
            scheduler
                .send(MqttDispatchRequest {
                    topic: format!("gv2mqtt/light/{topic_id}/command"),
                    task: Box::pin(async move {
                        let result = mqtt_light_command(
                            Payload(
                                serde_json::json!({
                                    "state": "ON",
                                    "effect": "Music: Rhythm",
                                })
                                .to_string(),
                            ),
                            Params(IdParameter { id: effect_id }),
                            State(effect_state),
                        )
                        .await;
                        let _ = effect_done_tx.send(result);
                    }),
                })
                .is_ok(),
            "the scheduler accepts the Music effect command"
        );

        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut effect_done_rx)
                .await
                .is_err(),
            "the effect must wait for the earlier sensitivity command"
        );
        let _ = release_sensitivity_tx.send(());
        tokio::time::timeout(Duration::from_secs(1), effect_done_rx)
            .await
            .expect("the Music effect proceeds after sensitivity is stored")
            .expect("the effect worker reports completion")
            .expect("the Music effect reaches the capture server");

        let sent = captured.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one Platform request");
        assert_eq!(
            sent[before]["payload"]["capability"]["value"]["sensitivity"], 30,
            "the next Music effect must carry the preceding slider value"
        );
    }

    #[tokio::test]
    async fn music_effect_with_rgb_disables_auto_color_on_the_wire() {
        use crate::platform_api::test::{capture_server, live_path_guard, music_device};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let info = music_device();
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info.clone());
            device.set_music_sensitivity(42);
        }

        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        mqtt_light_command(
            Payload(
                serde_json::json!({
                    "state": "ON",
                    "effect": "Music: Rhythm",
                    "color": {"r": 0x12, "g": 0x34, "b": 0x56},
                })
                .to_string(),
            ),
            Params(IdParameter {
                id: info.device.clone(),
            }),
            State(state),
        )
        .await
        .expect("the HA light command reaches the capture server");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one request");
        let value = &sent[before]["payload"]["capability"]["value"];
        assert_eq!(value["sensitivity"], 42);
        assert_eq!(value["autoColor"], 0);
        assert_eq!(value["rgb"], 0x123456);
    }

    #[tokio::test]
    async fn ordinary_effect_still_ignores_rgb_in_the_same_command() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let info = crate::platform_api::HttpDeviceInfo {
            sku: "H9999".to_string(),
            device: "AA:BB:CC:DD:EE:FF:11:22".to_string(),
            device_name: "Ordinary Scene Test".to_string(),
            device_type: DeviceType::Light,
            capabilities: vec![DeviceCapability {
                kind: DeviceCapabilityKind::Mode,
                instance: "lightScene".to_string(),
                parameters: Some(DeviceParameters::Enum {
                    options: vec![EnumOption {
                        name: "Aurora".to_string(),
                        value: serde_json::json!(7),
                        extras: HashMap::new(),
                    }],
                }),
                alarm_type: None,
                event_state: None,
            }],
        };

        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        {
            state
                .device_mut(&info.sku, &info.device)
                .await
                .set_http_device_info(info.clone());
        }

        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        mqtt_light_command(
            Payload(
                serde_json::json!({
                    "state": "ON",
                    "effect": "Aurora",
                    "color": {"r": 0x12, "g": 0x34, "b": 0x56},
                })
                .to_string(),
            ),
            Params(IdParameter {
                id: info.device.clone(),
            }),
            State(state),
        )
        .await
        .expect("the ordinary effect reaches the capture server");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one request");
        let capability = &sent[before]["payload"]["capability"];
        assert_eq!(capability["instance"], "lightScene");
        assert_eq!(capability["value"], 7);
        assert!(capability["value"].get("rgb").is_none());
        assert!(capability["value"].get("autoColor").is_none());
        assert!(capability["value"].get("sensitivity").is_none());
    }

    /// A device that vanished from the state map between discovery and the
    /// state sweep must be skipped, not turned into an error that aborts the
    /// whole `EntityList::notify_state` loop for every other entity.
    #[tokio::test]
    async fn music_sensitivity_notify_skips_a_device_that_left_the_state_map() {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        let device = ServiceDevice::new("H607C", "AA:BB:CC:DD:EE:FF:11:22");
        let entity = crate::hass_mqtt::number::MusicSensitivityNumber::new(&device, &state)
            .expect("registered music sensitivity route");
        let client = HassClient {
            client: Client::with_auto_id().expect("mosquitto client"),
            discovery: Arc::default(),
        };

        assert!(state.devices().await.is_empty());
        tokio::time::timeout(Duration::from_secs(5), entity.notify_state(&client))
            .await
            .expect("notify must not block")
            .expect("an absent device is skipped, not an error");
    }

    pub(in crate::service) type CapturedPublishes = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// Reads one MQTT packet: the first header byte and the packet body.
    fn read_mqtt_packet(stream: &mut std::net::TcpStream) -> Option<(u8, Vec<u8>)> {
        use std::io::Read;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).ok()?;
        let first = byte[0];
        let mut remaining = 0usize;
        let mut shift = 0;
        loop {
            stream.read_exact(&mut byte).ok()?;
            remaining |= usize::from(byte[0] & 0x7f) << shift;
            if byte[0] & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0u8; remaining];
        stream.read_exact(&mut body).ok()?;
        Some((first, body))
    }

    /// A minimal MQTT 3.1.1 broker for one client: it accepts the
    /// connection and records every PUBLISH as (topic, payload), so a test
    /// can see what the bridge actually sent to Home Assistant.
    pub(in crate::service) fn spawn_capturing_broker() -> (u16, CapturedPublishes) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake broker");
        let port = listener.local_addr().expect("fake broker address").port();
        let captured: CapturedPublishes = Arc::default();
        let sink = captured.clone();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            while let Some((first, body)) = read_mqtt_packet(&mut stream) {
                match first >> 4 {
                    // CONNECT: accept it.
                    1 => {
                        if stream.write_all(&[0x20, 0x02, 0x00, 0x00]).is_err() {
                            return;
                        }
                    }
                    // PUBLISH: record the topic and payload.
                    3 => {
                        let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                        let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).into_owned();
                        let packet_id_len = if (first >> 1) & 0b11 != 0 { 2 } else { 0 };
                        let payload =
                            String::from_utf8_lossy(&body[2 + topic_len + packet_id_len..])
                                .into_owned();
                        sink.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((topic, payload));
                    }
                    // PINGREQ
                    12 => {
                        if stream.write_all(&[0xd0, 0x00]).is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        (port, captured)
    }

    async fn client_connected_to(port: u16) -> HassClient {
        let client = Client::with_auto_id().expect("mosquitto client");
        client
            .connect("127.0.0.1", port.into(), Duration::from_secs(60), None)
            .await
            .expect("the fake broker accepts the connection");
        HassClient {
            client,
            discovery: Arc::default(),
        }
    }

    /// Payloads published to `topic` so far, or after `wait` at most.
    pub(in crate::service) async fn payloads_on(
        captured: &CapturedPublishes,
        topic: &str,
        wait: Duration,
    ) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let seen: Vec<String> = captured
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(t, _)| t == topic)
                .map(|(_, payload)| payload.clone())
                .collect();
            if !seen.is_empty() || tokio::time::Instant::now() >= deadline {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The bridge's own loop on a session with `broker`, once it has registered.
    async fn registered_loop(
        broker: &crate::service::mqtt_test_broker::FakeBroker,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let will_topic = availability_topic();
        let (client, subscriber) = connect_to_broker(&BrokerConnect {
            host: "127.0.0.1",
            port: broker.port(),
            username: None,
            password: None,
            bind_address: None,
            client_id: "govee2mqtt/test",
            will_topic: &will_topic,
            timing: ConnectTiming {
                attempt_timeout: Duration::from_secs(90),
                ..ConnectTiming::default()
            },
        })
        .await
        .expect("the broker accepts the login");
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_hass_disco_prefix("homeassistant".to_string())
            .await;
        state
            .set_hass_client(HassClient {
                client: client.clone(),
                discovery: Arc::default(),
            })
            .await;
        let bridge = tokio::spawn(run_mqtt_loop(state, subscriber, client));
        // The last message of a registration without devices. A connection that ends
        // before it ends the bridge as well.
        while !broker.has_published("gv2mqtt/sensor/global-version/state") {
            assert!(!bridge.is_finished(), "{:?}", bridge.await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bridge
    }

    /// Longer than the loop's own pauses, on any machine.
    const LOOP_HANG: Duration = Duration::from_secs(180);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bridge_ends_when_the_mqtt_library_will_not_reconnect() {
        use crate::service::mqtt_test_broker::{FakeBroker, Reply};
        let broker = FakeBroker::start(Reply::Connack(0));
        let bridge = tokio::time::timeout(LOOP_HANG, registered_loop(&broker))
            .await
            .expect("the bridge registers");
        // Something that does not speak MQTT answers the reconnect.
        broker.script([Reply::Raw(vec![0x00, 0x00])]);
        broker.drop_connections();
        let err = tokio::time::timeout(LOOP_HANG, bridge)
            .await
            .expect("the bridge notices")
            .unwrap()
            .expect_err("the link is dead");
        assert!(format!("{err:#}").contains("will not reconnect"), "{err:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bridge_waits_for_a_broker_that_is_away_and_subscribes_again() {
        use crate::service::mqtt_test_broker::{FakeBroker, Reply};
        let broker = FakeBroker::start(Reply::Connack(0));
        let bridge = tokio::time::timeout(LOOP_HANG, registered_loop(&broker))
            .await
            .expect("the bridge registers");
        let subscriptions = broker.subscriptions();
        broker.script([Reply::Close, Reply::Close]);
        broker.drop_connections();
        tokio::time::timeout(LOOP_HANG, async {
            while broker.subscriptions() < 2 * subscriptions {
                assert!(!bridge.is_finished(), "the bridge gave up");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the bridge subscribes again");
        bridge.abort();
    }

    // One thread: the loop that `spawn_hass_integration` leaves running would end the
    // process once the broker is gone, and it does not run after the test has returned.
    #[tokio::test]
    async fn the_bridge_starts_with_its_login_and_last_will() {
        use crate::service::mqtt_test_broker::{FakeBroker, Reply, Will};
        let broker = FakeBroker::start(Reply::Connack(0));
        let args = HassArguments {
            mqtt_host: Some("127.0.0.1".to_string()),
            mqtt_port: Some(broker.port()),
            mqtt_username: Some("bridge".to_string()),
            mqtt_password: Some("fixture-password".to_string()),
            mqtt_bind_address: None,
            hass_discovery_prefix: "homeassistant".to_string(),
            temperature_scale: Some("C".to_string()),
        };
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        tokio::time::timeout(LOOP_HANG, spawn_hass_integration(state, &args))
            .await
            .expect("the start does not hang")
            .expect("the broker accepts the login");

        let connect = broker.connects().pop().expect("a CONNECT packet");
        assert!(connect.client_id.starts_with("govee2mqtt/"), "{connect:?}");
        assert_eq!(connect.username.as_deref(), Some("bridge"));
        assert_eq!(connect.password.as_deref(), Some("fixture-password"));
        // The default timing is in use.
        assert_eq!(connect.keep_alive, 120);
        assert_eq!(
            connect.will,
            Some(Will {
                topic: availability_topic(),
                payload: "offline".to_string(),
                qos: 0,
                retain: false,
            })
        );
    }

    #[tokio::test]
    async fn a_scene_catalog_without_its_diy_scenes_is_not_retained() {
        use crate::platform_api::test::{
            refusal, scene_reply, ReplyServer, SceneCatalogFixture, DIY_SCENES, SCENES,
        };
        let (port, published) = spawn_capturing_broker();
        let hass = client_connected_to(port).await;
        let server = ReplyServer::new().await;
        let mut fixture = SceneCatalogFixture::answered_by(&server).await;
        let color = serde_json::json!({"type": "devices.capabilities.color_setting", "instance": "colorRgb"});
        fixture
            .info
            .capabilities
            .push(serde_json::from_value(color).unwrap());
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_hass_disco_prefix("homeassistant".to_string())
            .await;
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };

        server.reply(SCENES, scene_reply(&["Bonfire"]));
        for diy in [refusal("devices not exist"), scene_reply(&["Mine"])] {
            fixture.forget_scene_lists();
            state.clear_scene_catalogs().await;
            server.reply(DIY_SCENES, diy);
            hass.publish_device_discovery(&device, &state, true, false)
                .await
                .unwrap();
        }

        let topic = format!("gv2mqtt/{}/scene-catalog", topic_safe_id(&device));
        let retained = payloads_on(&published, &topic, Duration::from_secs(5)).await;
        assert_eq!(retained.len(), 1, "{retained:?}");
        assert!(retained[0].contains("Mine"), "{retained:?}");
    }

    const TV_BACKLIGHT_ID: &str = "AA:BB:CC:DD:EE:FF:42:2A";

    fn dream_view_capability() -> DeviceCapability {
        DeviceCapability {
            kind: DeviceCapabilityKind::Toggle,
            instance: "dreamViewToggle".to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        }
    }

    /// A TV backlight that advertises `dreamViewToggle`, optionally
    /// discovered on the LAN. The address is loopback but not 127.0.0.1,
    /// where the `lan_api` loopback test counts datagrams on the command
    /// port; nothing listens here and UDP sends still succeed.
    async fn tv_backlight_state(on_lan: bool) -> StateHandle {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H605C".to_string(),
                device: TV_BACKLIGHT_ID.to_string(),
                device_name: "TV Backlight".to_string(),
                device_type: DeviceType::Light,
                capabilities: vec![dream_view_capability()],
            });
            if on_lan {
                device.set_lan_device(crate::lan_api::LanDevice {
                    ip: "127.0.0.2".parse().expect("loopback address"),
                    device: TV_BACKLIGHT_ID.to_string(),
                    sku: "H605C".to_string(),
                    ble_version_hard: String::new(),
                    ble_version_soft: String::new(),
                    wifi_version_hard: String::new(),
                    wifi_version_soft: String::new(),
                });
            }
        }
        state
    }

    /// A connected client of a fake broker, for the AWS IoT session of a test.
    pub(in crate::service) async fn connected_client(port: u16) -> Client {
        let client = Client::with_auto_id().expect("mosquitto client");
        client
            .connect("127.0.0.1", port.into(), Duration::from_secs(60), None)
            .await
            .expect("the fake broker accepts the connection");
        client
    }

    /// Point the TV backlight at the socket that checks for unexpected LAN traffic.
    fn tv_backlight_lan_record(socket: &tokio::net::UdpSocket) -> crate::lan_api::LanDevice {
        crate::lan_api::LanDevice {
            ip: socket.local_addr().expect("device socket address").ip(),
            device: TV_BACKLIGHT_ID.to_string(),
            sku: "H605C".to_string(),
            ble_version_hard: String::new(),
            ble_version_soft: String::new(),
            wifi_version_hard: String::new(),
            wifi_version_soft: String::new(),
        }
    }

    /// The command Home Assistant sends to the Dream View Toggle's command
    /// topic, through the handler that serves it.
    pub(in crate::service) async fn dream_view_command(
        state: &StateHandle,
        id: &str,
        command: &str,
    ) -> anyhow::Result<()> {
        mqtt_switch_command(
            Payload(command.to_string()),
            Params(IdAndInst {
                id: id.to_string(),
                instance: "dreamViewToggle".to_string(),
            }),
            State(state.clone()),
        )
        .await
    }

    /// The video-mode write only moves the bridge's own latch. The
    /// coordinator does not poll a LAN device after a control, so the switch
    /// has to be told right away or it sits on its old state until the next
    /// periodic query. The frame goes over AWS IoT even for a device that
    /// has a LAN record.
    #[tokio::test]
    async fn video_mode_write_publishes_the_latched_switch_state() {
        let (ha_port, ha) = spawn_capturing_broker();
        let (iot_port, iot) = spawn_capturing_broker();
        let entry = tv_backlight_undoc_entry();
        let iot_topic = entry
            .device_topic()
            .expect("the H605C entry has an IoT topic")
            .to_string();
        let state = tv_backlight_state(true).await;
        state
            .set_hass_client(client_connected_to(ha_port).await)
            .await;
        state
            .install_iot_client(crate::service::iot::IotClient::from_client(
                connected_client(iot_port).await,
            ))
            .await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_undoc_device_info(entry, None);
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let topic = switch_instance_state_topic(&device, "dreamViewToggle");

        dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
            .await
            .expect("the IoT write and the state publish succeed");

        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            Some(true)
        );
        assert_eq!(
            payloads_on(&iot, &iot_topic, Duration::from_secs(3))
                .await
                .len(),
            1
        );
        assert_eq!(
            payloads_on(&ha, &topic, Duration::from_secs(3)).await,
            ["ON"],
            "the Dream View Toggle state topic must carry the latch"
        );
    }

    /// The undocumented-API entry (with its AWS IoT topic) of an H605C, from
    /// the checked-in device list.
    fn tv_backlight_undoc_entry() -> crate::undoc_api::DeviceEntry {
        crate::platform_api::from_json::<crate::undoc_api::DevicesResponse, _>(include_str!(
            "../../test-data/undoc-device-list-issue-21.json"
        ))
        .expect("the undocumented device list parses")
        .devices
        .into_iter()
        .find(|entry| entry.sku == "H605C")
        .expect("the fixture lists an H605C")
    }

    /// The frame goes over AWS IoT, once, whatever the LAN record says: the
    /// device answered a moment ago, answered long ago or never did.
    #[tokio::test]
    async fn video_mode_goes_over_iot_whatever_the_lan_record_says() {
        let entry = tv_backlight_undoc_entry();
        let topic = entry
            .device_topic()
            .expect("the H605C entry has an IoT topic")
            .to_string();

        for last_answer in [
            Some(chrono::Utc::now()),
            Some(chrono::Utc::now() - chrono::Duration::minutes(30)),
            None,
        ] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_state(true).await;
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(
                    connected_client(port).await,
                ))
                .await;
            {
                let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
                device.set_undoc_device_info(entry.clone(), None);
                device.last_lan_device_update = last_answer;
                device.last_lan_device_status_update = last_answer;
            }

            dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
                .await
                .expect("the video-mode write succeeds");

            let frames = payloads_on(&captured, &topic, Duration::from_secs(3)).await;
            assert_eq!(frames.len(), 1, "last LAN answer {last_answer:?}");
            assert!(
                frames[0].contains("ptReal"),
                "unexpected IoT payload: {}",
                frames[0]
            );
            assert_eq!(
                state
                    .device_by_id(TV_BACKLIGHT_ID)
                    .await
                    .and_then(|d| d.video_mode()),
                Some(true),
                "last LAN answer {last_answer:?}"
            );
        }
    }

    /// Nobody has seen the frame work over the LAN, and UDP gives no reply,
    /// so a strip that ignored it would still show the switch as on. With a
    /// fresh LAN record and an AWS IoT session the frame goes to IoT and
    /// nothing goes to the device's LAN address.
    #[tokio::test]
    async fn video_mode_on_sends_nothing_over_the_lan() {
        let (_port, device_lan) = crate::lan_api::bind_loopback_device().await;
        let entry = tv_backlight_undoc_entry();
        let topic = entry
            .device_topic()
            .expect("the H605C entry has an IoT topic")
            .to_string();
        let (port, captured) = spawn_capturing_broker();
        let state = tv_backlight_state(false).await;
        state
            .install_iot_client(crate::service::iot::IotClient::from_client(
                connected_client(port).await,
            ))
            .await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_lan_device(tv_backlight_lan_record(&device_lan));
            device.set_undoc_device_info(entry, None);
            let now = Some(chrono::Utc::now());
            device.last_lan_device_update = now;
            device.last_lan_device_status_update = now;
        }

        dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
            .await
            .expect("the video-mode write succeeds");

        let frames = payloads_on(&captured, &topic, Duration::from_secs(3)).await;
        assert_eq!(frames.len(), 1, "IoT frames: {frames:?}");
        // The old LAN route sent its second copy 300 ms after the first.
        let mut datagram = [0u8; 2048];
        let heard = tokio::time::timeout(
            Duration::from_millis(900),
            device_lan.recv_from(&mut datagram),
        )
        .await;
        assert!(
            heard.is_err(),
            "a datagram reached the device's LAN address"
        );
    }

    /// Without an AWS IoT session, or without an account entry for the
    /// device, there is no route for the frame. ON then says so, names the
    /// Govee account login, sends nothing (not over the LAN either), leaves
    /// the record as it was and publishes nothing.
    #[tokio::test]
    async fn video_mode_on_without_a_session_errors_and_changes_nothing() {
        let (_port, device_lan) = crate::lan_api::bind_loopback_device().await;
        let entry = tv_backlight_undoc_entry();
        let topic = entry
            .device_topic()
            .expect("the H605C entry has an IoT topic")
            .to_string();

        // (session, account entry): one of the two is missing each time.
        for (with_session, with_entry) in [(false, true), (true, false)] {
            let (ha_port, ha) = spawn_capturing_broker();
            let (iot_port, iot) = spawn_capturing_broker();
            let state = tv_backlight_state(false).await;
            state
                .set_hass_client(client_connected_to(ha_port).await)
                .await;
            if with_session {
                state
                    .install_iot_client(crate::service::iot::IotClient::from_client(
                        connected_client(iot_port).await,
                    ))
                    .await;
            }
            {
                let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
                device.set_lan_device(tv_backlight_lan_record(&device_lan));
                if with_entry {
                    device.set_undoc_device_info(entry.clone(), None);
                }
                let now = Some(chrono::Utc::now());
                device.last_lan_device_update = now;
                device.last_lan_device_status_update = now;
                device.set_video_mode(false);
            }
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let state_topic = switch_instance_state_topic(&device, "dreamViewToggle");

            let error = dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
                .await
                .expect_err("there is no route for the frame");

            let message = format!("{error:#}");
            assert!(
                message.contains("Govee account"),
                "session {with_session}, entry {with_entry}: {message}"
            );
            assert_eq!(
                state
                    .device_by_id(TV_BACKLIGHT_ID)
                    .await
                    .and_then(|d| d.video_mode()),
                Some(false),
                "the record must stay as it was"
            );
            assert!(
                payloads_on(&ha, &state_topic, Duration::from_millis(500))
                    .await
                    .is_empty(),
                "nothing may be published"
            );
            assert!(
                payloads_on(&iot, &topic, Duration::from_millis(100))
                    .await
                    .is_empty(),
                "nothing may be sent over IoT"
            );
            let mut datagram = [0u8; 2048];
            let heard = tokio::time::timeout(
                Duration::from_millis(500),
                device_lan.recv_from(&mut datagram),
            )
            .await;
            assert!(heard.is_err(), "nothing may be sent over the LAN");
        }
    }

    /// Home Assistant keeps the last state an entity reported and the state
    /// messages are not retained, so after a bridge restart (latch unknown)
    /// the switch has to be sent the reset payload or it keeps showing a
    /// state nobody has verified.
    #[tokio::test]
    async fn dream_view_toggle_publishes_its_latch_and_resets_when_unknown() {
        for (latch, expected) in [(Some(true), "ON"), (Some(false), "OFF"), (None, "None")] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_state(false).await;
            if let Some(on) = latch {
                state
                    .device_mut("H605C", TV_BACKLIGHT_ID)
                    .await
                    .set_video_mode(on);
            }
            let client = client_connected_to(port).await;
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let switch = crate::hass_mqtt::switch::CapabilitySwitch::new(
                &device,
                &state,
                &dream_view_capability(),
            )
            .await
            .expect("the capability builds a switch");
            let topic = switch_instance_state_topic(&device, "dreamViewToggle");

            switch
                .notify_state(&client)
                .await
                .expect("the state publish succeeds");

            assert_eq!(
                payloads_on(&captured, &topic, Duration::from_secs(3)).await,
                [expected],
                "latch {latch:?}"
            );
        }
    }

    /// The same TV backlight when it is controlled through the Platform API
    /// only: Dream View plus the power, colour and scene controls.
    fn tv_backlight_info() -> crate::platform_api::HttpDeviceInfo {
        let on_off = serde_json::json!({
            "dataType": "ENUM",
            "options": [{"name": "on", "value": 1}, {"name": "off", "value": 0}]
        });
        serde_json::from_value(serde_json::json!({
            "sku": "H605C",
            "device": TV_BACKLIGHT_ID,
            "deviceName": "TV Backlight",
            "type": "devices.types.light",
            "capabilities": [
                {
                    "type": "devices.capabilities.on_off",
                    "instance": "powerSwitch",
                    "parameters": on_off
                },
                {
                    "type": "devices.capabilities.color_setting",
                    "instance": "colorRgb",
                    "parameters": {
                        "dataType": "INTEGER",
                        "range": {"min": 0, "max": 16777215, "precision": 1}
                    }
                },
                {
                    "type": "devices.capabilities.color_setting",
                    "instance": "colorTemperatureK",
                    "parameters": {
                        "dataType": "INTEGER",
                        "range": {"min": 2000, "max": 9000, "precision": 1}
                    }
                },
                {
                    "type": "devices.capabilities.dynamic_scene",
                    "instance": "lightScene",
                    "parameters": {
                        "dataType": "ENUM",
                        "options": [{"name": "Aurora", "value": 1}]
                    }
                },
                {
                    "type": "devices.capabilities.toggle",
                    "instance": "dreamViewToggle"
                }
            ]
        }))
        .expect("the TV backlight metadata parses")
    }

    /// `powered_on` is what the Platform API last reported for the power
    /// switch, with the colour red; `None` means no state report yet.
    async fn tv_backlight_on_platform(base_url: &str, powered_on: Option<bool>) -> StateHandle {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_http_device_info(tv_backlight_info());
            if let Some(on) = powered_on {
                device.set_http_device_state(
                    serde_json::from_value(serde_json::json!({
                        "sku": "H605C",
                        "device": TV_BACKLIGHT_ID,
                        "capabilities": [
                            {
                                "type": "devices.capabilities.on_off",
                                "instance": "powerSwitch",
                                "state": {"value": u32::from(on)}
                            },
                            {
                                "type": "devices.capabilities.color_setting",
                                "instance": "colorRgb",
                                "state": {"value": 0xff0000}
                            }
                        ]
                    }))
                    .expect("the TV backlight state parses"),
                );
            }
        }
        state
    }

    /// (instance, value) of every Platform API control request the capture
    /// server saw after the first `skip` of them.
    fn platform_controls_after(
        captured: &std::sync::Mutex<Vec<serde_json::Value>>,
        skip: usize,
    ) -> Vec<(String, serde_json::Value)> {
        captured.lock().unwrap_or_else(|e| e.into_inner())[skip..]
            .iter()
            .map(|body| {
                (
                    body["payload"]["capability"]["instance"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    body["payload"]["capability"]["value"].clone(),
                )
            })
            .collect()
    }

    /// A colour write powers a light on, so leaving video mode on a light
    /// that was off must switch it off again; one that was on stays on.
    #[tokio::test]
    async fn leaving_video_mode_switches_a_light_that_was_off_back_off() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();

        for (powered_on, expected) in [
            (
                false,
                vec![
                    ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                    ("powerSwitch".to_string(), serde_json::json!(0)),
                ],
            ),
            (
                true,
                vec![("colorRgb".to_string(), serde_json::json!(0xff0000))],
            ),
        ] {
            let state = tv_backlight_on_platform(&base_url, Some(powered_on)).await;
            state
                .device_mut("H605C", TV_BACKLIGHT_ID)
                .await
                .set_video_mode(true);
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

            state
                .device_leave_video_mode(&device)
                .await
                .expect("leaving video mode succeeds");

            assert_eq!(
                platform_controls_after(&captured, before),
                expected,
                "light powered on: {powered_on}"
            );
            assert_eq!(
                state
                    .device_by_id(TV_BACKLIGHT_ID)
                    .await
                    .and_then(|d| d.video_mode()),
                Some(false)
            );
        }
    }

    /// The `Device` a control command holds is a clone taken before it
    /// acquires the per-device permit, so a light switched off while the
    /// command queued still reads on in it. Leaving video mode must read the
    /// power state again, or the colour write wakes the light and nothing
    /// switches it off.
    #[tokio::test]
    async fn leaving_video_mode_reads_the_power_state_after_the_control_queue() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(true)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        let snapshot = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");

        // The light is switched off AFTER the caller took its snapshot.
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_state(
                serde_json::from_value(serde_json::json!({
                    "sku": "H605C",
                    "device": TV_BACKLIGHT_ID,
                    "capabilities": [
                        {
                            "type": "devices.capabilities.on_off",
                            "instance": "powerSwitch",
                            "state": {"value": 0}
                        },
                        {
                            "type": "devices.capabilities.color_setting",
                            "instance": "colorRgb",
                            "state": {"value": 0xff0000}
                        }
                    ]
                }))
                .expect("the TV backlight state parses"),
            );
        assert!(
            snapshot.device_state().is_some_and(|s| s.on),
            "the snapshot must still read on"
        );
        assert!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.device_state())
                .is_some_and(|s| !s.on),
            "the stored state must read off"
        );
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        state
            .device_leave_video_mode(&snapshot)
            .await
            .expect("leaving video mode succeeds");

        assert_eq!(
            platform_controls_after(&captured, before),
            vec![
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "a light switched off while the command queued must be switched off again"
        );
    }

    /// Govee's device list can leave a device's `type` out (the H605C in the
    /// checked-in list parses as `NONE`). Such a device has no light-only
    /// power command, so the light is switched off again through the same
    /// power switch the device advertises and the switch entity uses.
    #[tokio::test]
    async fn leaving_video_mode_switches_off_a_light_with_no_declared_type() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        {
            let mut info = tv_backlight_info();
            info.device_type = DeviceType::Other("NONE".to_string());
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_http_device_info(info);
            device.set_video_mode(true);
        }
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        let result = state.device_leave_video_mode(&device).await;

        assert_eq!(
            platform_controls_after(&captured, before),
            vec![
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "a light reported off must be switched off again"
        );
        result.expect("leaving video mode succeeds");
    }

    /// A power command sent over the Platform API returns before the stored
    /// state catches up: the bridge polls five seconds later. A Dream View
    /// OFF queued right behind an OFF must still see the light as off, or
    /// the colour write wakes it and nothing switches it off again.
    #[tokio::test]
    async fn leaving_video_mode_honours_a_power_off_the_device_has_not_reported() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(true)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        state
            .device_power_on(&device, false)
            .await
            .expect("the power-off is accepted");
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        assert!(
            device.device_state().is_some_and(|s| s.on),
            "the stored state must not have caught up yet"
        );

        state
            .device_leave_video_mode(&device)
            .await
            .expect("leaving video mode succeeds");

        assert_eq!(
            platform_controls_after(&captured, before),
            vec![
                ("powerSwitch".to_string(), serde_json::json!(0)),
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "the light the bridge was just told to switch off must be switched off again"
        );
    }

    /// Switching on goes over AWS IoT, and with a LAN record that has gone
    /// quiet switching off has to as well: the generic colour and power
    /// setters try a LAN record first and give up when it does not answer,
    /// which would leave camera sync running and the latch on.
    #[tokio::test]
    async fn leaving_video_mode_uses_iot_when_the_lan_record_is_stale() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, platform) = capture_server();
        let (port, captured) = spawn_capturing_broker();
        let client = Client::with_auto_id().expect("mosquitto client");
        client
            .connect("127.0.0.1", port.into(), Duration::from_secs(60), None)
            .await
            .expect("the fake broker accepts the connection");
        let entry = tv_backlight_undoc_entry();
        let topic = entry
            .device_topic()
            .expect("the H605C entry has an IoT topic")
            .to_string();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        state
            .install_iot_client(crate::service::iot::IotClient::from_client(client))
            .await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_lan_device(crate::lan_api::LanDevice {
                ip: "127.0.0.2".parse().expect("loopback address"),
                device: TV_BACKLIGHT_ID.to_string(),
                sku: "H605C".to_string(),
                ble_version_hard: String::new(),
                ble_version_soft: String::new(),
                wifi_version_hard: String::new(),
                wifi_version_soft: String::new(),
            });
            device.last_lan_device_update =
                Some(chrono::Utc::now() - chrono::Duration::minutes(30));
            device.set_undoc_device_info(entry, None);
            device.set_video_mode(true);
        }
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let before = platform.lock().unwrap_or_else(|e| e.into_inner()).len();

        let result = state.device_leave_video_mode(&device).await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        let frames = payloads_on(&captured, &topic, Duration::from_secs(3)).await;
        assert_eq!(frames.len(), 2, "IoT frames: {frames:?}");
        assert!(
            frames[0].contains("colorwc") && frames[0].contains("\"r\":255"),
            "the colour write must go over IoT: {}",
            frames[0]
        );
        assert!(
            frames[1].contains("\"cmd\":\"turn\"") && frames[1].contains("\"val\":0"),
            "a light reported off must be switched off over IoT: {}",
            frames[1]
        );
        assert!(
            platform_controls_after(&platform, before).is_empty(),
            "nothing may go over the Platform API"
        );
        result.expect("leaving video mode succeeds");
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            Some(false)
        );
    }

    /// A colour or colour temperature write over the Platform API ends video
    /// mode. Home Assistant has to be told when the write moves the latch,
    /// or the switch keeps showing ON until something else publishes: the
    /// delayed Platform poll does nothing for a device whose `type` the
    /// Platform API leaves out.
    #[tokio::test]
    async fn a_platform_colour_write_publishes_the_exit_from_video_mode() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, _) = capture_server();
        for temperature in [false, true] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_on_platform(&base_url, Some(true)).await;
            state
                .device_mut("H605C", TV_BACKLIGHT_ID)
                .await
                .set_video_mode(true);
            state.set_hass_client(client_connected_to(port).await).await;
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let topic = switch_instance_state_topic(&device, "dreamViewToggle");

            if temperature {
                state.device_set_color_temperature(&device, 4000).await
            } else {
                state.device_set_color_rgb(&device, 0, 0, 255).await
            }
            .expect("the colour write succeeds");

            assert_eq!(
                state
                    .device_by_id(TV_BACKLIGHT_ID)
                    .await
                    .and_then(|d| d.video_mode()),
                Some(false)
            );
            assert_eq!(
                payloads_on(&captured, &topic, Duration::from_secs(3)).await,
                ["OFF"],
                "colour temperature write: {temperature}"
            );
        }
    }

    /// A device with a quiet LAN record and no AWS IoT session (an API-key
    /// install) still has the Platform API. The generic setters would try the
    /// LAN record first and give up when it does not answer, so leaving video
    /// mode goes around it.
    #[tokio::test]
    async fn leaving_video_mode_uses_the_platform_api_when_the_lan_record_is_stale() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_lan_device(crate::lan_api::LanDevice {
                ip: "127.0.0.2".parse().expect("loopback address"),
                device: TV_BACKLIGHT_ID.to_string(),
                sku: "H605C".to_string(),
                ble_version_hard: String::new(),
                ble_version_soft: String::new(),
                wifi_version_hard: String::new(),
                wifi_version_soft: String::new(),
            });
            device.last_lan_device_update =
                Some(chrono::Utc::now() - chrono::Duration::minutes(30));
            device.set_video_mode(true);
        }
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

        let result = state.device_leave_video_mode(&device).await;

        assert_eq!(
            platform_controls_after(&captured, before),
            vec![
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "the colour write and the power-off must go over the Platform API"
        );
        result.expect("leaving video mode succeeds");
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            Some(false)
        );
    }

    /// A colour or colour temperature sent over the Platform API is not in
    /// the stored state until the bridge polls five seconds later, and it
    /// powers the light on. Dream View switched on and off again right after
    /// must write that colour back, not the older reported one, and must not
    /// switch off a light the colour write has just switched on. (A colour
    /// write ends video mode, so the switch-on comes after it here.)
    #[tokio::test]
    async fn leaving_video_mode_restores_a_colour_the_device_has_not_reported() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        for temperature in [false, true] {
            let state = tv_backlight_on_platform(&base_url, Some(false)).await;
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

            if temperature {
                state.device_set_color_temperature(&device, 4000).await
            } else {
                state.device_set_color_rgb(&device, 0, 0, 255).await
            }
            .expect("the colour write succeeds");
            state
                .device_mut("H605C", TV_BACKLIGHT_ID)
                .await
                .set_video_mode(true);
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            state
                .device_leave_video_mode(&device)
                .await
                .expect("leaving video mode succeeds");

            let (instance, value) = if temperature {
                ("colorTemperatureK", serde_json::json!(4000))
            } else {
                ("colorRgb", serde_json::json!(255))
            };
            assert_eq!(
                platform_controls_after(&captured, before),
                vec![
                    (instance.to_string(), value.clone()),
                    (instance.to_string(), value),
                ],
                "colour temperature write: {temperature}"
            );
        }
    }

    /// After a bridge restart the latch is unknown and a colour write does
    /// not invent a state, so whatever the colour setter published said
    /// "unknown". Home Assistant has to be told OFF once the latch is set.
    #[tokio::test]
    async fn leaving_video_mode_publishes_the_latch_when_it_was_unknown() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, _) = capture_server();
        let (port, captured) = spawn_capturing_broker();
        let state = tv_backlight_on_platform(&base_url, None).await;
        state.set_hass_client(client_connected_to(port).await).await;
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        assert_eq!(device.video_mode(), None);
        let topic = switch_instance_state_topic(&device, "dreamViewToggle");

        state
            .device_leave_video_mode(&device)
            .await
            .expect("leaving video mode succeeds");

        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            Some(false)
        );
        assert_eq!(
            payloads_on(&captured, &topic, Duration::from_secs(3)).await,
            ["OFF"],
            "the Dream View Toggle state topic must carry the latch"
        );
    }

    /// A LAN music palette ends video mode. The coordinator does not poll a
    /// LAN device after a control, so the switch has to be told right away;
    /// a palette written while the latch was not on publishes nothing extra.
    #[tokio::test]
    async fn a_music_palette_write_publishes_the_exit_from_video_mode() {
        for (latch, expected) in [(Some(true), vec!["OFF"]), (None, vec![])] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_state(true).await;
            state.set_hass_client(client_connected_to(port).await).await;
            if let Some(on) = latch {
                state
                    .device_mut("H605C", TV_BACKLIGHT_ID)
                    .await
                    .set_video_mode(on);
            }
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let topic = switch_instance_state_topic(&device, "dreamViewToggle");

            state
                .device_set_music_palette(
                    &device,
                    &crate::ble::SetMusicPalette {
                        profile: 0x72,
                        colors: vec![[0xff, 0x00, 0x00]],
                        sensitivity: 50,
                    },
                )
                .await
                .expect("the LAN write and the state publish succeed");

            let wait = if expected.is_empty() {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(3)
            };
            assert_eq!(
                payloads_on(&captured, &topic, wait).await,
                expected,
                "latch {latch:?}"
            );
        }
    }

    /// Same for a scene: it ends video mode, and nothing polls the device
    /// afterwards when it is LAN-pollable, so the switch is told directly.
    #[tokio::test]
    async fn a_scene_write_publishes_the_exit_from_video_mode() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, _) = capture_server();

        for (latch, expected) in [(Some(true), vec!["OFF"]), (None, vec![])] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_on_platform(&base_url, None).await;
            state.set_hass_client(client_connected_to(port).await).await;
            if let Some(on) = latch {
                state
                    .device_mut("H605C", TV_BACKLIGHT_ID)
                    .await
                    .set_video_mode(on);
            }
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let topic = switch_instance_state_topic(&device, "dreamViewToggle");

            state
                .device_set_scene(&device, "Aurora")
                .await
                .expect("the scene write and the state publish succeed");

            let wait = if expected.is_empty() {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(3)
            };
            assert_eq!(
                payloads_on(&captured, &topic, wait).await,
                expected,
                "latch {latch:?}"
            );
        }
    }

    /// A solid colour on one segment also ends video mode. It is written
    /// over the Platform API, but a LAN-pollable device is not polled
    /// afterwards, so the switch is told directly.
    #[tokio::test]
    async fn a_segment_colour_write_publishes_the_exit_from_video_mode() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, controls) = capture_server();
        let segments: crate::platform_api::DeviceCapability =
            serde_json::from_value(serde_json::json!({
                "type": "devices.capabilities.segment_color_setting",
                "instance": "segmentedColorRgb",
                "parameters": {
                    "dataType": "STRUCT",
                    "fields": [
                        {
                            "fieldName": "segment",
                            "dataType": "Array",
                            "options": [{"value": 0}, {"value": 1}],
                            "required": true
                        },
                        {
                            "fieldName": "rgb",
                            "dataType": "INTEGER",
                            "range": {"min": 0, "max": 16777215, "precision": 1},
                            "required": true
                        }
                    ]
                }
            }))
            .expect("the segment capability parses");

        for (latch, expected) in [(Some(true), vec!["OFF"]), (None, vec![])] {
            let (port, captured) = spawn_capturing_broker();
            let state = tv_backlight_state(true).await;
            state
                .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                    "test-key", &base_url,
                ))
                .await;
            {
                let mut canonical = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
                let mut info = tv_backlight_info();
                info.capabilities.push(segments.clone());
                canonical.set_http_device_info(info);
                if let Some(on) = latch {
                    canonical.set_video_mode(on);
                }
            }
            state.set_hass_client(client_connected_to(port).await).await;
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            let topic = switch_instance_state_topic(&device, "dreamViewToggle");
            let before = controls.lock().unwrap_or_else(|e| e.into_inner()).len();

            mqtt_light_segment_command(
                Payload(r#"{"state":"ON","color":{"r":255,"g":0,"b":0}}"#.to_string()),
                Params(IdAndSeg {
                    id: TV_BACKLIGHT_ID.to_string(),
                    segment: "1".to_string(),
                }),
                State(state.clone()),
            )
            .await
            .expect("the segment write and the state publish succeed");

            assert_eq!(
                platform_controls_after(&controls, before),
                [(
                    "segmentedColorRgb".to_string(),
                    serde_json::json!({"segment": [1], "rgb": 0xff0000})
                )],
                "latch {latch:?}"
            );
            let wait = if expected.is_empty() {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(3)
            };
            assert_eq!(
                payloads_on(&captured, &topic, wait).await,
                expected,
                "latch {latch:?}"
            );
        }
    }

    /// A model that is not the H605C may advertise the toggle without
    /// having a camera. It keeps the cloud call: ON and OFF send the two
    /// Platform toggle requests and nothing else, and the switch keeps
    /// the state handling it always had: nothing published for an empty
    /// state (no reset), and a numeric cloud state forwarded.
    #[tokio::test]
    async fn an_unlisted_model_keeps_the_cloud_toggle_and_its_switch_state() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, platform) = capture_server();
        let info: crate::platform_api::HttpDeviceInfo = serde_json::from_value(serde_json::json!({
            "sku": "H6199",
            "device": TV_BACKLIGHT_ID,
            "deviceName": "Camera Backlight",
            "type": "devices.types.light",
            "capabilities": [{
                "type": "devices.capabilities.toggle",
                "instance": "dreamViewToggle",
                "parameters": {
                    "dataType": "ENUM",
                    "options": [{"name": "on", "value": 1}, {"name": "off", "value": 0}]
                }
            }]
        }))
        .expect("the unlisted model's metadata parses");
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", &base_url,
            ))
            .await;
        state
            .device_mut("H6199", TV_BACKLIGHT_ID)
            .await
            .set_http_device_info(info.clone());
        let before = platform.lock().unwrap_or_else(|e| e.into_inner()).len();

        dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
            .await
            .expect("ON reaches the Platform API");
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("OFF reaches the Platform API");

        assert_eq!(
            platform_controls_after(&platform, before),
            [
                ("dreamViewToggle".to_string(), serde_json::json!(1)),
                ("dreamViewToggle".to_string(), serde_json::json!(0)),
            ]
        );
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            None,
            "the bridge keeps no latch for a model it does not drive itself"
        );

        // The switch's state: an empty state publishes nothing, so no reset
        // either; a numeric state the cloud reports is forwarded.
        let (port, captured) = spawn_capturing_broker();
        let client = client_connected_to(port).await;
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let switch =
            crate::hass_mqtt::switch::CapabilitySwitch::new(&device, &state, &info.capabilities[0])
                .await
                .expect("the capability builds a switch");
        let topic = switch_instance_state_topic(&device, "dreamViewToggle");

        switch
            .notify_state(&client)
            .await
            .expect("an empty state is not an error");
        assert!(
            payloads_on(&captured, &topic, Duration::from_millis(500))
                .await
                .is_empty(),
            "an unknown state must not be published as a reset"
        );

        state
            .device_mut("H6199", TV_BACKLIGHT_ID)
            .await
            .set_http_device_state(
                serde_json::from_value(serde_json::json!({
                    "sku": "H6199",
                    "device": TV_BACKLIGHT_ID,
                    "capabilities": [{
                        "type": "devices.capabilities.toggle",
                        "instance": "dreamViewToggle",
                        "state": {"value": 1}
                    }]
                }))
                .expect("the cloud state parses"),
            );
        let device = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .expect("device is in the state map");
        let switch =
            crate::hass_mqtt::switch::CapabilitySwitch::new(&device, &state, &info.capabilities[0])
                .await
                .expect("the capability builds a switch");
        switch
            .notify_state(&client)
            .await
            .expect("the state publish succeeds");
        assert_eq!(
            payloads_on(&captured, &topic, Duration::from_secs(3)).await,
            ["ON"]
        );
    }

    /// A switch-off for a device the bridge has recorded as out of video
    /// mode sends nothing: writing the colour would wake a dark strip and
    /// wipe a running scene. That holds for a light that is off, for one
    /// that is on with a scene, and for one whose power is unknown.
    #[tokio::test]
    async fn switching_dream_view_off_when_it_is_recorded_off_sends_nothing() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, platform) = capture_server();

        for (powered_on, scene) in [
            (Some(false), None),
            (Some(true), Some("Aurora")),
            (None, None),
        ] {
            let state = tv_backlight_on_platform(&base_url, powered_on).await;
            {
                let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
                device.set_active_scene(scene);
                device.set_video_mode(false);
            }
            let before = platform.lock().unwrap_or_else(|e| e.into_inner()).len();

            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
                .await
                .expect("an OFF for a switch that is already off is not an error");

            assert!(
                platform_controls_after(&platform, before).is_empty(),
                "light powered on {powered_on:?}, scene {scene:?}"
            );
            let device = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .expect("device is in the state map");
            assert_eq!(device.video_mode(), Some(false));
            assert_eq!(device.active_scene_name(), scene);
        }
    }

    /// With the record on or unknown the exit is sent: the colour goes back,
    /// and a light that was off is switched off again, in that order.
    #[tokio::test]
    async fn switching_dream_view_off_from_an_unknown_record_sends_colour_then_power_off() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, platform) = capture_server();

        for record in [None, Some(true)] {
            let state = tv_backlight_on_platform(&base_url, Some(false)).await;
            if let Some(on) = record {
                state
                    .device_mut("H605C", TV_BACKLIGHT_ID)
                    .await
                    .set_video_mode(on);
            }
            let before = platform.lock().unwrap_or_else(|e| e.into_inner()).len();

            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
                .await
                .expect("the exit is sent");

            assert_eq!(
                platform_controls_after(&platform, before),
                [
                    ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                    ("powerSwitch".to_string(), serde_json::json!(0)),
                ],
                "record {record:?}"
            );
            assert_eq!(
                state
                    .device_by_id(TV_BACKLIGHT_ID)
                    .await
                    .and_then(|d| d.video_mode()),
                Some(false),
                "record {record:?}"
            );
        }
    }

    /// A LAN write can leave the bridge without a status reply. Once the
    /// LAN record ages out, a second OFF must still reach a usable route.
    #[tokio::test]
    async fn dream_view_off_can_retry_after_a_failed_lan_read() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let (_port, socket) = crate::lan_api::bind_loopback_device().await;
        let (client, _scan) = crate::lan_api::Client::new(crate::lan_api::DiscoOptions {
            enable_multicast: false,
            query_policy: crate::lan_api::LanQueryPolicy {
                attempts: 1,
                initial_backoff: Duration::from_millis(50),
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        state.set_lan_client(client).await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_lan_device(tv_backlight_lan_record(&socket));
            device.set_video_mode(true);
        }
        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        let error = dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect_err("the LAN device did not reply");
        assert!(
            error.to_string().contains("timed out waiting for status"),
            "{error:#}"
        );
        let mut buf = [0; 1024];
        for expected in ["colorwc", "devStatus", "turn", "devStatus"] {
            let (len, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
                .await
                .expect("the colour and power writes were both attempted")
                .unwrap();
            let packet: serde_json::Value = serde_json::from_slice(&buf[..len]).unwrap();
            assert_eq!(packet["msg"]["cmd"], expected);
            if expected == "turn" {
                assert_eq!(packet["msg"]["data"]["value"], 0);
            }
        }
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            assert_eq!(device.video_mode(), Some(true));
            device.last_lan_device_update =
                Some(chrono::Utc::now() - chrono::Duration::minutes(30));
        }
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("retry with a usable Platform route");
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("a second OFF after success does nothing");
        assert_eq!(
            platform_controls_after(&captured, before),
            [
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
        );
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .unwrap()
                .video_mode(),
            Some(false)
        );
    }

    /// The colour write also publishes the state, and that can fail after
    /// the colour has reached the strip: here Home Assistant's broker is not
    /// connected. The power-off of a light that was off is still sent, after
    /// the colour, and the error is still reported.
    #[tokio::test]
    async fn the_power_off_is_still_sent_when_the_state_publish_fails() {
        use crate::platform_api::test::{capture_server, live_path_guard};

        let _serialized = live_path_guard();
        let (base_url, platform) = capture_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        state
            .set_hass_client(HassClient {
                client: Client::with_auto_id().expect("mosquitto client"),
                discovery: Arc::default(),
            })
            .await;
        let before = platform.lock().unwrap_or_else(|e| e.into_inner()).len();

        let result = dream_view_command(&state, TV_BACKLIGHT_ID, "OFF").await;

        assert_eq!(
            platform_controls_after(&platform, before),
            [
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "the power-off must follow the colour"
        );
        assert!(result.is_err(), "the failed publish must be reported");
    }

    /// A Platform API that answers like `capture_server`, except that it
    /// refuses power commands while `fail_power` is set. Each test gets its
    /// own server, on its own thread so it outlives the test's runtime.
    fn flaky_power_server() -> (
        String,
        crate::platform_api::test::Captured,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use axum::{extract::State as AxumState, http::StatusCode, routing::post, Json, Router};
        use std::sync::atomic::{AtomicBool, Ordering};

        type Shared = (crate::platform_api::test::Captured, Arc<AtomicBool>);
        let captured: crate::platform_api::test::Captured = Arc::default();
        let fail_power = Arc::new(AtomicBool::new(false));
        let shared: Shared = (captured.clone(), fail_power.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("flaky server runtime");
            rt.block_on(async move {
                async fn control(
                    AxumState((captured, fail_power)): AxumState<Shared>,
                    Json(body): Json<serde_json::Value>,
                ) -> (StatusCode, Json<serde_json::Value>) {
                    let instance = body["payload"]["capability"]["instance"]
                        .as_str()
                        .unwrap_or("unknown")
                        .to_string();
                    let value = body["payload"]["capability"]["value"].clone();
                    captured
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(body);
                    if instance == "powerSwitch" && fail_power.load(Ordering::SeqCst) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({"code": 503, "message": "unavailable"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "requestId": "test",
                            "code": 200,
                            "msg": "success",
                            "capability": {
                                "type": "devices.capabilities.on_off",
                                "instance": instance,
                                "value": value,
                                "state": {},
                            },
                        })),
                    )
                }
                let app = Router::new()
                    .route("/router/api/v1/device/control", post(control))
                    .with_state(shared);
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind flaky server");
                tx.send(listener.local_addr().expect("local addr"))
                    .expect("hand back the address");
                axum::serve(listener, app).await.expect("serve");
            });
        });
        let addr = rx.recv().expect("flaky server started");
        (format!("http://{addr}"), captured, fail_power)
    }

    /// A TV backlight that was off and is in Dream View, behind a Platform
    /// API whose next power command fails: the first OFF restores the
    /// colour, which wakes the strip, and its power-off is refused.
    pub(in crate::service) async fn dark_strip_left_lit() -> (
        StateHandle,
        crate::platform_api::test::Captured,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let (base_url, captured, fail_power) = flaky_power_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        fail_power.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect_err("the refused power-off is reported");
        assert!(format!("{error:#}").contains("503"), "{error:#}");
        assert_eq!(
            platform_controls_after(&captured, 0),
            [
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ],
            "the colour is restored, then the power-off is attempted"
        );
        (state, captured, fail_power)
    }

    pub(in crate::service) async fn assert_power_only_retry(
        state: &StateHandle,
        captured: &crate::platform_api::test::Captured,
        fail_power: &std::sync::atomic::AtomicBool,
        original: crate::service::device::VideoPowerOff,
    ) {
        use crate::service::device::VideoPowerOff;
        assert!(matches!(original, VideoPowerOff::Retry(_)));
        assert_eq!(platform_controls_after(captured, 2), []);
        let mut info = tv_backlight_info();
        info.capabilities.push(
            serde_json::from_value(serde_json::json!({
                "type": "devices.capabilities.range", "instance": "brightness",
                "parameters": {"dataType":"INTEGER","range":{"min":1,"max":100,"precision":1}}
            }))
            .unwrap(),
        );
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            assert_eq!(device.video_power_off, original);
            assert_eq!(device.video_mode(), Some(false));
            device.set_http_device_info(info);
        }
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_secs(3),
                dream_view_command(state, TV_BACKLIGHT_ID, "OFF"),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                platform_controls_after(captured, 2),
                [("powerSwitch".to_string(), serde_json::json!(0))]
            );
        }
    }

    #[tokio::test]
    async fn a_platform_poll_started_before_the_colour_write_cannot_settle_the_power_off() {
        use axum::{routing::post, Json, Router};
        let (url, captured, fail_power) = flaky_power_server();
        let state = tv_backlight_on_platform(&url, Some(false)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        let device = state.device_by_id(TV_BACKLIGHT_ID).await.unwrap();
        let report = device.http_device_state.clone().unwrap();
        let controls = state.get_platform_client().await.unwrap();
        let during = state.clone();
        let handler = move || async move {
            during.set_platform_client(controls).await;
            let error = dream_view_command(&during, TV_BACKLIGHT_ID, "OFF")
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("503"));
            Json(serde_json::json!({
                "requestId": "test", "code": 200, "msg": "success", "payload": report
            }))
        };
        let app = Router::new().route("/router/api/v1/device/state", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let poll_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", &poll_url,
            ))
            .await;
        fail_power.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(state.poll_platform_api(&device).await.unwrap());
        server.abort();
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))]
        );
    }

    /// The account entry of an H605C with the given device ID and IoT topic.
    pub(in crate::service) fn iot_entry(id: &str, topic: &str) -> crate::undoc_api::DeviceEntry {
        let mut entry = tv_backlight_undoc_entry();
        entry.device = id.to_string();
        entry.device_ext.device_settings.topic =
            Some(serde_json::from_value(serde_json::json!(topic)).unwrap());
        entry
    }

    pub(in crate::service) async fn poll_once<F: std::future::Future>(
        mut future: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx))).await
    }

    /// Polls a shortcut that a held permit keeps waiting until it has chosen
    /// its first set of devices, and returns that set.
    pub(in crate::service) async fn first_shortcut_targets<T: std::fmt::Debug>(
        state: &crate::service::state::State,
        mut shortcut: std::pin::Pin<&mut impl std::future::Future<Output = T>>,
    ) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let std::task::Poll::Ready(result) = poll_once(shortcut.as_mut()).await {
                    panic!("the shortcut did not wait for the permit: {result:?}");
                }
                if let Some(targets) = state.shortcut_targets.lock().unwrap().clone() {
                    return targets;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the shortcut chooses its devices")
    }

    const SHORTCUT_STRIPS: [&str; 3] = [
        "AA:BB:CC:DD:EE:FF:01:01",
        TV_BACKLIGHT_ID,
        "AA:BB:CC:DD:EE:FF:42:2B",
    ];

    /// Runs a cached shortcut for strips A and B through `activate` while A
    /// is busy, with a power-off owed by A, B and the unrelated C. B's topic
    /// becomes known either before the shortcut starts or while it waits.
    async fn run_shortcut_for_two_strips<F, Fut>(activate: F, late: bool, connected: bool)
    where
        F: Fn(StateHandle, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        use crate::cache::{cache_get, CacheComputeResult, CacheGetOptions};
        use crate::service::device::VideoPowerOff;

        let [a, b, c] = SHORTCUT_STRIPS;
        let turn_on = serde_json::json!({"msg": {"cmd": "turn", "data": {"val": 1}}});
        let _guard = crate::undoc_api::test::account_cache_guard().await;
        let mut list: crate::undoc_api::OneClickResponse =
            crate::platform_api::from_json(include_str!("../../test-data/undoc-one-click.json"))
                .unwrap();
        let mut group = list.data.components.remove(1);
        group.name = "Synthetic".to_string();
        let one_click = &mut group.one_clicks[0];
        one_click.name = "Batch".to_string();
        let mut rule = one_click.iot_rules.remove(0);
        rule.rule.truncate(1);
        rule.rule[0].iot_msg = turn_on.clone();
        one_click.iot_rules = [(a, "test/a"), (b, "test/b")]
            .into_iter()
            .map(|(id, topic)| {
                let mut rule = rule.clone();
                rule.device_obj.device = Some(id.to_string());
                rule.device_obj.topic =
                    Some(serde_json::from_value(serde_json::json!(topic)).unwrap());
                rule
            })
            .collect();
        crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").unwrap();
        cache_get(
            CacheGetOptions {
                topic: "undoc-api",
                key: "one-click-shortcuts",
                soft_ttl: Duration::from_secs(600),
                hard_ttl: Duration::from_secs(900),
                negative_ttl: Duration::from_secs(5),
                allow_stale: true,
            },
            async { Ok(CacheComputeResult::Value(vec![group])) },
        )
        .await
        .unwrap();

        let (state, captured, fail_power) = dark_strip_left_lit().await;
        for id in [a, c] {
            let mut info = tv_backlight_info();
            info.device = id.to_string();
            let mut device = state.device_mut("H605C", id).await;
            device.set_http_device_info(info);
            device.set_video_mode(false);
            device.video_power_off = VideoPowerOff::Retry(std::time::Instant::now());
        }
        for (id, topic) in [(a, "test/a"), (b, "test/b"), (c, "test/c")] {
            if id != b || !late {
                state
                    .device_mut("H605C", id)
                    .await
                    .set_undoc_device_info(iot_entry(id, topic), None);
            }
        }
        let power_offs = || async {
            let mut found = vec![];
            for id in SHORTCUT_STRIPS {
                found.push(state.device_by_id(id).await.unwrap().video_power_off);
            }
            found
        };
        let owed = power_offs().await;
        assert!(owed.iter().all(|p| matches!(p, VideoPowerOff::Retry(_))));

        let (port, published) = spawn_capturing_broker();
        let client = if connected {
            connected_client(port).await
        } else {
            Client::with_auto_id().unwrap()
        };
        assert!(
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(client))
                .await
        );
        state
            .set_undoc_client(crate::undoc_api::GoveeUndocumentedApi::new(
                "",
                uuid::Uuid::new_v4().to_string(),
            ))
            .await;

        let hold = |id: &'static str| {
            let state = state.clone();
            async move {
                let device = state.device_by_id(id).await.unwrap();
                state.acquire_device_update_permit(&device).await.unwrap()
            }
        };
        let busy = hold(a).await;
        let unreserved = if late { Some(hold(b).await) } else { None };
        let mut shortcut = std::pin::pin!(activate(
            state.clone(),
            "One-Click: Synthetic: Batch".to_string()
        ));
        let targets = first_shortcut_targets(&state, shortcut.as_mut()).await;
        assert_eq!(targets, if late { vec![a] } else { vec![a, b] });
        if late {
            state
                .device_mut("H605C", b)
                .await
                .set_undoc_device_info(iot_entry(b, "test/b"), None);
        }
        assert_eq!(power_offs().await, owed);
        assert!(published.lock().unwrap().is_empty());

        drop(busy);
        let result = tokio::time::timeout(Duration::from_secs(3), shortcut)
            .await
            .expect("the shortcut does not wait for a strip found later");
        let sent = if connected {
            result.unwrap();
            payloads_on(&published, "test/b", Duration::from_secs(2)).await;
            vec![
                ("test/a".to_string(), turn_on.to_string()),
                ("test/b".to_string(), turn_on.to_string()),
            ]
        } else {
            let error = result.unwrap_err();
            assert!(error.contains("sending OneClick"), "{error}");
            vec![]
        };
        assert_eq!(*published.lock().unwrap(), sent);
        let b_after = if connected {
            VideoPowerOff::Idle
        } else {
            owed[1]
        };
        assert_eq!(
            power_offs().await,
            [VideoPowerOff::Idle, b_after, owed[2]],
            "late: {late}"
        );

        drop(unreserved);
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        for id in [b, c] {
            for _ in 0..2 {
                tokio::time::timeout(
                    Duration::from_secs(3),
                    dream_view_command(&state, id, "OFF"),
                )
                .await
                .unwrap()
                .unwrap();
            }
        }
        let switched_off = if connected { vec![c] } else { vec![b, c] };
        assert_eq!(
            platform_controls_after(&captured, 2),
            vec![("powerSwitch".to_string(), serde_json::json!(0)); switched_off.len()]
        );
        let requests = captured.lock().unwrap();
        assert_eq!(
            requests[2..]
                .iter()
                .map(|request| request["payload"]["device"].as_str().unwrap())
                .collect::<Vec<_>>(),
            switched_off
        );
        assert_eq!(*published.lock().unwrap(), sent);
    }

    pub(in crate::service) async fn check_shortcut_clears_the_strips_it_reaches<F, Fut>(activate: F)
    where
        F: Fn(StateHandle, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        for late in [false, true] {
            run_shortcut_for_two_strips(&activate, late, true).await;
        }
    }

    pub(in crate::service) async fn check_shortcut_stopped_before_a_late_strip<F, Fut>(activate: F)
    where
        F: Fn(StateHandle, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        run_shortcut_for_two_strips(activate, true, false).await;
    }

    async fn activate_over_mqtt(state: StateHandle, name: String) -> Result<(), String> {
        mqtt_oneclick(Payload(name), State(state))
            .await
            .map_err(|error| format!("{error:#}"))
    }

    #[tokio::test]
    async fn late_strip_retry_is_cleared_by_its_own_shortcut_message() {
        check_shortcut_clears_the_strips_it_reaches(activate_over_mqtt).await;
    }

    #[tokio::test]
    async fn late_strip_keeps_its_retry_when_the_shortcut_stops_before_it() {
        check_shortcut_stopped_before_a_late_strip(activate_over_mqtt).await;
    }

    #[tokio::test]
    async fn interrupted_shortcut_only_supersedes_attempted_topics() {
        use crate::service::device::VideoPowerOff;
        let state = StateHandle::new(crate::service::state::State::new());
        assert!(
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(
                    Client::with_auto_id().unwrap(),
                ))
                .await
        );
        let ids = [
            "AA:BB:CC:DD:EE:FF:01:01",
            "AA:BB:CC:DD:EE:FF:01:02",
            "AA:BB:CC:DD:EE:FF:01:03",
        ];
        let retry = VideoPowerOff::Retry(std::time::Instant::now());
        for first in ["test/+", "test/a"] {
            for (id, topic) in ids.into_iter().zip([first, "test/b", first]) {
                let mut entry = tv_backlight_undoc_entry();
                entry.device_ext.device_settings.topic =
                    Some(serde_json::from_value(serde_json::json!(topic)).unwrap());
                let mut device = state.device_mut("H605C", id).await;
                device.set_undoc_device_info(entry, None);
                device.video_power_off = retry;
            }
            let item = serde_json::from_value(serde_json::json!({
                "name":"Test shortcut", "entries":[
                    {"topic":first,"msgs":[{"msg":{"cmd":"turn"}}]},
                    {"topic":"test/b","msgs":[{"msg":{"cmd":"turn"}}]}
                ]
            }))
            .unwrap();
            let error = state.activate_one_click(&item).await.unwrap_err();
            assert!(error.to_string().contains("sending OneClick"));
            for id in ids {
                let expected = if first == "test/a" && id != ids[1] {
                    VideoPowerOff::Idle
                } else {
                    retry
                };
                assert_eq!(
                    state.device_by_id(id).await.unwrap().video_power_off,
                    expected
                );
            }
        }
    }

    #[tokio::test]
    async fn a_queued_shortcut_rechecks_topics_without_claiming_new_devices() {
        use crate::service::device::VideoPowerOff;
        let (port, published) = spawn_capturing_broker();
        let state = StateHandle::new(crate::service::state::State::new());
        assert!(
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(
                    connected_client(port).await,
                ))
                .await
        );
        let retry = VideoPowerOff::Retry(std::time::Instant::now());
        let first = "AA:BB:CC:DD:EE:FF:01:01";
        let second = "AA:BB:CC:DD:EE:FF:01:02";
        let entry = |topic: &str| {
            let mut entry = tv_backlight_undoc_entry();
            entry.device_ext.device_settings.topic =
                Some(serde_json::from_value(serde_json::json!(topic)).unwrap());
            entry
        };
        for (id, topic) in [(first, "test/a"), (second, "test/b")] {
            let mut device = state.device_mut("H605C", id).await;
            device.set_undoc_device_info(entry(topic), None);
            device.video_power_off = retry;
        }
        let item = serde_json::from_value(serde_json::json!({
            "name":"Test shortcut","entries":[{"topic":"test/a","msgs":[{"value":1}]}]
        }))
        .unwrap();
        let snapshot = state.device_by_id(first).await.unwrap();
        let permit = state.acquire_device_update_permit(&snapshot).await.unwrap();
        let mut pending = std::pin::pin!(state.activate_one_click(&item));
        tokio::select! {
            biased;
            result = &mut pending => panic!("shortcut bypassed permit: {result:?}"),
            () = std::future::ready(()) => {}
        }
        state
            .device_mut("H605C", first)
            .await
            .set_undoc_device_info(entry("test/b"), None);
        state
            .device_mut("H605C", second)
            .await
            .set_undoc_device_info(entry("test/a"), None);
        drop(permit);
        tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            payloads_on(&published, "test/a", Duration::from_secs(2)).await,
            [r#"{"value":1}"#]
        );
        for (id, expected) in [(first, retry), (second, VideoPowerOff::Idle)] {
            assert_eq!(
                state.device_by_id(id).await.unwrap().video_power_off,
                expected
            );
        }
    }

    #[tokio::test]
    async fn shortcut_uses_the_current_topic_of_each_permitted_device() {
        use crate::service::device::VideoPowerOff;
        let state = StateHandle::new(crate::service::state::State::new());
        assert!(
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(
                    Client::with_auto_id().unwrap(),
                ))
                .await
        );
        let entry = |topic: &str| {
            let mut entry = tv_backlight_undoc_entry();
            entry.device_ext.device_settings.topic =
                Some(serde_json::from_value(serde_json::json!(topic)).unwrap());
            entry
        };
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_undoc_device_info(entry("test/a"), None);
            device.video_power_off = VideoPowerOff::Retry(std::time::Instant::now());
        }
        let item = serde_json::from_value(serde_json::json!({
            "name":"Test shortcut","entries":[
                {"topic":"test/b","msgs":[{"value":1}]},
                {"topic":"test/a","msgs":[{"value":2}]}
            ]
        }))
        .unwrap();
        let snapshot = state.device_by_id(TV_BACKLIGHT_ID).await.unwrap();
        let permit = state.acquire_device_update_permit(&snapshot).await.unwrap();
        let mut pending = std::pin::pin!(state.activate_one_click(&item));
        tokio::select! {
            biased;
            result = &mut pending => panic!("shortcut bypassed permit: {result:?}"),
            () = std::future::ready(()) => {}
        }
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_undoc_device_info(entry("test/b"), None);
        drop(permit);
        let error = pending.await.unwrap_err();
        assert!(error.to_string().contains("sending OneClick"));
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .unwrap()
                .video_power_off,
            VideoPowerOff::Idle
        );
    }

    #[tokio::test]
    async fn failed_request_build_keeps_the_retry_but_a_refused_control_supersedes_it() {
        use crate::service::device::VideoPowerOff;
        for malformed in [true, false] {
            let (state, captured, fail_power) = dark_strip_left_lit().await;
            let original = state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .unwrap()
                .video_power_off;
            let client = state.get_platform_client().await.unwrap();
            if malformed {
                state
                    .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                        "test-key",
                        "invalid url",
                    ))
                    .await;
            }
            let error = mqtt_switch_command(
                Payload("ON".into()),
                Params(IdAndInst {
                    id: TV_BACKLIGHT_ID.into(),
                    instance: "powerSwitch".into(),
                }),
                State(state.clone()),
            )
            .await
            .unwrap_err();
            if malformed {
                assert!(error.downcast_ref::<reqwest::Error>().unwrap().is_builder());
                state.set_platform_client(client).await;
                assert_power_only_retry(&state, &captured, &fail_power, original).await;
            } else {
                assert!(format!("{error:#}").contains("503"));
                assert_eq!(
                    state
                        .device_by_id(TV_BACKLIGHT_ID)
                        .await
                        .unwrap()
                        .video_power_off,
                    VideoPowerOff::Idle
                );
                fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
                dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
                    .await
                    .unwrap();
                assert_eq!(
                    platform_controls_after(&captured, 2),
                    [("powerSwitch".into(), serde_json::json!(1))]
                );
            }
        }
    }

    #[tokio::test]
    async fn only_valid_dream_view_on_overrides_the_retry_offline() {
        use crate::service::device::VideoPowerOff;
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let original = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .unwrap()
            .video_power_off;
        assert!(matches!(original, VideoPowerOff::Retry(_)));
        for (command, expected, reason) in [
            ("ON!", original, "invalid"),
            ("ON", VideoPowerOff::Idle, "no session or no account"),
        ] {
            let error = dream_view_command(&state, TV_BACKLIGHT_ID, command)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(reason));
            let device = state.device_by_id(TV_BACKLIGHT_ID).await.unwrap();
            assert_eq!(device.video_mode(), Some(false));
            assert_eq!(device.video_power_off, expected);
        }
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(platform_controls_after(&captured, 2), []);
    }

    #[tokio::test]
    async fn a_tap_to_run_shortcut_supersedes_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let entry = tv_backlight_undoc_entry();
        let topic = entry.device_topic().unwrap().to_string();
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_undoc_device_info(entry, None);
        let (port, published) = spawn_capturing_broker();
        assert!(
            state
                .install_iot_client(crate::service::iot::IotClient::from_client(
                    connected_client(port).await,
                ))
                .await
        );
        let turn_on = serde_json::json!({"msg": {"cmd": "turn", "data": {"val": 1}}});
        let shortcut = |topic: &str| {
            serde_json::from_value(serde_json::json!({
                "name": "Test shortcut",
                "entries": [{"topic": topic, "msgs": [turn_on]}]
            }))
            .unwrap()
        };
        state
            .activate_one_click(&shortcut("test/other"))
            .await
            .unwrap();
        let error = dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("503"));
        let item = shortcut(&topic);
        let device = state.device_by_id(TV_BACKLIGHT_ID).await.unwrap();
        let permit = state.acquire_device_update_permit(&device).await.unwrap();
        let mut shortcut = std::pin::pin!(state.activate_one_click(&item));
        tokio::select! {
            biased;
            result = &mut shortcut => panic!("shortcut bypassed device control: {result:?}"),
            () = std::future::ready(()) => drop(permit),
        }
        shortcut.await.unwrap();
        assert_eq!(
            payloads_on(&published, &topic, Duration::from_secs(2)).await,
            [turn_on.to_string()]
        );
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_lan_device_status(crate::lan_api::DeviceStatus {
                on: true,
                ..Default::default()
            });
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(platform_controls_after(&captured, 3), []);
    }

    /// Restoring the colour wakes a strip that was off. When the power-off
    /// after it fails, the next Dream View OFF must send that power-off
    /// again, and only that: the colour already reached the strip. Once it
    /// succeeds, a further OFF sends nothing.
    #[tokio::test]
    async fn dream_view_off_retries_only_a_failed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);

        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("the retried power-off succeeds");
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("an OFF after the retry succeeds");

        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "one power-off and no colour write"
        );
        assert_eq!(
            state
                .device_by_id(TV_BACKLIGHT_ID)
                .await
                .and_then(|d| d.video_mode()),
            Some(false)
        );
    }

    /// A retry that fails again keeps the power-off owed, reports the error,
    /// and still never repeats the colour write.
    #[tokio::test]
    async fn a_power_off_that_keeps_failing_stays_owed() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;

        for _ in 0..2 {
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
                .await
                .expect_err("the retried power-off is refused too");
        }
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("the third retry succeeds");
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("an OFF after the retry succeeds");

        assert_eq!(
            platform_controls_after(&captured, 2),
            [
                ("powerSwitch".to_string(), serde_json::json!(0)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ]
        );
    }

    /// Any command for the device after the failed OFF is newer intent: the
    /// owed power-off is dropped, and Dream View OFF goes back to doing
    /// nothing for a device recorded out of video mode.
    #[tokio::test]
    async fn a_newer_command_drops_the_owed_power_off() {
        for (label, newer) in [
            ("power ON", "powerSwitch"),
            ("colour", "light"),
            ("scene", "effect"),
            ("brightness", "brightness"),
        ] {
            let (state, captured, fail_power) = dark_strip_left_lit().await;
            fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
            if newer == "brightness" {
                let mut info = tv_backlight_info();
                info.capabilities.push(
                    serde_json::from_value(serde_json::json!({
                        "type": "devices.capabilities.range",
                        "instance": "brightness",
                        "parameters": {
                            "dataType": "INTEGER",
                            "range": {"min": 1, "max": 100, "precision": 1}
                        }
                    }))
                    .expect("the brightness capability parses"),
                );
                state
                    .device_mut("H605C", TV_BACKLIGHT_ID)
                    .await
                    .set_http_device_info(info);
            }
            let light = |payload: serde_json::Value| {
                mqtt_light_command(
                    Payload(payload.to_string()),
                    Params(IdParameter {
                        id: TV_BACKLIGHT_ID.to_string(),
                    }),
                    State(state.clone()),
                )
            };
            match newer {
                "powerSwitch" => mqtt_switch_command(
                    Payload("ON".to_string()),
                    Params(IdAndInst {
                        id: TV_BACKLIGHT_ID.to_string(),
                        instance: "powerSwitch".to_string(),
                    }),
                    State(state.clone()),
                )
                .await
                .expect("power on"),
                "brightness" => light(serde_json::json!({"state": "ON", "brightness": 40}))
                    .await
                    .expect("brightness"),
                "light" => light(serde_json::json!({
                    "state": "ON",
                    "color": {"r": 0, "g": 0, "b": 255},
                }))
                .await
                .expect("colour"),
                _ => light(serde_json::json!({"state": "ON", "effect": "Aurora"}))
                    .await
                    .expect("scene"),
            }
            let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();

            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
                .await
                .expect("OFF after a newer command");

            assert_eq!(
                platform_controls_after(&captured, before),
                [],
                "after a newer {label} command"
            );
        }
    }

    /// A report that the strip is off, newer than the failed power-off,
    /// means nothing is owed any more.
    #[tokio::test]
    async fn a_newer_off_report_settles_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_state(
                serde_json::from_value(serde_json::json!({
                    "sku": "H605C",
                    "device": TV_BACKLIGHT_ID,
                    "capabilities": [{
                        "type": "devices.capabilities.on_off",
                        "instance": "powerSwitch",
                        "state": {"value": 0}
                    }]
                }))
                .expect("the off report parses"),
            );

        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("nothing to send");

        assert_eq!(platform_controls_after(&captured, 2), []);
    }

    /// The owed power-off belongs to one device: commands for another
    /// device leave it in place.
    #[tokio::test]
    async fn another_devices_command_keeps_the_owed_power_off() {
        const OTHER_ID: &str = "AA:BB:CC:DD:EE:FF:42:2B";
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let mut info = tv_backlight_info();
            info.device = OTHER_ID.to_string();
            info.device_name = "Other Backlight".to_string();
            state
                .device_mut("H605C", OTHER_ID)
                .await
                .set_http_device_info(info);
        }
        mqtt_switch_command(
            Payload("ON".to_string()),
            Params(IdAndInst {
                id: OTHER_ID.to_string(),
                instance: "powerSwitch".to_string(),
            }),
            State(state.clone()),
        )
        .await
        .expect("power on the other device");

        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .expect("the retried power-off succeeds");

        let sent: Vec<(String, String, serde_json::Value)> =
            captured.lock().unwrap_or_else(|e| e.into_inner())[2..]
                .iter()
                .map(|body| {
                    (
                        body["payload"]["device"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        body["payload"]["capability"]["instance"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        body["payload"]["capability"]["value"].clone(),
                    )
                })
                .collect();
        assert_eq!(
            sent,
            [
                (
                    OTHER_ID.to_string(),
                    "powerSwitch".to_string(),
                    serde_json::json!(1)
                ),
                (
                    TV_BACKLIGHT_ID.to_string(),
                    "powerSwitch".to_string(),
                    serde_json::json!(0)
                ),
            ]
        );
    }

    /// Over the LAN the power-off fails when the strip does not answer the
    /// status read after it. The next OFF sends only the power command and
    /// its status read, not the colour again.
    #[tokio::test]
    async fn dream_view_off_retries_a_lan_power_off_that_got_no_reply() {
        let (_port, socket) = crate::lan_api::bind_loopback_device().await;
        let (client, _scan) = crate::lan_api::Client::new(crate::lan_api::DiscoOptions {
            enable_multicast: false,
            query_policy: crate::lan_api::LanQueryPolicy {
                attempts: 1,
                initial_backoff: Duration::from_millis(50),
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let state = tv_backlight_state(false).await;
        state.set_lan_client(client).await;
        {
            let mut device = state.device_mut("H605C", TV_BACKLIGHT_ID).await;
            device.set_lan_device(tv_backlight_lan_record(&socket));
            device.set_lan_device_status(crate::lan_api::DeviceStatus {
                on: false,
                brightness: 50,
                color: DeviceColor { r: 255, g: 0, b: 0 },
                ..Default::default()
            });
            device.set_video_mode(true);
        }

        // The strip answers the status reads named by `replies`, in order:
        // Some(on) answers with that power state and the red colour, None
        // stays silent. Returns the commands it received.
        let strip = |replies: Vec<Option<bool>>| {
            let socket = &socket;
            async move {
                let mut replies = replies.into_iter();
                let mut seen = vec![];
                let mut buf = [0; 1024];
                while let Ok(Ok((len, _))) =
                    tokio::time::timeout(Duration::from_millis(700), socket.recv_from(&mut buf))
                        .await
                {
                    let packet: serde_json::Value = serde_json::from_slice(&buf[..len]).unwrap();
                    let cmd = packet["msg"]["cmd"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    if cmd == "devStatus" {
                        if let Some(Some(on)) = replies.next() {
                            let reply = serde_json::json!({"msg": {"cmd": "devStatus", "data": {
                                "onOff": u8::from(on), "brightness": 50,
                                "color": {"r": 255, "g": 0, "b": 0}, "colorTemInKelvin": 0,
                            }}});
                            socket
                                .send_to(reply.to_string().as_bytes(), ("127.0.0.1", 4002))
                                .await
                                .unwrap();
                        }
                    }
                    seen.push(cmd);
                }
                seen
            }
        };

        let (first, seen) = tokio::join!(
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF"),
            strip(vec![Some(true), None])
        );
        let error = first.expect_err("the power-off got no reply");
        assert!(
            error.to_string().contains("timed out waiting for status"),
            "{error:#}"
        );
        assert_eq!(seen, ["colorwc", "devStatus", "turn", "devStatus"]);

        let (unmatched, seen) = tokio::join!(
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF"),
            strip(vec![Some(true); 100])
        );
        let error = unmatched.expect_err("every LAN reply still said on");
        assert!(error
            .to_string()
            .contains("LAN power-off was not confirmed"));
        assert_eq!(seen[0], "turn");
        assert!(seen.len() > 2 && seen[1..].iter().all(|cmd| cmd == "devStatus"));

        let (retry, seen) = tokio::join!(
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF"),
            strip(vec![Some(false)])
        );
        retry.expect("the retried power-off is answered");
        assert_eq!(seen, ["turn", "devStatus"], "no colour write on the retry");

        let (after, seen) = tokio::join!(
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF"),
            strip(vec![])
        );
        after.expect("nothing left to do");
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[tokio::test]
    async fn queued_dream_view_off_does_not_undo_a_newer_power_on() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        let snapshot = state
            .resolve_device_read_only(TV_BACKLIGHT_ID)
            .await
            .unwrap();
        let permit = state.acquire_device_update_permit(&snapshot).await.unwrap();
        let power_on = async {
            let device = state
                .resolve_device_for_control(TV_BACKLIGHT_ID)
                .await
                .unwrap();
            state.device_power_on(&device, true).await.unwrap();
        };
        let ((), off, ()) = tokio::join!(
            biased;
            power_on,
            dream_view_command(&state, TV_BACKLIGHT_ID, "OFF"),
            async { drop(permit) }
        );
        off.unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(1))],
            "an OFF queued behind power ON must not revive the old retry"
        );
    }

    #[tokio::test]
    async fn locally_rejected_commands_keep_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let id = TV_BACKLIGHT_ID.to_string();
        let palette = MusicPaletteCommand {
            style: "Rhythm".into(),
            colors: vec!["#0000ff".into()],
            sensitivity: 50,
        };
        let error = set_music_palette(&state, &id, palette).await.unwrap_err();
        assert!(error.to_string().contains("no music profile"));
        for payload in [
            r#"{"state":"ON","effect":""}"#,
            r#"{"state":"ON","brightness":42}"#,
        ] {
            mqtt_light_command(
                Payload(payload.into()),
                Params(IdParameter { id: id.clone() }),
                State(state.clone()),
            )
            .await
            .unwrap_err();
        }
        for payload in [
            r#"{"state":"ON","color":{"r":1,"g":2,"b":3}}"#,
            r#"{"state":"ON","brightness":42}"#,
        ] {
            mqtt_light_segment_command(
                Payload(payload.into()),
                Params(IdAndSeg {
                    id: id.clone(),
                    segment: "1".into(),
                }),
                State(state.clone()),
            )
            .await
            .unwrap_err();
        }
        mqtt_switch_command(
            Payload("ON".into()),
            Params(IdAndInst {
                id,
                instance: "unknown".into(),
            }),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(platform_controls_after(&captured, 2), []);
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))]
        );
    }

    #[tokio::test]
    async fn a_brightness_capability_without_a_range_keeps_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let original = state
            .device_by_id(TV_BACKLIGHT_ID)
            .await
            .unwrap()
            .video_power_off;
        let mut info = tv_backlight_info();
        info.capabilities.push(
            serde_json::from_value(serde_json::json!({
                "type": "devices.capabilities.range", "instance": "brightness"
            }))
            .unwrap(),
        );
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_info(info);
        let error = mqtt_light_command(
            Payload(r#"{"state":"ON","brightness":42}"#.into()),
            Params(IdParameter {
                id: TV_BACKLIGHT_ID.into(),
            }),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("unexpected parameter type"));
        assert_power_only_retry(&state, &captured, &fail_power, original).await;
    }

    #[tokio::test]
    async fn explicit_dream_view_on_supersedes_the_retry_even_without_a_session() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let error = dream_view_command(&state, TV_BACKLIGHT_ID, "ON")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no session or no account"));
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(platform_controls_after(&captured, 2), []);
    }

    #[tokio::test]
    async fn unavailable_effect_and_scene_select_keep_the_owed_power_off() {
        let fixture =
            crate::platform_api::test::SceneCatalogFixture::new(&["Aurora"], vec![]).await;
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_info(fixture.info.clone());
        let params = || {
            Params(IdParameter {
                id: TV_BACKLIGHT_ID.into(),
            })
        };
        let effect = mqtt_light_command(
            Payload(r#"{"state":"ON","effect":"Missing"}"#.into()),
            params(),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        let select = crate::hass_mqtt::select::mqtt_set_mode_scene(
            Payload("Missing".into()),
            params(),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        for error in [effect, select] {
            assert!(
                format!("{error:#}").contains("not available for this device"),
                "{error:#}"
            );
        }
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_info(tv_backlight_info());
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".into(), serde_json::json!(0))]
        );
    }

    #[tokio::test]
    async fn brightness_sent_before_an_invalid_effect_supersedes_the_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let mut info = tv_backlight_info();
        info.capabilities.push(
            serde_json::from_value(serde_json::json!({
                "type": "devices.capabilities.range", "instance": "brightness",
                "parameters": {"dataType": "INTEGER", "range":{"min":1,"max":100,"precision":1}}
            }))
            .unwrap(),
        );
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_info(info);
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        mqtt_light_command(
            Payload(r#"{"state":"ON","brightness":42,"effect":""}"#.into()),
            Params(IdParameter {
                id: TV_BACKLIGHT_ID.into(),
            }),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("brightness".into(), serde_json::json!(42))]
        );
    }

    #[tokio::test]
    async fn an_earlier_lan_query_cannot_settle_a_later_power_off() {
        let requested = std::time::Instant::now();
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_lan_device_status_from_query(crate::lan_api::DeviceStatus::default(), requested);
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))]
        );
    }

    #[tokio::test]
    async fn invalid_switch_payload_keeps_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "invalid")
            .await
            .unwrap_err();
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "an invalid switch payload is not a command"
        );
    }

    #[tokio::test]
    async fn invalid_light_payload_keeps_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        mqtt_light_command(
            Payload("{".to_string()),
            Params(IdParameter {
                id: TV_BACKLIGHT_ID.to_string(),
            }),
            State(state.clone()),
        )
        .await
        .unwrap_err();
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "an invalid light payload is not a command"
        );
    }

    #[tokio::test]
    async fn ignored_segment_off_keeps_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        mqtt_light_segment_command(
            Payload(r#"{"state":"OFF"}"#.to_string()),
            Params(IdAndSeg {
                id: TV_BACKLIGHT_ID.to_string(),
                segment: "1".to_string(),
            }),
            State(state.clone()),
        )
        .await
        .unwrap();
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "an ignored segment OFF sent nothing"
        );
    }

    #[tokio::test]
    async fn a_later_on_report_does_not_revive_a_settled_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        for on in [false, true] {
            state
                .device_mut("H605C", TV_BACKLIGHT_ID)
                .await
                .set_lan_device_status(crate::lan_api::DeviceStatus {
                    on,
                    ..Default::default()
                });
        }
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [],
            "the off report has already settled the retry"
        );
    }

    #[tokio::test]
    async fn an_unrelated_platform_report_keeps_the_owed_power_off() {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        let report = serde_json::json!({
            "sku": "H605C",
            "device": TV_BACKLIGHT_ID,
            "capabilities": [{
                "type": "devices.capabilities.online",
                "instance": "online",
                "state": {"value": true}
            }]
        });
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_http_device_state(serde_json::from_value(report).unwrap());
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "no power report was received"
        );
    }

    #[tokio::test]
    async fn a_failed_publish_does_not_hide_a_failed_power_off_after_colour() {
        let (base_url, captured, fail_power) = flaky_power_server();
        let state = tv_backlight_on_platform(&base_url, Some(false)).await;
        state
            .device_mut("H605C", TV_BACKLIGHT_ID)
            .await
            .set_video_mode(true);
        state
            .set_hass_client(HassClient {
                client: Client::with_auto_id().unwrap(),
                discovery: Arc::default(),
            })
            .await;
        fail_power.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap_err();
        assert!(
            error.is::<mosquitto_rs::Error>(),
            "the publish failed first: {error:#}"
        );
        assert_eq!(
            platform_controls_after(&captured, 0),
            [
                ("colorRgb".to_string(), serde_json::json!(0xff0000)),
                ("powerSwitch".to_string(), serde_json::json!(0)),
            ]
        );
        let (port, _) = spawn_capturing_broker();
        state.set_hass_client(client_connected_to(port).await).await;
        fail_power.store(false, std::sync::atomic::Ordering::SeqCst);
        dream_view_command(&state, TV_BACKLIGHT_ID, "OFF")
            .await
            .unwrap();
        assert_eq!(
            platform_controls_after(&captured, 2),
            [("powerSwitch".to_string(), serde_json::json!(0))],
            "the accepted colour must not be sent again"
        );
    }
}
