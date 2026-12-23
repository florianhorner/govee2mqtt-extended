use crate::ble::{
    Base64HexBytes, SetHumidifierMode, SetHumidifierNightlightParams, SetMusicPalette,
};
use crate::lan_api::{
    Client as LanClient, DeviceColor, DeviceStatus as LanDeviceStatus, LanDevice,
};
use crate::platform_api::{
    DeviceCapability, DeviceCapabilityKind, DeviceType, GoveeApiClient, MusicModeSettings,
    FIVE_MINUTES,
};
use crate::service::coordinator::Coordinator;
use crate::service::device::{Device, PendingColor, VideoPowerOff};
use crate::service::hass::{topic_safe_id, HassClient};
use crate::service::iot::IotClient;
use crate::temperature::{TemperatureScale, TemperatureValue};
use crate::undoc_api::{GoveeUndocumentedApi, ParsedOneClick};
use anyhow::Context;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{
    MappedMutexGuard, Mutex, MutexGuard, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore,
};
use tokio::time::{sleep, Duration};

/// The Platform API can lag a command, so the first read waits this long.
const POLL_AFTER_CONTROL_DELAY: Duration = Duration::from_secs(5);
/// A second read for reported-state-only devices whose first read showed no change.
const POLL_AFTER_CONTROL_RETRY_DELAY: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SceneCatalogCategory {
    pub name: String,
    pub scenes: Vec<SceneCatalogEntry>,
}

#[derive(Clone, Debug)]
pub struct SceneCatalogCache {
    /// Platform-capability fingerprint at fetch time. Used to detect when platform
    /// device metadata has arrived/changed so a cached catalog can be refreshed.
    /// `None` for a catalog that lacks the DIY scenes because their request failed.
    pub platform_signature: Option<String>,
    pub categories: Vec<SceneCatalogCategory>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SceneCatalogEntry {
    pub name: String,
    pub icon_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Default)]
pub struct State {
    devices_by_id: Mutex<HashMap<String, Device>>,
    semaphore_by_id: Mutex<HashMap<String, Arc<Semaphore>>>,
    music_sensitivity_publish_by_id: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    lan_client: Mutex<Option<LanClient>>,
    platform_client: Mutex<Option<GoveeApiClient>>,
    undoc_client: Mutex<Option<GoveeUndocumentedApi>>,
    iot_client: Mutex<Option<IotClient>>,
    hass_client: Mutex<Option<HassClient>>,
    hass_discovery_prefix: Mutex<String>,
    temperature_scale: Mutex<TemperatureScale>,
    #[cfg(test)]
    pub(super) shortcut_targets: std::sync::Mutex<Option<Vec<String>>>,
}

pub type StateHandle = Arc<State>;

#[derive(Clone, Copy)]
pub(crate) enum Dispatch<'a> {
    Untracked,
    Device(&'a State, &'a str),
    Shortcut(&'a State),
}

pub(crate) struct Control<'a, T> {
    pub(crate) sender: &'a T,
    pub(crate) dispatch: Dispatch<'a>,
}

fn device_topic(device: &Device) -> Option<&str> {
    device.undoc_device_info.as_ref()?.entry.device_topic().ok()
}

impl<'a> Dispatch<'a> {
    pub(crate) fn bind<T>(self, sender: &'a T) -> Control<'a, T> {
        Control {
            sender,
            dispatch: self,
        }
    }

    pub(crate) async fn handoff(self, topic: Option<&str>) {
        fn supersede(device: &mut Device) {
            if matches!(device.video_power_off, VideoPowerOff::Retry(_)) {
                device.video_power_off = VideoPowerOff::Idle;
            }
        }

        match self {
            Self::Untracked => {}
            Self::Device(state, id) => {
                if let Some(device) = state.devices_by_id.lock().await.get_mut(id) {
                    supersede(device);
                }
            }
            Self::Shortcut(state) => {
                let Some(topic) = topic else { return };
                for device in state.devices_by_id.lock().await.values_mut() {
                    if device_topic(device) == Some(topic) {
                        supersede(device);
                    }
                }
            }
        }
    }
}

impl State {
    pub(super) fn dispatch<'a>(&'a self, device: &'a Device) -> Dispatch<'a> {
        Dispatch::Device(self, &device.id)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set_temperature_scale(&self, scale: TemperatureScale) {
        *self.temperature_scale.lock().await = scale;
    }

    pub async fn get_temperature_scale(&self) -> TemperatureScale {
        *self.temperature_scale.lock().await
    }

    pub async fn set_hass_disco_prefix(&self, prefix: String) {
        *self.hass_discovery_prefix.lock().await = prefix;
    }

    pub async fn get_hass_disco_prefix(&self) -> String {
        self.hass_discovery_prefix.lock().await.to_string()
    }

    /// Returns a mutable version of the specified device, creating
    /// an entry for it if necessary.
    pub async fn device_mut(&self, sku: &str, id: &str) -> MappedMutexGuard<'_, Device> {
        let devices = self.devices_by_id.lock().await;
        MutexGuard::map(devices, |devices| {
            devices
                .entry(id.to_string())
                .or_insert_with(|| Device::new(sku, id))
        })
    }

    pub async fn devices(&self) -> Vec<Device> {
        self.devices_by_id.lock().await.values().cloned().collect()
    }

    /// Returns an immutable copy of the specified Device
    pub async fn device_by_id(&self, id: &str) -> Option<Device> {
        let devices = self.devices_by_id.lock().await;
        devices.get(id).cloned()
    }

    /// Read the effective Platform music sensitivity without cloning the
    /// device's capabilities, undocumented metadata, or scene catalog.
    pub(crate) async fn device_music_sensitivity(&self, id: &str) -> Option<u8> {
        self.devices_by_id
            .lock()
            .await
            .get(id)
            .map(Device::music_sensitivity)
    }

    /// Read the raw stored preference while preserving the distinction between
    /// a missing device (`None`) and a device whose value is still unknown
    /// (`Some(None)`).
    pub(crate) async fn device_music_sensitivity_value(&self, id: &str) -> Option<Option<u8>> {
        self.devices_by_id
            .lock()
            .await
            .get(id)
            .map(Device::music_sensitivity_value)
    }

    async fn semaphore_for_device(&self, device: &Device) -> Arc<Semaphore> {
        self.semaphore_by_id
            .lock()
            .await
            .entry(device.id.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

    /// Serialize a local preference update with device controls without
    /// scheduling the post-control device poll that [`Self::resolve_device_for_control`]
    /// intentionally creates for actual hardware commands.
    pub(crate) async fn acquire_device_update_permit(
        &self,
        device: &Device,
    ) -> anyhow::Result<OwnedSemaphorePermit> {
        Ok(self
            .semaphore_for_device(device)
            .await
            .acquire_owned()
            .await?)
    }

    /// Order sensitivity state publications without holding the device-control
    /// semaphore across broker I/O. These are distinct invariants: hardware
    /// commands need mutual exclusion, while state echoes need newest-last
    /// publication order.
    pub(crate) async fn lock_music_sensitivity_publication(
        &self,
        device_id: &str,
    ) -> OwnedMutexGuard<()> {
        let lock = self
            .music_sensitivity_publish_by_id
            .lock()
            .await
            .entry(device_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }

    pub async fn resolve_device_read_only(self: &Arc<Self>, label: &str) -> anyhow::Result<Device> {
        self.resolve_device(label)
            .await
            .ok_or_else(|| anyhow::anyhow!("device '{label}' not found"))
    }

    /// Resolve a device based on its label.
    /// Assuming the device is found, returns a Coordinator, which is a
    /// struct that ensures that only one task at a time can be processing
    /// control requests for a device.
    /// This method will not return until the calling task is permitted
    /// to proceed with its control attempt.
    pub async fn resolve_device_for_control(
        self: &Arc<Self>,
        label: &str,
    ) -> anyhow::Result<Coordinator> {
        self.coordinate_device_control(label).await
    }

    pub(super) async fn activate_one_click(&self, item: &ParsedOneClick) -> anyhow::Result<()> {
        let iot = self
            .get_iot_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("AWS IoT client is not available"))?;
        let mut targets: Vec<_> = self
            .devices_by_id
            .lock()
            .await
            .values()
            .filter_map(|device| {
                let topic = device_topic(device)?;
                item.entries
                    .iter()
                    .any(|entry| !entry.msgs.is_empty() && entry.topic.as_str() == topic)
                    .then(|| device.clone())
            })
            .collect();
        targets.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        #[cfg(test)]
        self.shortcut_targets
            .lock()
            .unwrap()
            .replace(targets.iter().map(|device| device.id.clone()).collect());
        let mut permits = Vec::with_capacity(targets.len());
        for device in &targets {
            permits.push(self.acquire_device_update_permit(device).await?);
        }
        Dispatch::Shortcut(self)
            .bind(&iot)
            .activate_one_click(item)
            .await
    }

    pub(crate) async fn coordinate_device_control(
        self: &Arc<Self>,
        label: &str,
    ) -> anyhow::Result<Coordinator> {
        let device = self
            .resolve_device(label)
            .await
            .ok_or_else(|| anyhow::anyhow!("device '{label}' not found"))?;
        let semaphore = self.semaphore_for_device(&device).await;
        let permit = semaphore.acquire_owned().await?;
        let (tx, rx) = tokio::sync::oneshot::channel();

        // Schedule a task that will poll the device a short
        // time after the Coordinator is dropped, to reconcile
        // any changed state
        let state = self.clone();
        let device_id = device.id.to_string();
        tokio::spawn(async move {
            let _ = rx.await;
            state.poll_after_control(device_id).await
        });

        Ok(Coordinator::new(device, permit, tx))
    }

    /// Resolve a device using its name, computed name, id or label,
    /// ignoring case.
    pub async fn resolve_device(&self, label: &str) -> Option<Device> {
        let devices = self.devices_by_id.lock().await;

        // Try by id first
        if let Some(device) = devices.get(label) {
            return Some(device.clone());
        }

        for d in devices.values() {
            if d.name().eq_ignore_ascii_case(label)
                || d.id.eq_ignore_ascii_case(label)
                || topic_safe_id(d).eq_ignore_ascii_case(label)
                || d.ip_addr()
                    .map(|ip| ip.to_string().eq_ignore_ascii_case(label))
                    .unwrap_or(false)
                || d.computed_name().eq_ignore_ascii_case(label)
            {
                return Some(d.clone());
            }
        }

        None
    }

    pub async fn set_hass_client(&self, client: HassClient) {
        self.hass_client.lock().await.replace(client);
    }

    pub async fn get_hass_client(&self) -> Option<HassClient> {
        self.hass_client.lock().await.clone()
    }

    /// Make this the IoT connection unless one is already running. Checked
    /// and set under one lock, so two starts cannot both succeed.
    pub async fn install_iot_client(&self, client: IotClient) -> bool {
        let mut current = self.iot_client.lock().await;
        if current.is_some() {
            return false;
        }
        current.replace(client);
        true
    }

    /// Drop the IoT connection if it is still the given one.
    pub async fn retire_iot_client(&self, session: u64) {
        let mut current = self.iot_client.lock().await;
        if current
            .as_ref()
            .is_some_and(|client| client.session() == session)
        {
            current.take();
        }
    }

    pub async fn get_iot_client(&self) -> Option<IotClient> {
        self.iot_client.lock().await.clone()
    }

    pub async fn set_lan_client(&self, client: LanClient) {
        self.lan_client.lock().await.replace(client);
    }

    pub async fn get_lan_client(&self) -> Option<LanClient> {
        self.lan_client.lock().await.clone()
    }

    pub async fn set_platform_client(&self, client: GoveeApiClient) {
        self.platform_client.lock().await.replace(client);
    }

    pub async fn get_platform_client(&self) -> Option<GoveeApiClient> {
        self.platform_client.lock().await.clone()
    }

    pub async fn set_undoc_client(&self, client: GoveeUndocumentedApi) {
        self.undoc_client.lock().await.replace(client);
    }

    #[allow(dead_code)]
    pub async fn get_undoc_client(&self) -> Option<GoveeUndocumentedApi> {
        self.undoc_client.lock().await.clone()
    }

    pub async fn poll_iot_api(self: &Arc<Self>, device: &Device) -> anyhow::Result<bool> {
        if let Some(iot) = self.get_iot_client().await {
            if let Some(info) = device.undoc_device_info.clone() {
                if iot.is_device_compatible(&info.entry) {
                    let device_state = device.device_state();
                    log::info!("requesting update via IoT MQTT {device} {device_state:?}");
                    match iot
                        .request_status_update(&info.entry)
                        .await
                        .context("iot.request_status_update")
                    {
                        Err(err) => {
                            log::error!("Failed: {err:#}");
                        }
                        Ok(()) => {
                            // The response will come in async via the mqtt loop in iot.rs
                            // However, if the device is offline, nothing will change our state.
                            // Let's explicitly mark the device as having been polled so that
                            // we don't keep sending a request every minute.
                            self.device_mut(&device.sku, &device.id)
                                .await
                                .set_last_polled();

                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    pub async fn poll_platform_api(self: &Arc<Self>, device: &Device) -> anyhow::Result<bool> {
        if let Some(client) = self.get_platform_client().await {
            if let DeviceType::Other(other) = &device.device_type() {
                // Cannot poll an unknown device
                // <https://github.com/wez/govee2mqtt/issues/391>
                // <https://github.com/wez/govee2mqtt/issues/501>
                // <https://github.com/wez/govee2mqtt/issues/394>
                log::trace!("device {device} cannot be polled because it has type Other: {other}");
                return Ok(false);
            }

            let device_state = device.device_state();
            log::info!("requesting update via Platform API {device} {device_state:?}");
            if let Some(info) = &device.http_device_info {
                // Throttle attempts as well as successful observations. Otherwise
                // an appliance's omitted IoT capabilities trigger a request on
                // every periodic pass while the Platform API is failing. Failed
                // attempts back off from 60 seconds up to the poll interval.
                self.device_mut(&device.sku, &device.id)
                    .await
                    .note_platform_poll_attempt();
                let requested = Instant::now();
                let http_state = client
                    .get_device_state(info)
                    .await
                    .context("get_device_state")?;
                log::trace!("updated state for {device}");

                {
                    let mut device = self.device_mut(&device.sku, &device.id).await;
                    device.set_http_device_state_from_poll(http_state, requested);
                    device.note_platform_poll_success();
                }
                self.notify_of_state_change(&device.id)
                    .await
                    .context("state.notify_of_state_change")?;
                return Ok(true);
            }
        } else {
            log::trace!(
                "device {device} wanted a status update, but there is no platform client available"
            );
        }
        Ok(false)
    }

    async fn poll_lan_api<F: Fn(&LanDeviceStatus) -> bool>(
        self: &Arc<Self>,
        device: &LanDevice,
        acceptor: F,
    ) -> anyhow::Result<()> {
        self.read_lan_status(device, acceptor).await?;
        self.notify_of_state_change(&device.device).await
    }

    /// Keep the latest status even when it does not yet match the command.
    async fn read_lan_status<F: Fn(&LanDeviceStatus) -> bool>(
        self: &Arc<Self>,
        device: &LanDevice,
        acceptor: F,
    ) -> anyhow::Result<bool> {
        match self.get_lan_client().await {
            Some(client) => {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() <= deadline {
                    let requested = Instant::now();
                    let status = client.query_status(device).await?;
                    let accepted = (acceptor)(&status);
                    self.device_mut(&device.sku, &device.device)
                        .await
                        .set_lan_device_status_from_query(status, requested);
                    if accepted {
                        return Ok(true);
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                Ok(false)
            }
            None => anyhow::bail!("LAN control unavailable: no LAN client connected"),
        }
    }

    pub async fn device_control<V: Into<JsonValue>>(
        self: &Arc<Self>,
        device: &Device,
        capability: &DeviceCapability,
        value: V,
    ) -> anyhow::Result<()> {
        let value: JsonValue = value.into();
        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to send {value:?} control to {device}");
                self.dispatch(device)
                    .bind(&client)
                    .control_device(info, capability, value)
                    .await?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to use Platform API to control {device}");
    }

    /// Note a power command the Platform API or AWS IoT accepted. Neither
    /// updates the stored state before it returns (the LAN path waits for the
    /// device's own reply), so the next command in the queue would still read
    /// the old power state. A device that is not stored is left alone.
    async fn record_power_command(&self, device: &Device, on: bool) {
        if let Some(stored) = self.devices_by_id.lock().await.get_mut(&device.id) {
            stored.set_power_command(on);
        }
    }

    /// Note a colour or colour temperature the Platform API or AWS IoT
    /// accepted, for the same reason as `record_power_command`: the stored
    /// state keeps the old colour until the device reports. A colour write
    /// also powers a light on, so it counts as a power-on too.
    async fn record_color_command(&self, device: &Device, color: PendingColor) {
        if let Some(stored) = self.devices_by_id.lock().await.get_mut(&device.id) {
            stored.set_color_command(color);
        }
    }

    pub async fn device_light_power_on(
        self: &Arc<Self>,
        device: &Device,
        on: bool,
    ) -> anyhow::Result<()> {
        if self
            .try_humidifier_set_nightlight(device, self.dispatch(device), |p| p.on = on)
            .await?
        {
            return Ok(());
        }

        let instance_name = device
            .get_light_power_toggle_instance_name()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Unsupported light-only power command for {device}. \
                     Please share the device metadata and state if you report this issue"
                )
            })?;

        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} light power state");
            self.dispatch(device).bind(lan_dev).send_turn(on).await?;
            self.poll_lan_api(lan_dev, |status| status.on == on).await?;
            return Ok(());
        }

        if device.iot_api_supported() {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} light power state");
                    self.dispatch(device)
                        .bind(&iot)
                        .set_power_state(&info.entry, on)
                        .await?;
                    self.record_power_command(device, on).await;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} light {instance_name} state");
                self.dispatch(device)
                    .bind(&client)
                    .set_toggle_state(info, instance_name, on)
                    .await?;
                self.record_power_command(device, on).await;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to control light power state for {device}");
    }

    pub async fn device_power_on(
        self: &Arc<Self>,
        device: &Device,
        on: bool,
    ) -> anyhow::Result<()> {
        self.device_power_on_with_dispatch(device, on, self.dispatch(device))
            .await
    }

    async fn device_power_on_with_dispatch(
        self: &Arc<Self>,
        device: &Device,
        on: bool,
        dispatch: Dispatch<'_>,
    ) -> anyhow::Result<()> {
        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} power state");
            dispatch.bind(lan_dev).send_turn(on).await?;
            self.poll_lan_api(lan_dev, |status| status.on == on).await?;
            return Ok(());
        }

        if device.iot_api_supported() {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} power state");
                    dispatch.bind(&iot).set_power_state(&info.entry, on).await?;
                    self.record_power_command(device, on).await;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} power state");
                dispatch.bind(&client).set_power_state(info, on).await?;
                self.record_power_command(device, on).await;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to control power state for {device}");
    }

    pub async fn device_set_brightness(
        self: &Arc<Self>,
        device: &Device,
        percent: u8,
    ) -> anyhow::Result<()> {
        if self
            .try_humidifier_set_nightlight(device, self.dispatch(device), |p| {
                p.brightness = percent;
                p.on = true;
            })
            .await?
        {
            return Ok(());
        }

        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} brightness");
            self.dispatch(device)
                .bind(lan_dev)
                .send_brightness(percent)
                .await?;
            self.poll_lan_api(lan_dev, |status| status.brightness == percent)
                .await?;
            return Ok(());
        }

        if device.iot_api_supported() {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} brightness");
                    self.dispatch(device)
                        .bind(&iot)
                        .set_brightness(&info.entry, percent)
                        .await?;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} brightness");
                self.dispatch(device)
                    .bind(&client)
                    .set_brightness(info, percent)
                    .await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control brightness for {device}");
    }

    pub async fn device_set_color_temperature(
        self: &Arc<Self>,
        device: &Device,
        kelvin: u32,
    ) -> anyhow::Result<()> {
        self.device_set_color_temperature_with_dispatch(device, kelvin, self.dispatch(device))
            .await
    }

    async fn device_set_color_temperature_with_dispatch(
        self: &Arc<Self>,
        device: &Device,
        kelvin: u32,
        dispatch: Dispatch<'_>,
    ) -> anyhow::Result<()> {
        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} color temperature");
            dispatch
                .bind(lan_dev)
                .send_color_temperature_kelvin(kelvin)
                .await?;
            // Clear before polling: poll_lan_api emits the state notification, so the
            // scene must already be cleared or HA briefly sees the new color + old scene.
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene(None);
            self.poll_lan_api(lan_dev, |status| status.color_temperature_kelvin == kelvin)
                .await?;
            return Ok(());
        }

        if device.iot_api_supported() {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} color temperature");
                    dispatch
                        .bind(&iot)
                        .set_color_temperature(&info.entry, kelvin)
                        .await?;
                    self.record_color_command(device, PendingColor::Kelvin(kelvin))
                        .await;
                    self.record_active_scene(device, None).await?;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} color temperature");
                dispatch
                    .bind(&client)
                    .set_color_temperature(info, kelvin)
                    .await?;
                self.record_color_command(device, PendingColor::Kelvin(kelvin))
                    .await;
                self.record_active_scene(device, None).await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control color temperature for {device}");
    }

    // FIXME: this function probably shouldn't exist here
    async fn try_humidifier_set_nightlight<F: Fn(&mut SetHumidifierNightlightParams)>(
        self: &Arc<Self>,
        device: &Device,
        dispatch: Dispatch<'_>,
        apply: F,
    ) -> anyhow::Result<bool> {
        let mut params: SetHumidifierNightlightParams =
            device.nightlight_state.unwrap_or_default().into();
        (apply)(&mut params);

        if let Ok(command) = Base64HexBytes::encode_for_sku(&device.sku, &params) {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} color");
                    dispatch
                        .bind(&iot)
                        .send_real(&info.entry, command.base64())
                        .await?;
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }

    pub async fn humidifier_set_parameter(
        self: &Arc<Self>,
        device: &Device,
        work_mode: i64,
        value: i64,
    ) -> anyhow::Result<()> {
        if let Ok(command) = Base64HexBytes::encode_for_sku(
            &device.sku,
            &SetHumidifierMode {
                mode: work_mode as u8,
                param: value as u8,
            },
        ) {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    self.dispatch(device)
                        .bind(&iot)
                        .send_real(&info.entry, command.base64())
                        .await?;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                self.dispatch(device)
                    .bind(&client)
                    .set_work_mode(info, work_mode, value)
                    .await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control humidifier parameter work_mode={work_mode} for {device}");
    }

    pub async fn device_set_color_rgb(
        self: &Arc<Self>,
        device: &Device,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<()> {
        self.device_set_color_rgb_with_dispatch(device, r, g, b, self.dispatch(device))
            .await
    }

    async fn device_set_color_rgb_with_dispatch(
        self: &Arc<Self>,
        device: &Device,
        r: u8,
        g: u8,
        b: u8,
        dispatch: Dispatch<'_>,
    ) -> anyhow::Result<()> {
        if self
            .try_humidifier_set_nightlight(device, dispatch, |p| {
                p.r = r;
                p.g = g;
                p.b = b;
                p.on = true;
            })
            .await?
        {
            return Ok(());
        }

        if let Some(lan_dev) = &device.lan_device {
            let color = crate::lan_api::DeviceColor { r, g, b };
            log::info!("Using LAN API to set {device} color");
            dispatch.bind(lan_dev).send_color_rgb(color).await?;
            // Clear before polling: poll_lan_api emits the state notification, so the
            // scene must already be cleared or HA briefly sees the new color + old scene.
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene(None);
            self.poll_lan_api(lan_dev, |status| status.color == color)
                .await?;
            return Ok(());
        }

        if device.iot_api_supported() {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} color");
                    dispatch
                        .bind(&iot)
                        .set_color_rgb(&info.entry, r, g, b)
                        .await?;
                    self.record_color_command(
                        device,
                        PendingColor::Rgb(crate::lan_api::DeviceColor { r, g, b }),
                    )
                    .await;
                    self.record_active_scene(device, None).await?;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} color");
                dispatch.bind(&client).set_color_rgb(info, r, g, b).await?;
                self.record_color_command(
                    device,
                    PendingColor::Rgb(crate::lan_api::DeviceColor { r, g, b }),
                )
                .await;
                self.record_active_scene(device, None).await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control color for {device}");
    }

    pub async fn poll_after_control(self: &Arc<Self>, id: String) {
        let Some(device) = self.device_by_id(&id).await else {
            return;
        };

        let iot_available = self.get_iot_client().await.is_some();

        if device.pollable_via_iot() && iot_available {
            return;
        }
        if device.pollable_via_lan() {
            return;
        }

        // Add a slight delay, as the status returned
        // by the platform API isn't guaranteed to be
        // coherent with the command we just issued
        // right away :-/
        sleep(POLL_AFTER_CONTROL_DELAY).await;

        log::info!("Polling {device} to get latest state after control");
        // Re-read after the delay so a regular poll that landed meanwhile is
        // not mistaken for this read's change.
        let before = self
            .device_by_id(&id)
            .await
            .as_ref()
            .and_then(platform_state_snapshot);
        match self.poll_platform_api(&device).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                log::error!("Polling {device} failed: {err:#}");
                return;
            }
        }

        // Fan and humidifier entities show only reported state, so a read that
        // still predates the command would leave the old value showing until
        // the next regular poll. Check once more if nothing changed.
        let reported_state_only = matches!(
            device.device_type(),
            DeviceType::Fan
                | DeviceType::AirPurifier
                | DeviceType::Humidifier
                | DeviceType::Dehumidifier
        );
        let unchanged = self
            .device_by_id(&id)
            .await
            .is_some_and(|current| platform_state_snapshot(&current) == before);
        if reported_state_only && unchanged {
            sleep(POLL_AFTER_CONTROL_RETRY_DELAY).await;
            log::info!("Polling {device} again; the first read showed no change");
            if let Err(err) = self.poll_platform_api(&device).await {
                log::error!("Polling {device} failed: {err:#}");
            }
        }
    }

    pub async fn device_list_scenes(&self, device: &Device) -> anyhow::Result<Vec<String>> {
        // TODO: some plumbing to maintain offline scene controls for preferred-LAN control
        // Flatten the cached categorized catalog to a flat name list so this path shares
        // the same `scene_catalog_cache` as `device_list_scenes_categorized()` rather than
        // hitting the Govee API on every call.
        let catalog = self.device_list_scenes_categorized(device).await?;
        let names = catalog
            .into_iter()
            .flat_map(|cat| cat.scenes.into_iter().map(|scene| scene.name))
            .collect();
        Ok(sort_and_dedup_scenes(names))
    }

    /// Clears every device's in-memory scene-catalog cache. The MQTT cache-purge
    /// button only recreates the on-disk cache; without this, a stale scene catalog
    /// would survive a purge and only clear on a full restart.
    pub async fn clear_scene_catalogs(&self) {
        for device in self.devices_by_id.lock().await.values_mut() {
            device.clear_scene_catalog();
        }
    }

    /// Returns the scene catalog with category structure preserved.
    /// Unlike `device_list_scenes()` which returns a flat `Vec<String>`,
    /// this preserves category groupings and icon URLs from the Govee API.
    /// Results are cached in the Device struct after first fetch.
    pub async fn device_list_scenes_categorized(
        &self,
        device: &Device,
    ) -> anyhow::Result<Vec<SceneCatalogCategory>> {
        let device = self
            .device_by_id(&device.id)
            .await
            .unwrap_or_else(|| device.clone());
        let mut cached = device.scene_catalog_cache().cloned();
        if let Some(cached) = &mut cached {
            retain_executable_scenes(&mut cached.categories);
        }

        if let Some(cached) = &cached {
            if !self.should_refresh_scene_catalog(&device, cached).await {
                return Ok(cached.categories.clone());
            }
        }
        if device.diy_scenes_retry_at.is_some() {
            // The next attempt waits again, however this one ends.
            self.device_mut(&device.sku, &device.id)
                .await
                .diy_scenes_retry_at = Some(Utc::now() + FIVE_MINUTES);
        }

        let (mut catalog, complete) = match self.fetch_scene_catalog(&device).await {
            Ok(fetched) => fetched,
            Err(err) => {
                if let Some(cached) = cached {
                    log::warn!(
                        "Scene catalog refresh failed for {device}: {err:#}; using cached catalog"
                    );
                    return Ok(cached.categories);
                }
                return Err(err);
            }
        };
        // Normalize before testing emptiness so an empty-only upstream catalog
        // uses the same cached fallback and recovery rules as an empty response.
        retain_executable_scenes(&mut catalog.categories);

        // On refresh, keep the cached scenes if the fresh fetch came back empty (e.g. a
        // transient upstream failure) rather than serving an empty list. The fresh
        // `platform_signature` is still adopted below so the refresh check settles
        // instead of refetching on every state notification. (The platform-vs-undoc
        // source tradeoff is handled inside `fetch_scene_catalog`, which uses the
        // platform names as the authoritative spine and enriches them with undoc
        // icons/hints — so a refresh never drops controllable scenes or their media.)
        if let Some(cached) = &cached {
            if catalog.categories.is_empty() && !cached.categories.is_empty() {
                if device.scene_catalog_lacks_diy() {
                    return Ok(cached.categories.clone());
                }
                catalog.categories = cached.categories.clone();
            }
        }

        // Cache the (possibly preserved) catalog so the platform-signature refresh
        // check stabilizes. A still-empty result is left uncached so a device whose
        // metadata hasn't loaded yet isn't pinned to "no scenes".
        if !catalog.categories.is_empty() {
            let mut device = self.device_mut(&device.sku, &device.id).await;
            device.diy_scenes_retry_at = (!complete).then(|| Utc::now() + FIVE_MINUTES);
            if !complete {
                // A catalog that lacks its DIY scenes does not replace a complete one,
                // not even one that another request stored in the meantime.
                let current = device.scene_catalog_cache();
                if let Some(current) = current.filter(|c| c.platform_signature.is_some()) {
                    let mut categories = current.categories.clone();
                    retain_executable_scenes(&mut categories);
                    if !categories.is_empty() {
                        return Ok(categories);
                    }
                }
            }
            device.set_scene_catalog(catalog.clone());
        }

        Ok(catalog.categories)
    }

    /// The scene catalog for a retained topic. That is not sent again when missing DIY
    /// scenes are back, so a catalog without them must not replace a complete one there:
    /// `None` while they are missing, and for a device without scenes.
    pub async fn retainable_scene_catalog(
        &self,
        device: &Device,
    ) -> Option<Vec<SceneCatalogCategory>> {
        self.device_list_scenes_categorized(device).await.ok()?;
        // Another request can store a different catalog at any time, so take the scenes
        // and what is known about them from one copy of the device.
        let device = self.device_by_id(&device.id).await?;
        if device.scene_catalog_lacks_diy() {
            return None;
        }
        let mut categories = device.scene_catalog_cache()?.categories.clone();
        retain_executable_scenes(&mut categories);
        (!categories.is_empty()).then_some(categories)
    }

    /// Fetches the scene catalog from the Govee API (no caching), and whether it is
    /// complete: `false` while the DIY scenes are missing because their request failed.
    async fn fetch_scene_catalog(
        &self,
        device: &Device,
    ) -> anyhow::Result<(SceneCatalogCache, bool)> {
        let platform_client = self.get_platform_client().await;
        let mut platform_signature = platform_client
            .as_ref()
            .and_then(|_| scene_platform_signature(device));
        let mut complete = true;

        // Platform API is the authoritative set of controllable scene names but carries
        // no icons/hints. When it returns names, use them as the spine and enrich each
        // with icon/hint metadata from the undocumented API, matched by name. Scenes with
        // no undoc match still appear (without a thumbnail); undoc-only scenes the platform
        // can't drive are intentionally dropped. This is strictly >= using either source
        // alone: it never hides a controllable scene and never loses a thumbnail that exists.
        if let Some(client) = platform_client {
            if let Some(info) = &device.http_device_info {
                let (names, all_listed) = client.scene_names(info).await?;
                if !all_listed {
                    complete = false;
                    platform_signature = None;
                }
                let names = sort_and_dedup_scenes(names);
                if !names.is_empty() {
                    let media = scene_media_by_name(&device.sku).await;
                    let catalog = SceneCatalogCache {
                        platform_signature,
                        categories: vec![SceneCatalogCategory {
                            name: "All".to_string(),
                            scenes: enrich_scene_names(names, &media),
                        }],
                    };
                    return Ok((catalog, complete));
                }
            }
        }

        // No platform names available — fall back to the undocumented catalog wholesale
        // (preserves its real category groupings, icons, and hints). A failed lookup
        // is an error, not an empty catalog: an empty list would remove a published
        // scene select and empty the nightlight's effects. A device without a scene
        // or mode capability has nothing to lose, and an error would keep its list
        // incomplete for good.
        let categories = match GoveeUndocumentedApi::get_scenes_for_device(&device.sku).await {
            Ok(categories) => categories,
            Err(err) if !device.may_have_scenes() => {
                log::debug!("No fallback scenes for {device}: {err:#}");
                vec![]
            }
            Err(err) => return Err(err.context("fallback scene lookup")),
        };
        let mut result = vec![];
        for cat in categories {
            let mut scenes = vec![];
            for scene in cat.scenes {
                // Same validity filter as device_list_scenes():
                // include only if at least one LightEffectEntry has scene_code != 0
                let valid = scene
                    .light_effects
                    .iter()
                    .any(|effect| effect.scene_code != 0);
                if valid {
                    scenes.push(SceneCatalogEntry {
                        name: scene.scene_name,
                        icon_urls: scene.icon_urls,
                        hint: if scene.scenes_hint.is_empty() {
                            None
                        } else {
                            Some(scene.scenes_hint)
                        },
                    });
                }
            }
            if !scenes.is_empty() {
                result.push(SceneCatalogCategory {
                    name: cat.category_name,
                    scenes,
                });
            }
        }
        let catalog = SceneCatalogCache {
            platform_signature,
            categories: result,
        };
        Ok((catalog, complete))
    }

    async fn should_refresh_scene_catalog(
        &self,
        device: &Device,
        cache: &SceneCatalogCache,
    ) -> bool {
        if self.get_platform_client().await.is_none() {
            return false;
        }

        if let Some(retry_at) = device.diy_scenes_retry_at {
            return Utc::now() >= retry_at;
        }

        let current_signature = scene_platform_signature(device);
        current_signature.is_some() && cache.platform_signature != current_signature
    }

    pub async fn device_set_target_temperature(
        self: &Arc<Self>,
        device: &Device,
        instance_name: &str,
        target: TemperatureValue,
    ) -> anyhow::Result<()> {
        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} target temperature to {target}");
                self.dispatch(device)
                    .bind(&client)
                    .set_target_temperature(info, instance_name, target)
                    .await?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to set temperature for {device}");
    }

    /// Record the scene a successful command left active (`None` for none)
    /// on the canonical device. A scene, music or segment colour write also
    /// takes a device out of video mode (see `Device::set_active_scene`),
    /// which Govee never reports, and none of these commands is polled
    /// afterwards for a LAN-pollable device. So when the write moved the
    /// video-mode latch, Home Assistant is told right away, or the Dream
    /// View Toggle would keep showing ON until the next periodic query.
    pub(crate) async fn record_active_scene(
        self: &Arc<Self>,
        device: &Device,
        scene: Option<&str>,
    ) -> anyhow::Result<()> {
        let left_video_mode = {
            let mut canonical = self.device_mut(&device.sku, &device.id).await;
            let was_in_video_mode = canonical.video_mode() == Some(true);
            canonical.set_active_scene(scene);
            was_in_video_mode
        };
        if left_video_mode {
            // The device guard is released: notifying while holding it deadlocks.
            self.notify_of_state_change(&device.id).await?;
        }
        Ok(())
    }

    pub async fn device_set_scene(
        self: &Arc<Self>,
        device: &Device,
        scene: &str,
    ) -> anyhow::Result<()> {
        self.device_set_scene_with_music_color(device, scene, None)
            .await
    }

    /// Set a scene, optionally carrying the Platform API's single music-mode
    /// colour. The colour only has meaning for `Music:` effects; other scene
    /// and LAN paths retain their existing behaviour.
    pub async fn device_set_scene_with_music_color(
        self: &Arc<Self>,
        device: &Device,
        scene: &str,
        music_color: Option<DeviceColor>,
    ) -> anyhow::Result<()> {
        // TODO: some plumbing to maintain offline scene controls for preferred-LAN control
        let avoid_platform_api = device.avoid_platform_api();

        if !avoid_platform_api {
            if let Some(client) = self.get_platform_client().await {
                if let Some(info) = &device.http_device_info {
                    log::info!("Using Platform API to set {device} to scene {scene}");
                    let settings = if scene.strip_prefix("Music: ").is_some() {
                        // Music styles carry the stored sensitivity preference:
                        // it cannot be sent on its own, so it rides the style
                        // change. Read it fresh rather than from `device`:
                        // callers hold a snapshot cloned before they acquire the
                        // per-device permit, so a queued slider write would
                        // otherwise be lost.
                        let sensitivity = self
                            .device_music_sensitivity(&device.id)
                            .await
                            .unwrap_or_else(|| device.music_sensitivity());
                        let rgb = music_color.map(|color| {
                            ((color.r as u32) << 16) | ((color.g as u32) << 8) | color.b as u32
                        });
                        MusicModeSettings { sensitivity, rgb }
                    } else {
                        // Ordinary scenes ignore music-only settings and avoid
                        // touching the canonical device map on this hot path.
                        MusicModeSettings::default()
                    };
                    let (capability, value) = client.resolve_scene(info, scene, settings).await?;
                    self.dispatch(device)
                        .bind(&client)
                        .control_device(info, &capability, value)
                        .await?;
                    self.record_active_scene(device, Some(scene)).await?;
                    return Ok(());
                }
            }
        }

        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} to scene {scene}");
            let encoded = lan_dev.encode_scene_by_name(scene).await?;
            self.dispatch(device)
                .bind(lan_dev)
                .send_real(encoded)
                .await?;

            self.record_active_scene(device, Some(scene)).await?;
            return Ok(());
        }

        anyhow::bail!("Unable to set scene for {device}");
    }

    /// Program music mode with a caller-chosen palette. LAN-only: the
    /// frames ride `ptReal`, and no other transport is verified for them
    /// (docs/MUSIC_MODE.md). The burst is UDP without acknowledgement, so
    /// it is sent twice, like the Govee app does — the sequence is
    /// idempotent, and a lost burst otherwise means a silently ignored
    /// command.
    pub async fn device_set_music_palette(
        self: &Arc<Self>,
        device: &Device,
        command: &SetMusicPalette,
    ) -> anyhow::Result<()> {
        let encoded = Base64HexBytes::encode_for_sku("Generic:Light", command)?.base64();

        if let Some(lan_dev) = &device.lan_device {
            log::info!("Using LAN API to set {device} music palette");
            self.dispatch(device)
                .bind(lan_dev)
                .send_real(encoded.clone())
                .await?;
            sleep(Duration::from_millis(300)).await;
            self.dispatch(device)
                .bind(lan_dev)
                .send_real(encoded)
                .await?;
            // The device no longer shows whatever scene the bridge last
            // applied; music mode replaces it.
            self.record_active_scene(device, None).await?;
            return Ok(());
        }

        anyhow::bail!(
            "Unable to set music palette for {device}: it was not discovered \
             on the LAN. Music palettes are LAN-only; check that LAN Control \
             is enabled for this device in the Govee Home app"
        );
    }

    /// The AWS IoT session to send a device command over in place of a LAN
    /// record that has gone quiet: the device has such a record, nothing has
    /// answered there lately, and the session can carry the device's
    /// commands. Switching Dream View off uses it for the colour write and
    /// the power restore.
    async fn iot_in_place_of_lan<'a>(
        &self,
        device: &'a Device,
    ) -> Option<(IotClient, &'a crate::service::device::UndocDeviceInfo)> {
        if device.lan_device.is_none() || device.answers_on_lan() || !device.iot_api_supported() {
            return None;
        }
        Some((
            self.get_iot_client().await?,
            device.undoc_device_info.as_ref()?,
        ))
    }

    /// Put a TV backlight into video (camera sync) mode: whole screen,
    /// movie style, full saturation. The Platform API's `dreamViewToggle`
    /// answers 400 "The device does not has DreamView" on the H605C even
    /// though the device advertises the capability, so the BLE-style frame
    /// rides `ptReal` over the AWS IoT session, the route verified on the
    /// H605C. It is sent over that session only, whether or not the device
    /// also answers on the LAN: nobody has seen the frame work over the
    /// LAN, and a UDP send gets no reply, so a strip that ignored it would
    /// still show the switch as on. Without a session or an account entry
    /// for the device nothing is sent or published. Explicit ON still cancels
    /// the pending power-off but leaves the mode latch unchanged.
    /// Leaving the mode is any colour write: see
    /// `device_leave_video_mode`.
    pub async fn device_set_video_mode(self: &Arc<Self>, device: &Device) -> anyhow::Result<()> {
        self.dispatch(device).handoff(None).await;
        let encoded = crate::ble::video_mode_command(true, false, 100).base64();

        if let Some((iot, info)) = self
            .get_iot_client()
            .await
            .zip(device.undoc_device_info.as_ref())
        {
            log::info!("Using IoT API to set {device} video mode");
            self.dispatch(device)
                .bind(&iot)
                .send_real(&info.entry, encoded)
                .await?;
            return self.latch_video_mode_on(device).await;
        }

        anyhow::bail!(
            "Unable to start video mode for {device}: it is sent through the Govee \
             account connection (AWS IoT), and there is no session or no account \
             entry for this device. Check that the Govee account login is configured \
             and working. Nothing was sent."
        );
    }

    /// Record that the bridge put the device into video mode and tell Home
    /// Assistant. Govee reports nothing for this mode, and a LAN device is
    /// not polled after a control, so nothing else would publish the
    /// switch's new state until the next periodic query.
    async fn latch_video_mode_on(self: &Arc<Self>, device: &Device) -> anyhow::Result<()> {
        {
            let mut canonical = self.device_mut(&device.sku, &device.id).await;
            canonical.set_active_scene(None);
            canonical.set_video_mode(true);
        }
        // The device guard is released: notifying while holding it deadlocks.
        self.notify_of_state_change(&device.id).await
    }

    /// Leave video mode by writing the last known colour (or colour
    /// temperature) back: the protocol has no video-off opcode, a device
    /// drops the mode as soon as it is given another one. With no known
    /// state the light goes to 6500 K white.
    ///
    /// A colour write also powers a light on, so a light that was off when
    /// the switch was turned off is switched off again afterwards. Home
    /// Assistant is told the latch is off once everything is done: the
    /// colour setters publish while the latch can still be unknown (after a
    /// bridge restart it is, and the write does not invent a state).
    ///
    /// The power state is read from the stored device, not from `device`:
    /// callers hold a clone taken before they acquire the per-device permit,
    /// so a light switched off while the command queued still reads on there.
    /// A power-off the Platform API or IoT accepted but the device has not
    /// reported yet counts too (see `Device::is_powered_off`). The light is
    /// switched off again through the whole-device power switch, because a
    /// device whose `type` the Platform API leaves out has no light-only
    /// power command.
    ///
    /// A device recorded out of video mode with no power-off due is left alone:
    /// writing the colour would wake a dark strip and wipe a running scene,
    /// for example when an automation switches Dream View off every time the
    /// TV goes off. With the record on or unknown the exit is sent. The
    /// record is read here, after the caller waited for the device's turn.
    ///
    /// The power-off of a light that was off is attempted whatever became of
    /// the colour write and of the status read and Home Assistant update
    /// behind it: those can fail after the colour has reached the device,
    /// and the strip would stay on. The first error is returned.
    ///
    /// If the colour was accepted but power-off failed, another explicit
    /// OFF retries just the power-off, choosing a route from current state.
    /// Another control or a report that the strip is off settles it.
    pub async fn device_leave_video_mode(self: &Arc<Self>, device: &Device) -> anyhow::Result<()> {
        let stored = self.device_by_id(&device.id).await;
        let current = stored.as_ref().unwrap_or(device);
        let retry_power_off = current.video_mode() == Some(false)
            && matches!(current.video_power_off, VideoPowerOff::Retry(_));
        if current.video_mode() == Some(false) && !retry_power_off {
            log::info!("{device} is recorded as out of video mode; nothing to send");
            return Ok(());
        }
        let state = current.device_state();
        let was_powered_off = current.is_powered_off() == Some(true);
        // What to write back: the colour the bridge last sent that the
        // device has not reported yet, else the reported one, else 6500 K.
        let restore = match (current.pending_color(), &state) {
            (Some(pending), _) => pending,
            (None, Some(state)) if state.kelvin != 0 => PendingColor::Kelvin(state.kelvin),
            (None, Some(state)) => PendingColor::Rgb(state.color),
            (None, None) => PendingColor::Kelvin(6500),
        };
        // The generic colour and power setters try a LAN record first and
        // give up when it does not answer, so a device whose LAN record has
        // gone quiet is switched off over IoT when that stood in for it on
        // the way in, and over the Platform API otherwise.
        let stand_in = self.iot_in_place_of_lan(current).await;
        let without_lan = if stand_in.is_none()
            && current.lan_device.is_some()
            && !current.answers_on_lan()
            && current.http_device_info.is_some()
            && self.get_platform_client().await.is_some()
        {
            let mut view = current.clone();
            view.lan_device = None;
            Some(view)
        } else {
            None
        };
        let target = without_lan.as_ref().unwrap_or(current);

        let colour_written: anyhow::Result<()> = async {
            if retry_power_off {
                log::info!("Retrying the power-off that leaving video mode owes {device}");
            } else if let Some((iot, info)) = &stand_in {
                log::info!("Using IoT API to leave video mode on {device}");
                match restore {
                    PendingColor::Kelvin(kelvin) => {
                        Dispatch::Untracked
                            .bind(iot)
                            .set_color_temperature(&info.entry, kelvin)
                            .await?;
                    }
                    PendingColor::Rgb(color) => {
                        Dispatch::Untracked
                            .bind(iot)
                            .set_color_rgb(&info.entry, color.r, color.g, color.b)
                            .await?;
                    }
                }
            } else if let Some(lan) = &target.lan_device {
                // A UDP send can succeed with nobody listening. The normal
                // colour setters clear video mode before polling, which would
                // make the next OFF a no-op if the device did not answer.
                match restore {
                    PendingColor::Kelvin(kelvin) => {
                        lan.send_color_temperature_kelvin(kelvin).await?
                    }
                    PendingColor::Rgb(color) => lan.send_color_rgb(color).await?,
                }
                let matched = self
                    .read_lan_status(lan, |status| match restore {
                        PendingColor::Kelvin(kelvin) => status.color_temperature_kelvin == kelvin,
                        PendingColor::Rgb(color) => {
                            status.color == color && status.color_temperature_kelvin == 0
                        }
                    })
                    .await?;
                anyhow::ensure!(
                    matched,
                    "LAN colour did not match when leaving video mode on {device}"
                );
            } else {
                match restore {
                    PendingColor::Kelvin(kelvin) => {
                        self.device_set_color_temperature_with_dispatch(
                            target,
                            kelvin,
                            Dispatch::Untracked,
                        )
                        .await?;
                    }
                    PendingColor::Rgb(color) => {
                        self.device_set_color_rgb_with_dispatch(
                            target,
                            color.r,
                            color.g,
                            color.b,
                            Dispatch::Untracked,
                        )
                        .await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        let restore_power = was_powered_off || retry_power_off;
        {
            let mut stored = self.device_mut(&device.sku, &device.id).await;
            if retry_power_off && !matches!(stored.video_power_off, VideoPowerOff::Retry(_)) {
                return Ok(());
            }
            if colour_written.is_ok() && !retry_power_off {
                stored.set_active_scene(None);
                stored.set_video_mode(false);
            }
            if restore_power && stored.video_mode() == Some(false) {
                stored.video_power_off = VideoPowerOff::Sending(Instant::now());
            }
        }

        let restored_power = if !restore_power {
            Ok(())
        } else if let Some((iot, info)) = &stand_in {
            let sent = Dispatch::Untracked
                .bind(iot)
                .set_power_state(&info.entry, false)
                .await;
            if sent.is_ok() {
                self.record_power_command(device, false).await;
            }
            sent
        } else if let Some(lan) = &target.lan_device {
            async {
                lan.send_turn(false).await?;
                let off = self.read_lan_status(lan, |status| !status.on).await?;
                anyhow::ensure!(
                    off,
                    "LAN power-off was not confirmed when leaving video mode"
                );
                Ok(())
            }
            .await
        } else {
            self.device_power_on_with_dispatch(target, false, Dispatch::Untracked)
                .await
        };
        if restore_power {
            let mut stored = self.device_mut(&device.sku, &device.id).await;
            if let VideoPowerOff::Sending(started) = stored.video_power_off {
                stored.video_power_off = if restored_power.is_err() {
                    VideoPowerOff::Retry(started)
                } else {
                    VideoPowerOff::Idle
                };
            }
        }
        // The device guard is released: notifying while holding it deadlocks.
        let notified = self.notify_of_state_change(&device.id).await;
        for (step, result) in [
            ("colour write", &colour_written),
            ("power-off", &restored_power),
            ("Home Assistant update", &notified),
        ] {
            if let Err(err) = result {
                log::error!("Leaving video mode on {device}: the {step} failed: {err:#}");
            }
        }
        colour_written.and(restored_power).and(notified)
    }

    // Take care not to call this while you hold a mutable device
    // reference, as that will deadlock!
    pub async fn notify_of_state_change(self: &Arc<Self>, device_id: &str) -> anyhow::Result<()> {
        let Some(canonical_device) = self.device_by_id(device_id).await else {
            anyhow::bail!("Device not found: {device_id}");
        };

        if let Some(hass) = self.get_hass_client().await {
            hass.advise_hass_of_light_state(&canonical_device, self)
                .await?;
        }

        Ok(())
    }
}

fn retain_executable_scenes(categories: &mut Vec<SceneCatalogCategory>) {
    for category in categories.iter_mut() {
        category.scenes.retain(|scene| !scene.name.is_empty());
    }
    categories.retain(|category| !category.scenes.is_empty());
}

pub fn sort_and_dedup_scenes(mut scenes: Vec<String>) -> Vec<String> {
    scenes.sort_by_key(|s| s.to_ascii_lowercase());
    scenes.dedup();
    scenes
}

fn scene_platform_signature(device: &Device) -> Option<String> {
    let info = device.http_device_info.as_ref()?;
    let mut capabilities: Vec<_> = info
        .capabilities
        .iter()
        .map(|cap| format!("{:?}:{}", cap.kind, cap.instance))
        .collect();
    capabilities.sort();
    Some(format!(
        "{}:{}:{}",
        info.sku,
        info.device,
        capabilities.join("|")
    ))
}

/// Best-effort map of scene name (lowercased) -> (icon_urls, hint) from the
/// undocumented API, used to enrich the authoritative platform scene list. Returns
/// an empty map when the undocumented API is unavailable, so enrichment degrades to
/// platform-names-only rather than failing. The first occurrence of a name wins.
async fn scene_media_by_name(sku: &str) -> HashMap<String, (Vec<String>, Option<String>)> {
    let mut media = HashMap::new();
    if let Ok(categories) = GoveeUndocumentedApi::get_scenes_for_device(sku).await {
        for cat in categories {
            for scene in cat.scenes {
                let hint = if scene.scenes_hint.is_empty() {
                    None
                } else {
                    Some(scene.scenes_hint)
                };
                media
                    .entry(scene.scene_name.to_ascii_lowercase())
                    .or_insert((scene.icon_urls, hint));
            }
        }
    }
    media
}

/// Builds scene entries from the authoritative platform name list, attaching undoc
/// icon/hint metadata where the name matches (case-insensitively). Every platform
/// name yields exactly one entry; a name with no media match still appears with empty
/// media. Undoc-only names (not in `names`) are not represented — the platform decides
/// the controllable set.
fn enrich_scene_names(
    names: Vec<String>,
    media: &HashMap<String, (Vec<String>, Option<String>)>,
) -> Vec<SceneCatalogEntry> {
    names
        .into_iter()
        .map(|name| {
            let (icon_urls, hint) = media
                .get(&name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default();
            SceneCatalogEntry {
                name,
                icon_urls,
                hint,
            }
        })
        .collect()
}

/// The controllable part of the cached Platform state. Sensor readings such as
/// air quality or filter life drift between polls, so including them would make
/// a read that still predates a command look like a change.
fn platform_state_snapshot(device: &Device) -> Option<serde_json::Value> {
    let state = device.http_device_state.as_ref()?;
    let controls: Vec<_> = state
        .capabilities
        .iter()
        .filter(|cap| {
            !matches!(
                cap.kind,
                DeviceCapabilityKind::Property
                    | DeviceCapabilityKind::Event
                    | DeviceCapabilityKind::Online
            )
        })
        .collect();
    serde_json::to_value(controls).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform_api::test::SceneCatalogFixture;
    use crate::platform_api::{GoveeApiClient, HttpDeviceInfo};

    #[tokio::test]
    async fn handoff_only_cancels_a_live_retry_and_never_inserts_a_device() {
        let state = State::new();
        let id = "AA:BB:CC:DD:EE:FF:01:01";
        let stale = Device::new("H605C", id);
        let dispatch = state.dispatch(&stale);
        dispatch.handoff(None).await;
        assert!(state.device_by_id(id).await.is_none());
        let started = Instant::now();
        for (before, after) in [
            (VideoPowerOff::Idle, VideoPowerOff::Idle),
            (
                VideoPowerOff::Sending(started),
                VideoPowerOff::Sending(started),
            ),
            (VideoPowerOff::Retry(started), VideoPowerOff::Idle),
        ] {
            state.device_mut("H605C", id).await.video_power_off = before;
            dispatch.handoff(None).await;
            dispatch.handoff(None).await;
            assert_eq!(state.device_by_id(id).await.unwrap().video_power_off, after);
        }
    }

    #[tokio::test]
    async fn handoff_for_a_shortcut_only_clears_matching_retries() {
        use crate::service::hass::tests::iot_entry;
        let state = State::new();
        let started = Instant::now();
        let retry = VideoPowerOff::Retry(started);
        let sending = VideoPowerOff::Sending(started);
        // Two strips stay listed under one topic when a refresh has moved it
        // to another strip but the old entry has not been replaced.
        let strips = [
            ("01", Some("test/a"), retry, VideoPowerOff::Idle),
            ("02", Some("test/a"), retry, VideoPowerOff::Idle),
            ("03", Some("test/a"), sending, sending),
            (
                "04",
                Some("test/a"),
                VideoPowerOff::Idle,
                VideoPowerOff::Idle,
            ),
            ("05", Some("test/b"), retry, retry),
            ("06", None, retry, retry),
        ]
        .map(|(n, topic, before, after)| {
            (format!("AA:BB:CC:DD:EE:FF:01:{n}"), topic, before, after)
        });
        for (id, topic, before, _) in &strips {
            let mut device = state.device_mut("H605C", id).await;
            if let Some(topic) = topic {
                device.set_undoc_device_info(iot_entry(id, topic), None);
            }
            device.video_power_off = *before;
        }
        for topic in [None, Some("test/A"), Some("test/unknown")] {
            Dispatch::Shortcut(&state).handoff(topic).await;
            for (id, _, before, _) in &strips {
                assert_eq!(
                    state.device_by_id(id).await.unwrap().video_power_off,
                    *before
                );
            }
        }
        Dispatch::Shortcut(&state).handoff(Some("test/a")).await;
        for (id, _, _, after) in &strips {
            assert_eq!(
                state.device_by_id(id).await.unwrap().video_power_off,
                *after
            );
        }
        assert_eq!(state.devices().await.len(), strips.len());
    }

    /// Stops the shortcut between its two messages by queueing on the device
    /// map right behind its first handoff.
    #[tokio::test]
    async fn strip_found_between_two_messages_is_cleared() {
        use crate::service::hass::tests::{
            connected_client, first_shortcut_targets, iot_entry, poll_once, spawn_capturing_broker,
        };
        let first = "AA:BB:CC:DD:EE:FF:01:01";
        let late = "AA:BB:CC:DD:EE:FF:01:02";
        let owed = VideoPowerOff::Retry(Instant::now());
        for (messages, found_in_time) in
            [(["test/b", "test/a"], false), (["test/a", "test/b"], true)]
        {
            let (port, _published) = spawn_capturing_broker();
            let state = State::new();
            assert!(
                state
                    .install_iot_client(IotClient::from_client(connected_client(port).await))
                    .await
            );
            for id in [first, late] {
                state.device_mut("H605C", id).await.video_power_off = owed;
            }
            state
                .device_mut("H605C", first)
                .await
                .set_undoc_device_info(iot_entry(first, "test/a"), None);
            let item = serde_json::from_value(serde_json::json!({
                "name": "Test shortcut",
                "entries": messages.map(|topic| serde_json::json!({"topic": topic, "msgs": [{"value": 1}]}))
            }))
            .unwrap();
            let snapshot = state.device_by_id(first).await.unwrap();
            let permit = state.acquire_device_update_permit(&snapshot).await.unwrap();
            let mut shortcut = std::pin::pin!(state.activate_one_click(&item));
            assert_eq!(
                first_shortcut_targets(&state, shortcut.as_mut()).await,
                [first]
            );

            let held = state.devices_by_id.lock().await;
            drop(permit);
            assert!(poll_once(shortcut.as_mut()).await.is_pending());
            let mut between = std::pin::pin!(state.devices_by_id.lock());
            assert!(poll_once(between.as_mut()).await.is_pending());
            drop(held);
            let discover = async {
                let mut devices = between.await;
                let expected = if messages[0] == "test/a" {
                    VideoPowerOff::Idle
                } else {
                    owed
                };
                assert_eq!(devices[first].video_power_off, expected);
                assert_eq!(devices[late].video_power_off, owed);
                devices
                    .get_mut(late)
                    .unwrap()
                    .set_undoc_device_info(iot_entry(late, "test/b"), None);
            };
            let (sent, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(shortcut, discover)
            })
            .await
            .unwrap();
            sent.unwrap();

            let power_off = |id: &str| {
                let id = id.to_string();
                let state = &state;
                async move { state.device_by_id(&id).await.unwrap().video_power_off }
            };
            assert_eq!(power_off(first).await, VideoPowerOff::Idle);
            let expected = if found_in_time {
                VideoPowerOff::Idle
            } else {
                owed
            };
            assert_eq!(power_off(late).await, expected, "{messages:?}");
        }
    }

    /// A strip found while the shortcut waits is not reserved, so a power-off
    /// it has already started keeps its own result.
    #[tokio::test]
    async fn late_strip_mid_power_off_keeps_its_own_result() {
        use crate::service::hass::tests::{
            connected_client, dark_strip_left_lit, dream_view_command, first_shortcut_targets,
            iot_entry, payloads_on, poll_once, spawn_capturing_broker,
        };
        let first = "AA:BB:CC:DD:EE:FF:01:01";
        let late = "AA:BB:CC:DD:EE:FF:42:2A";
        for fails in [true, false] {
            let (state, captured, fail_power) = dark_strip_left_lit().await;
            fail_power.store(fails, std::sync::atomic::Ordering::SeqCst);
            let (port, published) = spawn_capturing_broker();
            assert!(
                state
                    .install_iot_client(IotClient::from_client(connected_client(port).await))
                    .await
            );
            state
                .device_mut("H605C", first)
                .await
                .set_undoc_device_info(iot_entry(first, "test/a"), None);
            let item = serde_json::from_value(serde_json::json!({
                "name": "Test shortcut", "entries": [
                    {"topic": "test/a", "msgs": [{"value": 1}]},
                    {"topic": "test/b", "msgs": [{"value": 2}]}
                ]
            }))
            .unwrap();
            let snapshot = state.device_by_id(first).await.unwrap();
            let permit = state.acquire_device_update_permit(&snapshot).await.unwrap();
            let mut shortcut = std::pin::pin!(state.activate_one_click(&item));
            assert_eq!(
                first_shortcut_targets(&state, shortcut.as_mut()).await,
                [first]
            );

            let platform = state.platform_client.lock().await;
            let mut off = std::pin::pin!(dream_view_command(&state, late, "OFF"));
            let sending = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    assert!(poll_once(off.as_mut()).await.is_pending());
                    let power_off = state.device_by_id(late).await.unwrap().video_power_off;
                    if matches!(power_off, VideoPowerOff::Sending(_)) {
                        return power_off;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(captured.lock().unwrap().len(), 2);

            state
                .device_mut("H605C", late)
                .await
                .set_undoc_device_info(iot_entry(late, "test/b"), None);
            drop(permit);
            tokio::time::timeout(Duration::from_secs(3), shortcut)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                payloads_on(&published, "test/b", Duration::from_secs(2)).await,
                [r#"{"value":2}"#]
            );
            assert_eq!(
                state.device_by_id(late).await.unwrap().video_power_off,
                sending
            );
            assert_eq!(captured.lock().unwrap().len(), 2);

            drop(platform);
            let result = tokio::time::timeout(Duration::from_secs(3), off)
                .await
                .unwrap();
            assert_eq!(result.is_err(), fails);
            let VideoPowerOff::Sending(started) = sending else {
                unreachable!()
            };
            assert_eq!(
                state.device_by_id(late).await.unwrap().video_power_off,
                if fails {
                    VideoPowerOff::Retry(started)
                } else {
                    VideoPowerOff::Idle
                }
            );
            let requests = captured.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[2]["payload"]["device"], late);
            assert_eq!(
                requests[2]["payload"]["capability"]["instance"],
                "powerSwitch"
            );
            assert_eq!(requests[2]["payload"]["capability"]["value"], 0);
        }
    }

    #[test]
    fn only_strictly_newer_off_queries_settle_a_power_attempt() {
        let mut device = Device::new("H605C", "AA:BB:CC:DD:EE:FF:01:01");
        let started = Instant::now();
        let delta = Duration::from_millis(1);
        for pending in [
            VideoPowerOff::Sending(started),
            VideoPowerOff::Retry(started),
        ] {
            for requested in [started - delta, started, started + delta] {
                let expected = if requested > started {
                    VideoPowerOff::Idle
                } else {
                    pending
                };
                device.video_power_off = pending;
                device.set_lan_device_status_from_query(LanDeviceStatus::default(), requested);
                assert_eq!(device.video_power_off, expected);
                device.video_power_off = pending;
                let report = serde_json::from_value(serde_json::json!({
                    "sku":"H605C","device":device.id,
                    "capabilities":[{"type":"devices.capabilities.on_off","instance":"powerSwitch","state":{"value":0}}]
                })).unwrap();
                device.set_http_device_state_from_poll(report, requested);
                assert_eq!(device.video_power_off, expected);
            }
        }
    }

    #[test]
    fn sensor_drift_does_not_count_as_a_state_change_after_control() {
        use crate::platform_api::{DeviceCapabilityState, HttpDeviceState};
        let with = |mode: u32, air_quality: u32| {
            let mut device = Device::new("H7124", "AA:BB:CC:DD:EE:FF:00:11");
            device.set_http_device_state(HttpDeviceState {
                sku: device.sku.clone(),
                device: device.id.clone(),
                capabilities: vec![
                    DeviceCapabilityState {
                        kind: DeviceCapabilityKind::WorkMode,
                        instance: "workMode".to_string(),
                        state: serde_json::json!({"value": {"workMode": 1, "modeValue": mode}}),
                    },
                    DeviceCapabilityState {
                        kind: DeviceCapabilityKind::Property,
                        instance: "airQuality".to_string(),
                        state: serde_json::json!({"value": air_quality}),
                    },
                ],
            });
            platform_state_snapshot(&device)
        };

        assert_eq!(with(1, 10), with(1, 42), "a sensor reading moved");
        assert_ne!(with(1, 10), with(2, 10), "the controlled work mode changed");
    }

    #[tokio::test]
    async fn failed_platform_poll_records_attempt_without_refreshing_observation() {
        // This local server has no state route, so the real request fails with
        // HTTP 404 instead of reaching a vendor service.
        let (base_url, _) = crate::platform_api::test::capture_server();
        let state = Arc::new(State::new());
        state
            .set_platform_client(GoveeApiClient::new_for_test("test-key", base_url))
            .await;
        let info = http_device_info("failed-state-poll", "lightScene");
        let observed = chrono::Utc::now() - chrono::Duration::seconds(901);
        let snapshot = {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info.clone());
            device.set_http_device_state(crate::platform_api::HttpDeviceState {
                sku: info.sku.clone(),
                device: info.device.clone(),
                capabilities: vec![],
            });
            device.last_http_device_state_update = Some(observed);
            device.last_polled = Some(observed);
            device.clone()
        };
        let before = chrono::Utc::now();
        assert!(state.poll_platform_api(&snapshot).await.is_err());
        let after = state.device_by_id(&info.device).await.unwrap();
        // A failure keeps the last successful poll time and schedules a
        // short retry instead of waiting a full poll interval.
        assert_eq!(after.last_polled, Some(observed));
        assert_eq!(after.platform_poll_failures, 1);
        let retry = chrono::Duration::seconds(60);
        assert!(after
            .platform_poll_retry_at
            .is_some_and(|at| at >= before + retry && at <= chrono::Utc::now() + retry));
        assert_eq!(after.last_http_device_state_update, Some(observed));
        assert_eq!(after.http_device_state.unwrap().capabilities.len(), 0);
    }

    #[tokio::test]
    async fn successful_platform_poll_refreshes_observation_after_recording_attempt() {
        use axum::{routing::post, Json, Router};
        let info = http_device_info("successful-state-poll", "lightScene");
        let response = serde_json::json!({
            "requestId": "test", "code": 200, "msg": "success",
            "payload": {
                "sku": info.sku, "device": info.device,
                "capabilities": [{
                    "type": "devices.capabilities.on_off",
                    "instance": "powerSwitch", "state": {"value": 1}
                }]
            }
        });
        let app = Router::new().route(
            "/router/api/v1/device/state",
            post(move || async move { Json(response) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let state = Arc::new(State::new());
        state
            .set_platform_client(GoveeApiClient::new_for_test(
                "test-key",
                format!("http://{address}"),
            ))
            .await;
        let snapshot = {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info.clone());
            device.clone()
        };
        let before = chrono::Utc::now();
        let result = state.poll_platform_api(&snapshot).await;
        server.abort();
        assert!(result.unwrap());
        let after = state.device_by_id(&info.device).await.unwrap();
        assert!(after.last_polled.is_some_and(|last| last >= before));
        assert_eq!(after.platform_poll_failures, 0);
        assert_eq!(after.platform_poll_retry_at, None);
        assert!(after
            .last_http_device_state_update
            .is_some_and(|last| last >= before));
        assert!(after.compute_http_device_state().unwrap().on);
    }

    #[tokio::test]
    async fn skipped_platform_polls_do_not_record_attempts() {
        let (base_url, _) = crate::platform_api::test::capture_server();
        for reason in ["no-client", "no-metadata", "unsupported-type"] {
            let state = Arc::new(State::new());
            if reason != "no-client" {
                state
                    .set_platform_client(GoveeApiClient::new_for_test("test-key", base_url.clone()))
                    .await;
            }
            let info = http_device_info(reason, "lightScene");
            let snapshot = {
                let mut device = state.device_mut(&info.sku, &info.device).await;
                if reason != "no-metadata" {
                    device.set_http_device_info(info.clone());
                }
                if reason == "unsupported-type" {
                    device.http_device_info.as_mut().unwrap().device_type =
                        DeviceType::Other("test".to_string());
                }
                device.clone()
            };
            assert!(
                !state.poll_platform_api(&snapshot).await.unwrap(),
                "{reason}"
            );
            let after = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(after.last_polled, None, "{reason}");
            assert_eq!(after.platform_poll_retry_at, None, "{reason}");
            assert_eq!(after.last_http_device_state_update, None, "{reason}");
        }
    }

    fn test_scene_catalog_cache(
        platform_signature: Option<String>,
        scene_name: &str,
    ) -> SceneCatalogCache {
        SceneCatalogCache {
            platform_signature,
            categories: vec![SceneCatalogCategory {
                name: "All".to_string(),
                scenes: vec![SceneCatalogEntry {
                    name: scene_name.to_string(),
                    icon_urls: vec![],
                    hint: None,
                }],
            }],
        }
    }

    fn dynamic_scene_capability(instance: &str) -> DeviceCapability {
        DeviceCapability {
            kind: DeviceCapabilityKind::DynamicScene,
            instance: instance.to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        }
    }

    fn http_device_info(id: &str, instance: &str) -> HttpDeviceInfo {
        HttpDeviceInfo {
            sku: "H6001".to_string(),
            device: id.to_string(),
            device_name: "Test Light".to_string(),
            device_type: DeviceType::Light,
            capabilities: vec![dynamic_scene_capability(instance)],
        }
    }

    #[test]
    fn test_scene_catalog_entry_hint_serde_round_trip() {
        // hint: Some should serialize with "hint" field present
        let entry_with_hint = SceneCatalogEntry {
            name: "Karst Cave".to_string(),
            icon_urls: vec!["https://example.com/icon.png".to_string()],
            hint: Some("Calm green tones".to_string()),
        };
        let json = serde_json::to_string(&entry_with_hint).unwrap();
        assert!(json.contains("\"hint\":\"Calm green tones\""));
        let deserialized: SceneCatalogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.hint, Some("Calm green tones".to_string()));

        // hint: None should omit the "hint" field entirely (skip_serializing_if)
        let entry_no_hint = SceneCatalogEntry {
            name: "Sunset Glow".to_string(),
            icon_urls: vec![],
            hint: None,
        };
        let json = serde_json::to_string(&entry_no_hint).unwrap();
        assert!(!json.contains("hint"));
        // Deserializing JSON without "hint" field should produce None (serde default)
        let deserialized: SceneCatalogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.hint, None);
    }

    #[test]
    fn test_enrich_scene_names_uses_platform_spine_with_undoc_media() {
        // Platform is the authoritative controllable set; undoc supplies icons/hints.
        let mut media = HashMap::new();
        media.insert(
            "aurora".to_string(),
            (
                vec!["https://example.com/aurora.png".to_string()],
                Some("calm".to_string()),
            ),
        );
        // Undoc has a scene the platform does NOT list — it must be dropped.
        media.insert(
            "undoc only".to_string(),
            (vec!["https://example.com/x.png".to_string()], None),
        );

        // Platform lists "Aurora" (matches, case-insensitively via "AURORA") and
        // "Music: Energic" (platform-only, no undoc media).
        let names = vec!["AURORA".to_string(), "Music: Energic".to_string()];
        let scenes = enrich_scene_names(names, &media);

        // Exactly the platform set, in platform order. Undoc-only scene not present.
        assert_eq!(scenes.len(), 2);
        assert_eq!(scenes[0].name, "AURORA");
        assert_eq!(
            scenes[0].icon_urls,
            vec!["https://example.com/aurora.png".to_string()]
        );
        assert_eq!(scenes[0].hint.as_deref(), Some("calm"));

        // Platform-only scene survives (controllable) but carries no thumbnail.
        assert_eq!(scenes[1].name, "Music: Energic");
        assert!(scenes[1].icon_urls.is_empty());
        assert_eq!(scenes[1].hint, None);

        assert!(!scenes
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case("undoc only")));
    }

    #[test]
    fn test_scene_catalog_entry_hint_empty_string_convention() {
        // The convention: empty scenes_hint from API becomes None, non-empty becomes Some.
        // This tests the pattern used in fetch_scene_catalog.
        let empty_hint = "";
        let result: Option<String> = if empty_hint.is_empty() {
            None
        } else {
            Some(empty_hint.to_string())
        };
        assert_eq!(result, None);

        let non_empty_hint = "Gentle pulsing warmth";
        let result: Option<String> = if non_empty_hint.is_empty() {
            None
        } else {
            Some(non_empty_hint.to_string())
        };
        assert_eq!(result, Some("Gentle pulsing warmth".to_string()));
    }

    #[test]
    fn test_sort_and_dedup_scenes() {
        let scenes = vec![
            "Sunset".to_string(),
            "aurora".to_string(),
            "Blaze".to_string(),
            "aurora".to_string(),
            "Sunset".to_string(),
        ];
        let result = sort_and_dedup_scenes(scenes);
        assert_eq!(result, vec!["aurora", "Blaze", "Sunset"]);
    }

    #[test]
    fn test_sort_and_dedup_scenes_empty() {
        let result = sort_and_dedup_scenes(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_sort_and_dedup_scenes_case_insensitive_order() {
        // Verify case-insensitive sorting keeps correct order
        let scenes = vec!["Zelda".to_string(), "alpha".to_string(), "Beta".to_string()];
        let result = sort_and_dedup_scenes(scenes);
        assert_eq!(result, vec!["alpha", "Beta", "Zelda"]);
    }

    #[test]
    fn test_scene_catalog_category_serde_round_trip() {
        let category = SceneCatalogCategory {
            name: "Nature".to_string(),
            scenes: vec![
                SceneCatalogEntry {
                    name: "Forest".to_string(),
                    icon_urls: vec!["https://example.com/forest.png".to_string()],
                    hint: Some("Deep greens".to_string()),
                },
                SceneCatalogEntry {
                    name: "Ocean".to_string(),
                    icon_urls: vec![],
                    hint: None,
                },
            ],
        };
        let json = serde_json::to_string(&category).unwrap();
        let deserialized: SceneCatalogCategory = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "Nature");
        assert_eq!(deserialized.scenes.len(), 2);
        assert_eq!(deserialized.scenes[0].hint, Some("Deep greens".to_string()));
        assert_eq!(deserialized.scenes[1].hint, None);
    }

    #[tokio::test]
    async fn test_state_temperature_scale_default() {
        let state = State::new();
        let scale = state.get_temperature_scale().await;
        // Default should be Celsius
        assert!(matches!(scale, TemperatureScale::Celsius));
    }

    #[tokio::test]
    async fn test_state_temperature_scale_round_trip() {
        let state = State::new();
        state
            .set_temperature_scale(TemperatureScale::Fahrenheit)
            .await;
        let scale = state.get_temperature_scale().await;
        assert!(matches!(scale, TemperatureScale::Fahrenheit));
    }

    #[tokio::test]
    async fn test_state_hass_disco_prefix_default_empty() {
        let state = State::new();
        let prefix = state.get_hass_disco_prefix().await;
        assert_eq!(prefix, "");
    }

    #[tokio::test]
    async fn test_state_hass_disco_prefix_round_trip() {
        let state = State::new();
        state
            .set_hass_disco_prefix("homeassistant".to_string())
            .await;
        let prefix = state.get_hass_disco_prefix().await;
        assert_eq!(prefix, "homeassistant");
    }

    #[tokio::test]
    async fn test_state_device_mut_creates_device() {
        let state = State::new();
        {
            let _device = state.device_mut("H6001", "AA:BB:CC:DD:EE:FF").await;
        }
        let devices = state.devices().await;
        assert_eq!(devices.len(), 1);
    }

    #[tokio::test]
    async fn test_state_devices_empty_by_default() {
        let state = State::new();
        let devices = state.devices().await;
        assert!(devices.is_empty());
    }

    #[tokio::test]
    async fn local_device_updates_share_the_control_semaphore() {
        let state = State::new();
        let device = Device::new("H607C", "AA:BB:CC:DD:EE:FF");
        let first = state
            .acquire_device_update_permit(&device)
            .await
            .expect("first update permit");

        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                state.acquire_device_update_permit(&device)
            )
            .await
            .is_err(),
            "a second update for the same device must wait"
        );

        drop(first);
        let _second = tokio::time::timeout(
            Duration::from_secs(1),
            state.acquire_device_update_permit(&device),
        )
        .await
        .expect("the next update must proceed after release")
        .expect("second update permit");
    }

    #[tokio::test]
    async fn test_scene_catalog_reads_canonical_cache_for_stale_clone() {
        let state = State::new();
        let stale_clone = Device::new("H6001", "AA:BB:CC:DD:EE:FF");
        {
            let mut canonical = state.device_mut("H6001", "AA:BB:CC:DD:EE:FF").await;
            canonical.set_scene_catalog(test_scene_catalog_cache(None, "Aurora"));
        }

        let catalog = state
            .device_list_scenes_categorized(&stale_clone)
            .await
            .unwrap();

        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].scenes[0].name, "Aurora");
    }

    fn mixed_scene_catalog() -> SceneCatalogCache {
        SceneCatalogCache {
            platform_signature: None,
            categories: serde_json::from_value(serde_json::json!([
                {"name": "Nature", "scenes": [
                    {"name": "", "icon_urls": [], "hint": "not executable"},
                    {"name": "None", "icon_urls": ["https://example.com/scene.png"],
                     "hint": "scene metadata"}
                ]},
                {"name": "Empty", "scenes": [{"name": "", "icon_urls": []}]},
                {"name": "Exact names", "scenes": [
                    {"name": " AURORA ", "icon_urls": ["https://example.com/scene.png"],
                     "hint": "scene metadata"}
                ]},
                {"name": "Already empty", "scenes": []}
            ]))
            .unwrap(),
        }
    }

    fn assert_executable_scene_catalog(catalog: &[SceneCatalogCategory]) {
        assert_eq!(
            serde_json::to_value(catalog).unwrap(),
            serde_json::json!([
                {"name": "Nature", "scenes": [
                    {"name": "None", "icon_urls": ["https://example.com/scene.png"],
                     "hint": "scene metadata"}
                ]},
                {"name": "Exact names", "scenes": [
                    {"name": " AURORA ", "icon_urls": ["https://example.com/scene.png"],
                     "hint": "scene metadata"}
                ]}
            ]),
            "remove empty entries/categories without losing names, order, grouping or media"
        );
    }

    fn undoc_scene(name: &str, code: u16) -> crate::undoc_api::LightEffectScene {
        serde_json::from_value(serde_json::json!({
            "sceneId": 1, "sceneName": name, "analyticName": "fixture",
            "iconUrls": ["https://example.com/scene.png"],
            "sceneType": 0, "sceneCode": 0, "scenceCategoryId": 1,
            "popUpPrompt": 0, "scenesHint": "scene metadata", "rule": null,
            "voiceUrl": "", "createTime": 0,
            "lightEffects": [{
                "scenceParamId": 1, "scenceName": name, "scenceParam": "",
                "sceneCode": code, "specialEffect": [], "cmdVersion": null,
                "sceneType": 0, "diyEffectCode": [], "diyEffectStr": "",
                "rules": [], "speedInfo": null
            }]
        }))
        .unwrap()
    }

    async fn state_with_scene_fixture(fixture: &SceneCatalogFixture) -> (State, Device) {
        let state = State::new();
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };
        (state, device)
    }

    #[tokio::test]
    async fn regression_scene_catalog_cache_hit_filters_empty_names_and_keeps_metadata() {
        let state = State::new();
        let stale = Device::new("TEST-CATALOG", "cached-scene-fixture");
        state
            .device_mut(&stale.sku, &stale.id)
            .await
            .set_scene_catalog(mixed_scene_catalog());

        let catalog = state.device_list_scenes_categorized(&stale).await.unwrap();
        assert_executable_scene_catalog(&catalog);
        assert_eq!(
            state.device_list_scenes(&stale).await.unwrap(),
            vec![" AURORA ", "None"]
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_empty_only_cache_returns_no_categories_or_names() {
        let state = State::new();
        let device = Device::new("TEST-CATALOG", "empty-cache-fixture");
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(test_scene_catalog_cache(None, ""));

        assert!(state
            .device_list_scenes_categorized(&device)
            .await
            .unwrap()
            .is_empty());
        assert!(state.device_list_scenes(&device).await.unwrap().is_empty());
        assert!(
            state
                .device_by_id(&device.id)
                .await
                .unwrap()
                .scene_catalog_cache()
                .is_some(),
            "normalization must not invalidate an existing cache"
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_refresh_error_filters_cached_fallback() {
        let fixture = SceneCatalogFixture::new(&[], vec![]).await;
        fixture.fail_platform_refresh().await;
        let (state, device) = state_with_scene_fixture(&fixture).await;
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(mixed_scene_catalog());

        let catalog = state.device_list_scenes_categorized(&device).await.unwrap();
        assert_executable_scene_catalog(&catalog);
        let canonical = state.device_by_id(&device.id).await.unwrap();
        assert_eq!(
            canonical.scene_catalog_cache().unwrap().platform_signature,
            None,
            "a failed refresh must not adopt a successful-refresh signature"
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_undoc_filters_empty_and_keeps_grouping_and_media() {
        let mut undoc: Vec<_> = mixed_scene_catalog()
            .categories
            .into_iter()
            .enumerate()
            .map(|(index, category)| crate::undoc_api::LightEffectCategory {
                category_id: index as u32,
                category_name: category.name,
                scenes: category
                    .scenes
                    .into_iter()
                    .map(|scene| undoc_scene(&scene.name, 1))
                    .collect(),
            })
            .collect();
        undoc[0].scenes.push(undoc_scene("Zero code", 0));
        let fixture = SceneCatalogFixture::new(&[], undoc).await;
        let state = State::new();
        let device = Device::new(&fixture.info.sku, &fixture.info.device);

        let catalog = state.device_list_scenes_categorized(&device).await.unwrap();
        assert_executable_scene_catalog(&catalog);
        let canonical = state.device_by_id(&device.id).await.unwrap();
        assert_executable_scene_catalog(&canonical.scene_catalog_cache().unwrap().categories);
    }

    #[tokio::test]
    async fn regression_scene_catalog_platform_fetch_filters_empty_and_keeps_media() {
        let fixture = SceneCatalogFixture::new(
            &["", "AURORA", "None"],
            vec![crate::undoc_api::LightEffectCategory {
                category_id: 1,
                category_name: "Nature".to_string(),
                scenes: vec![undoc_scene("", 1), undoc_scene("aurora", 1)],
            }],
        )
        .await;
        let (state, device) = state_with_scene_fixture(&fixture).await;

        let catalog = state.device_list_scenes_categorized(&device).await.unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "All");
        let names: Vec<_> = catalog[0].scenes.iter().map(|s| s.name.as_str()).collect();
        // The undoc API also contributes a lowercase name via get_scene_caps;
        // preserve that existing exact-name deduplication behavior.
        assert_eq!(names, vec!["AURORA", "aurora", "None"]);
        for scene in &catalog[0].scenes[..2] {
            assert_eq!(scene.icon_urls, vec!["https://example.com/scene.png"]);
            assert_eq!(scene.hint.as_deref(), Some("scene metadata"));
        }
        assert!(catalog[0].scenes[2].icon_urls.is_empty());
        assert_eq!(catalog[0].scenes[2].hint, None);
        let canonical = state.device_by_id(&device.id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&canonical.scene_catalog_cache().unwrap().categories).unwrap(),
            serde_json::to_value(&catalog).unwrap(),
            "freshly stored catalogs must already be executable"
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_empty_platform_result_stays_uncached_and_recovers() {
        let fixture = SceneCatalogFixture::new(&[""], vec![]).await;
        let (state, device) = state_with_scene_fixture(&fixture).await;

        assert!(state
            .device_list_scenes_categorized(&device)
            .await
            .unwrap()
            .is_empty());
        assert!(state
            .device_by_id(&device.id)
            .await
            .unwrap()
            .scene_catalog_cache()
            .is_none());

        let mut info = fixture.info.clone();
        if let Some(crate::platform_api::DeviceParameters::Enum { options }) =
            &mut info.capabilities[0].parameters
        {
            options[0].name = "Aurora".to_string();
        }
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_http_device_info(info);
        assert_eq!(
            state.device_list_scenes(&device).await.unwrap(),
            vec!["Aurora"]
        );
    }

    #[tokio::test]
    async fn regression_scene_catalog_empty_refresh_preserves_cache_and_adopts_signature() {
        let fixture = SceneCatalogFixture::new(&[""], vec![]).await;
        let (state, device) = state_with_scene_fixture(&fixture).await;
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(mixed_scene_catalog());

        let catalog = state.device_list_scenes_categorized(&device).await.unwrap();
        assert_executable_scene_catalog(&catalog);
        let canonical = state.device_by_id(&device.id).await.unwrap();
        let cached = canonical.scene_catalog_cache().unwrap();
        assert_executable_scene_catalog(&cached.categories);
        assert_eq!(cached.platform_signature, scene_platform_signature(&device));
        assert!(!state.should_refresh_scene_catalog(&canonical, cached).await);
    }

    #[tokio::test]
    async fn scenes_without_their_diy_list_are_served_until_it_is_back() {
        use crate::platform_api::test::{refusal, scene_reply, ReplyServer, DIY_SCENES, SCENES};

        let server = ReplyServer::new().await;
        let fixture = SceneCatalogFixture::answered_by(&server).await;
        let (state, device) = state_with_scene_fixture(&fixture).await;
        server.reply(SCENES, scene_reply(&["Bonfire"]));
        server.reply(DIY_SCENES, refusal("devices not exist"));
        assert_eq!(
            state.device_list_scenes(&device).await.unwrap(),
            vec!["Bonfire"]
        );

        fixture.forget_scene_lists();
        server.reply(DIY_SCENES, scene_reply(&["Mine"]));
        assert_eq!(
            state.device_list_scenes(&device).await.unwrap(),
            vec!["Bonfire"],
            "no new request with every use"
        );
        let let_retry_time_pass = || async {
            let mut device = state.device_mut(&device.sku, &device.id).await;
            assert!(device.diy_scenes_retry_at > Some(Utc::now()));
            device.diy_scenes_retry_at = Some(Utc::now());
        };
        let_retry_time_pass().await;
        server.reply(SCENES, scene_reply(&[]));
        server.reply(DIY_SCENES, scene_reply(&[]));
        assert_eq!(
            state.device_list_scenes(&device).await.unwrap(),
            vec!["Bonfire"],
            "an empty answer keeps the scenes, but not for good"
        );

        fixture.forget_scene_lists();
        server.reply(SCENES, scene_reply(&["Bonfire"]));
        server.reply(DIY_SCENES, scene_reply(&["Mine"]));
        let_retry_time_pass().await;
        let complete = vec!["Bonfire", "Mine"];
        assert_eq!(
            state.device_list_scenes(&device).await.unwrap(),
            complete,
            "the list without DIY scenes must not stay until a restart"
        );

        // Changed metadata makes the bridge fetch the list again. Without its
        // DIY scenes the new one must not replace the complete one.
        fixture.forget_scene_lists();
        server.reply(DIY_SCENES, refusal("devices not exist"));
        let mut info = fixture.info.clone();
        info.capabilities.push(dynamic_scene_capability("snapshot"));
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_http_device_info(info);
        for _ in 0..2 {
            assert_eq!(state.device_list_scenes(&device).await.unwrap(), complete);
            let_retry_time_pass().await;
        }

        // The other scenes can fail as well by then. That attempt must not be
        // repeated with every use either.
        fixture.forget_scene_lists();
        server.reply(SCENES, scene_reply(&[]));
        assert_eq!(state.device_list_scenes(&device).await.unwrap(), complete);
        let_retry_time_pass().await;
    }

    #[tokio::test]
    async fn a_late_list_without_diy_scenes_does_not_replace_a_complete_one() {
        use crate::platform_api::test::{refusal, scene_reply, ReplyServer, DIY_SCENES, SCENES};

        let server = ReplyServer::new().await;
        let fixture = SceneCatalogFixture::answered_by(&server).await;
        let (state, device) = state_with_scene_fixture(&fixture).await;
        server.reply(SCENES, scene_reply(&["Bonfire"]));
        server.reply(DIY_SCENES, refusal("devices not exist"));

        let no_replies = server.gate.lock().await;
        let another_request = async {
            let complete = test_scene_catalog_cache(scene_platform_signature(&device), "Mine");
            state
                .device_mut(&device.sku, &device.id)
                .await
                .set_scene_catalog(complete);
            drop(no_replies);
        };
        let (late, ()) = tokio::join!(state.device_list_scenes(&device), another_request);

        assert_eq!(late.unwrap(), vec!["Mine"]);
        let device = state.device_by_id(&device.id).await.unwrap();
        assert_eq!(device.cached_scene_names(), vec!["Mine"]);
    }

    #[tokio::test]
    async fn a_retained_catalog_is_judged_by_the_scenes_it_holds() {
        let fixture = SceneCatalogFixture::new(&[], vec![]).await;
        let (state, device) = state_with_scene_fixture(&fixture).await;
        let store = |catalog: SceneCatalogCache, retry_at| {
            let (state, device) = (&state, &device);
            async move {
                let mut device = state.device_mut(&device.sku, &device.id).await;
                device.set_scene_catalog(catalog);
                device.diy_scenes_retry_at = retry_at;
            }
        };
        let without_diy = test_scene_catalog_cache(None, "Bonfire");
        store(without_diy, Some(Utc::now() + FIVE_MINUTES)).await;
        assert!(state.retainable_scene_catalog(&device).await.is_none());

        // Another request stores the complete list just after this one has read the
        // list without DIY scenes.
        let after_the_first_read = state.platform_client.lock().await;
        let another_request = async {
            let signature = scene_platform_signature(&device);
            store(test_scene_catalog_cache(signature, "Mine"), None).await;
            drop(after_the_first_read);
        };
        let (retained, ()) = tokio::join!(state.retainable_scene_catalog(&device), another_request);
        assert_eq!(retained.unwrap()[0].scenes[0].name, "Mine");
    }

    #[tokio::test]
    async fn regression_scene_catalog_empty_undoc_result_stays_uncached() {
        let fixture = SceneCatalogFixture::new(
            &[],
            vec![crate::undoc_api::LightEffectCategory {
                category_id: 1,
                category_name: "Empty".to_string(),
                scenes: vec![undoc_scene("", 1), undoc_scene("Zero code", 0)],
            }],
        )
        .await;
        let state = State::new();
        let device = Device::new(&fixture.info.sku, &fixture.info.device);
        drop(state.device_mut(&device.sku, &device.id).await);

        assert!(state
            .device_list_scenes_categorized(&device)
            .await
            .unwrap()
            .is_empty());
        assert!(state
            .device_by_id(&device.id)
            .await
            .unwrap()
            .scene_catalog_cache()
            .is_none());
    }

    #[tokio::test]
    async fn test_clear_scene_catalogs_drops_cached_catalog() {
        let state = State::new();
        {
            let mut canonical = state.device_mut("H6001", "AA:BB:CC:DD:EE:FF").await;
            canonical.set_scene_catalog(test_scene_catalog_cache(None, "Aurora"));
        }
        assert!(state
            .device_by_id("AA:BB:CC:DD:EE:FF")
            .await
            .unwrap()
            .scene_catalog_cache()
            .is_some());

        state.clear_scene_catalogs().await;

        assert!(state
            .device_by_id("AA:BB:CC:DD:EE:FF")
            .await
            .unwrap()
            .scene_catalog_cache()
            .is_none());
    }

    #[tokio::test]
    async fn test_scene_catalog_refreshes_when_platform_metadata_arrives() {
        let state = State::new();
        state
            .set_platform_client(GoveeApiClient::new("test-key"))
            .await;

        let mut device = Device::new("H6001", "AA:BB:CC:DD:EE:FF");
        device.http_device_info = Some(http_device_info(&device.id, "lightScene"));
        let stale_undoc_cache = test_scene_catalog_cache(None, "Fallback");

        assert!(
            state
                .should_refresh_scene_catalog(&device, &stale_undoc_cache)
                .await
        );

        let current_cache = SceneCatalogCache {
            platform_signature: scene_platform_signature(&device),
            ..stale_undoc_cache
        };

        assert!(
            !state
                .should_refresh_scene_catalog(&device, &current_cache)
                .await
        );
    }

    /// Drives `device_set_scene` end to end against the capture server and
    /// reads the sensitivity back off the wire.
    ///
    /// The two tests that lived here re-implemented the `match` inside
    /// `device_set_scene` in the test body, so they passed no matter what the
    /// production code did. A test that cannot fail is worse than no test.
    ///
    /// What it guards: the `Device` a control command holds is a clone taken by
    /// `resolve_device_for_control` *before* it acquires the per-device permit,
    /// so a slider write landing while the command queues is absent from it.
    #[tokio::test]
    async fn device_set_scene_sends_the_freshly_stored_sensitivity() {
        use crate::platform_api::test::{capture_server, live_path_guard, music_device};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();

        let info = music_device();
        let state: StateHandle = Arc::new(State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;

        {
            let mut d = state.device_mut(&info.sku, &info.device).await;
            d.set_http_device_info(info.clone());
        }
        let snapshot = state
            .device_by_id(&info.device)
            .await
            .expect("device is in the map");

        // The slider write lands AFTER the caller took its snapshot.
        {
            let mut d = state.device_mut(&info.sku, &info.device).await;
            d.set_music_sensitivity(42);
        }
        assert_eq!(
            snapshot.music_sensitivity(),
            crate::platform_api::DEFAULT_MUSIC_SENSITIVITY,
            "the snapshot must still hold the stale value"
        );

        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        state
            .device_set_scene(&snapshot, "Music: Rhythm")
            .await
            .expect("device_set_scene succeeds against the capture server");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one request");
        assert_eq!(
            sent[before]["payload"]["capability"]["value"]["sensitivity"], 42,
            "device_set_scene must re-read the preference, not trust its stale snapshot"
        );
    }

    #[tokio::test]
    async fn device_set_scene_uses_snapshot_sensitivity_if_device_left_state() {
        use crate::platform_api::test::{capture_server, live_path_guard, music_device};

        let _serialized = live_path_guard();
        let (base_url, captured) = capture_server();
        let info = music_device();
        let state: StateHandle = Arc::new(State::new());
        state
            .set_platform_client(crate::platform_api::GoveeApiClient::new_for_test(
                "test-key", base_url,
            ))
            .await;

        let mut snapshot = Device::new(&info.sku, &info.device);
        snapshot.set_http_device_info(info);
        snapshot.set_music_sensitivity(7);
        assert!(state.device_by_id(&snapshot.id).await.is_none());

        let before = captured.lock().unwrap_or_else(|e| e.into_inner()).len();
        state
            .device_set_scene(&snapshot, "Music: Rhythm")
            .await
            .expect("a detached snapshot still carries enough data for the request");

        let sent = captured.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), before + 1, "exactly one request");
        assert_eq!(
            sent[before]["payload"]["capability"]["value"]["sensitivity"], 7,
            "the fallback must use the caller's snapshot"
        );
    }
}
