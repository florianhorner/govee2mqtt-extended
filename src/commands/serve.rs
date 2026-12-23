use crate::lan_api::Client as LanClient;
use crate::platform_api::{
    DeviceListFailure, DeviceListFetch, DeviceType, GoveeApiClient, HttpDeviceInfo,
    DEVICE_LIST_SOFT_TTL, LEGACY_DEVICE_LIST_FETCHED_AT_MS,
};
use crate::service::device::Device;
use crate::service::hass::spawn_hass_integration;
use crate::service::http::run_http_server;
use crate::service::iot::start_iot_client;
use crate::service::state::StateHandle;
use crate::undoc_api::{govee_failure_reason, GoveeUndocumentedApi, LoginAccountResponse};
use crate::version_info::govee_version;
use anyhow::Context;
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::{sleep, Duration};

pub static POLL_INTERVAL: Lazy<chrono::Duration> = Lazy::new(|| chrono::Duration::seconds(900));

#[derive(clap::Parser, Debug)]
pub struct ServeCommand {
    /// The port on which the HTTP API will listen
    #[arg(long, default_value_t = 8056)]
    http_port: u16,
}

fn needs_state_poll(device: &Device, now: DateTime<Utc>) -> bool {
    let poll_interval = device.preferred_poll_interval();
    if device
        .last_polled
        .is_some_and(|last| now - last <= poll_interval)
    {
        return false;
    }
    if device
        .platform_poll_retry_at
        .is_some_and(|retry_at| now < retry_at)
    {
        return false;
    }

    // Appliance IoT updates may omit capabilities such as nightlightToggle.
    // Their arrival must not postpone the Platform poll that refreshes them.
    // Lights keep using their freshest state, so a LAN light without IoT
    // support is not sent to the Platform API while LAN reports are current.
    let platform_age = device.needs_platform_poll()
        && device.device_type() != DeviceType::Light
        && device.http_device_info.is_some();
    let last_observation = if platform_age {
        device.last_http_device_state_update
    } else {
        device.device_state().map(|state| state.updated)
    };
    last_observation.is_none_or(|last| now - last > poll_interval)
}

async fn poll_single_device(state: &StateHandle, device: &Device) -> anyhow::Result<()> {
    let now = Utc::now();

    if device.is_ble_only_device() == Some(true) {
        // We can't poll this device, we have no ble support
        return Ok(());
    }

    // Collect the device status via the LAN API, if possible.
    // This is partially redundant with the LAN discovery task,
    // but the timing of that is not as regular and predictable
    // because it employs exponential backoff.
    // Some Govee devices have bad firmware that will cause the
    // lights to flicker about a minute after polling, so it
    // is desirable to keep polling on a regular basis.
    // <https://github.com/wez/govee2mqtt/issues/250>
    if let Some(lan_device) = &device.lan_device {
        if let Some(client) = state.get_lan_client().await {
            let requested = std::time::Instant::now();
            if let Ok(status) = client.query_status_respecting_breaker(lan_device).await {
                state
                    .device_mut(&lan_device.sku, &lan_device.device)
                    .await
                    .set_lan_device_status_from_query(status, requested);
                state.notify_of_state_change(&lan_device.device).await.ok();
            }
        }
    }

    if !needs_state_poll(device, now) {
        return Ok(());
    }

    let needs_platform = device.needs_platform_poll();

    // Don't interrogate via HTTP if we can use the LAN.
    // If we have LAN and the device is stale, it is likely
    // offline and there is little sense in burning up request
    // quota to the platform API for it
    if device.lan_device.is_some() && !needs_platform {
        log::trace!("LAN-available device {device} needs a status update; it's likely offline.");
        return Ok(());
    }

    if !needs_platform && state.poll_iot_api(device).await? {
        return Ok(());
    }

    state.poll_platform_api(device).await?;

    Ok(())
}

async fn periodic_state_poll(state: StateHandle) -> anyhow::Result<()> {
    sleep(Duration::from_secs(20)).await;
    loop {
        for d in state.devices().await {
            if let Err(err) = poll_single_device(&state, &d).await {
                log::error!("while polling {d}: {err:#}");
            }
        }

        sleep(Duration::from_secs(30)).await;
    }
}

async fn enumerate_devices_via_platform_api(
    state: StateHandle,
    client: Option<GoveeApiClient>,
) -> anyhow::Result<()> {
    let client = match client {
        Some(client) => client,
        None => match state.get_platform_client().await {
            Some(client) => client,
            None => return Ok(()),
        },
    };

    log::info!("Querying platform API for device list");
    let list = client.get_device_list().await?;
    if list.saved_fallback {
        log::warn!(
            "Running on the saved device list: Govee's API gave no usable list. Devices \
             keep their names, IDs and controls; the list is fetched again every 10 minutes."
        );
    } else if list.skipped_rows > 0 {
        log::warn!(
            "Running without {} devices Govee listed in a form this version cannot read.",
            list.skipped_rows
        );
    }
    record_device_list(&state, list).await;
    Ok(())
}

async fn record_device_list(state: &StateHandle, list: DeviceListFetch) {
    update_platform_devices(
        state,
        list.devices,
        list.fetched_at_ms,
        |device_id| {
            let state = state.clone();
            async move {
                match state.get_hass_client().await {
                    Some(hass) => hass.has_pending_removal(&device_id).await,
                    None => false,
                }
            }
        },
        |device_id| {
            let state = state.clone();
            async move { state.notify_of_state_change(&device_id).await }
        },
    )
    .await;
    // A device whose entry in this list could not be read keeps the description
    // it has. After a restart it has none, so an earlier list's stands in. Its
    // age is unknown here, so discovery removes no control because of it.
    for info in list.unreadable {
        let mut device = state.device_mut(&info.sku, &info.device).await;
        if device.http_device_info.is_none() {
            device.set_http_device_info(info);
            device.http_device_list_fetched_at_ms = Some(LEGACY_DEVICE_LIST_FETCHED_AT_MS);
        }
    }
}

async fn update_platform_devices<P, PFut, F, Fut>(
    state: &StateHandle,
    devices: Vec<HttpDeviceInfo>,
    fetched_at_ms: u64,
    mut has_pending_removal: P,
    mut notify: F,
) where
    P: FnMut(String) -> PFut,
    PFut: std::future::Future<Output = bool>,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    // Older than the refresh interval, a list can only be a saved one. A new
    // one that looks older than the last means that the clock was set back.
    let is_saved = (Utc::now().timestamp_millis() as u64)
        >= fetched_at_ms.saturating_add(DEVICE_LIST_SOFT_TTL.as_millis() as u64);
    let mut changed = Vec::with_capacity(devices.len());
    for mut info in devices {
        let device_id = info.device.clone();
        let (unchanged, new_fetch) = {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            // A failed request is answered with a saved list, which can be
            // older than the one this device was last described by.
            if is_saved
                && device
                    .http_device_list_fetched_at_ms
                    .is_some_and(|current| current > fetched_at_ms)
            {
                continue;
            }
            // The running bridge can know a control no saved list has, for
            // example after Purge Caches.
            if let Some(current) = &device.http_device_info {
                info.stand_in_from(current);
            }
            let previous = device
                .http_device_info
                .as_ref()
                .and_then(|old| serde_json::to_value(old).ok());
            let unchanged = previous.is_some() && previous == serde_json::to_value(&info).ok();
            let new_fetch = device.http_device_list_fetched_at_ms != Some(fetched_at_ms);
            device.set_http_device_info(info);
            device.http_device_list_fetched_at_ms = Some(fetched_at_ms);
            (unchanged, new_fetch)
        };
        // An unchanged list from a new fetch is the second list that can
        // confirm a pending removal, so it refreshes discovery as well.
        if !unchanged || (new_fetch && has_pending_removal(device_id.clone()).await) {
            changed.push(device_id);
        }
    }
    for device_id in changed {
        // Capability metadata may change without a new state packet. Refresh
        // discovery for each changed device independently so one device or
        // broker failure cannot keep the remaining devices on old metadata.
        if let Err(error) = notify(device_id.clone()).await {
            log::error!("Unable to refresh discovery for device {device_id}: {error:#}");
        }
    }
}

/// Read the Govee account's device and room list into the device table.
/// Returns the sign-in it used, which the IoT connection needs.
async fn enumerate_devices_via_undo_api(
    state: &StateHandle,
    client: &GoveeUndocumentedApi,
) -> anyhow::Result<LoginAccountResponse> {
    log::info!("Querying undocumented API for device + room list");
    let acct = client.login_account_cached().await?;
    let info = client.get_device_list(&acct.token).await?;
    let mut group_by_id = HashMap::new();
    for group in info.groups {
        group_by_id.insert(group.group_id, group.group_name);
    }
    for entry in info.devices {
        let mut device = state.device_mut(&entry.sku, &entry.device).await;
        let room_name = group_by_id.get(&entry.group_id).map(|name| name.as_str());
        device.set_undoc_device_info(entry, room_name);
    }
    Ok(acct)
}

/// How far one pass over the Govee account got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccountPass {
    /// No device and room list: the sign-in or the list request failed.
    ListFailed,
    /// The list is in, but the IoT connection could not be started.
    IotFailed,
    /// The list is in and the IoT connection is running.
    Ready,
}

/// One pass over the Govee account: its device and room list, then the IoT
/// connection if none is running. The same pass serves startup and the
/// periodic retry, and it never stops the bridge: the account adds rooms,
/// Tap-to-Run and account-only devices to what LAN and the Platform API
/// already provide.
///
/// The list and the connection are separate results, so a connection that
/// cannot be started does not discard a good list. `start_iot` is called at
/// most once, and only while no connection is running.
///
/// A later pass repeats what can recover: an outage, or an IoT connection
/// that did not start. A sign-in Govee refused for good is not repeated:
/// the pass then sends nothing and leaves the devices as they are.
async fn account_pass<S, Fut>(
    state: &StateHandle,
    client: &GoveeUndocumentedApi,
    background: bool,
    start_iot: S,
) -> AccountPass
where
    S: FnOnce(LoginAccountResponse) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    if sign_in_is_refused(client, background) {
        return AccountPass::ListFailed;
    }
    let acct = match enumerate_devices_via_undo_api(state, client).await {
        Ok(acct) => acct,
        Err(err) => {
            if !sign_in_is_refused(client, background) {
                log::warn!(
                    "{}",
                    govee_failure_message(&govee_failure_reason(&err), background)
                );
            }
            log::debug!("Govee account pass failed: {err:#}");
            return AccountPass::ListFailed;
        }
    };
    if state.get_iot_client().await.is_some() {
        return AccountPass::Ready;
    }
    match start_iot(acct).await {
        Ok(()) => AccountPass::Ready,
        Err(err) => {
            log::warn!("{IOT_FAILURE_MESSAGE}");
            log::debug!("Starting the IoT connection failed: {err:#}");
            AccountPass::IotFailed
        }
    }
}

/// Whether Govee has refused the account sign-in for good. The first call
/// that finds it so logs what the user must do; later calls log nothing.
fn sign_in_is_refused(client: &GoveeUndocumentedApi, background: bool) -> bool {
    if client.sign_in_refusal().is_none() {
        return false;
    }
    if let Some(reason) = client.take_refusal_notice() {
        log::warn!("{}", sign_in_refusal_message(&reason, background));
    }
    true
}

/// Whether a pass changed what Home Assistant should be told. A pass that
/// started the IoT connection counts even when the one before it was also
/// `Ready`: the connection had ended in between, and a device that waits
/// for it may have been left out of a registration meanwhile.
fn recovery_is_due(last: AccountPass, pass: AccountPass, had_iot: bool) -> bool {
    match pass {
        AccountPass::ListFailed => false,
        AccountPass::IotFailed => pass != last,
        AccountPass::Ready => pass != last || !had_iot,
    }
}

/// Send Home Assistant what a recovered account changes: rooms, devices
/// that were waiting for the IoT connection, and Tap-to-Run scenes. Nothing
/// else would send it until some device happened to report a change.
pub(crate) async fn announce_account_recovery(state: &StateHandle) {
    for device in state.devices().await {
        if device.undoc_device_info.is_none() {
            continue;
        }
        if let Err(err) = state.notify_of_state_change(&device.id).await {
            log::error!("Unable to refresh discovery for device {device}: {err:#}");
        }
    }
    if let Some(hass) = state.get_hass_client().await {
        if let Err(err) = hass.refresh_account_entities(state).await {
            log::error!("Unable to refresh the Tap-to-Run scenes: {err:#}");
        }
    }
}

const IOT_FAILURE_MESSAGE: &str = "\
    The bridge is running, but the connection for Govee account devices (IoT) could\n\
    not be started. Devices that work over LAN or the Platform API are not affected.\n\
    Devices known only from the Govee account, and Tap-to-Run, wait for it. It is\n\
    tried again in 10 minutes. Debug logging (RUST_LOG=govee=debug) shows the cause.";

fn govee_failure_message(reason: &str, background: bool) -> String {
    let retry = if background {
        "Still no Govee account data"
    } else {
        "The bridge is running without Govee account data"
    };
    format!(
        "{retry}: {reason}\n\
         Devices that work over LAN or the Platform API keep their names, IDs and\n\
         controls. Rooms, Tap-to-Run and devices known only from the Govee account are\n\
         unavailable until that data can be read. It is retried every 10 minutes, and a\n\
         retry never requests a 2FA email. Keep your credentials and the cache as\n\
         they are; nothing in Home Assistant is removed or renamed."
    )
}

/// The message for a sign-in Govee refused for good. It is logged once.
fn sign_in_refusal_message(reason: &str, background: bool) -> String {
    let lead = if background {
        "The bridge has stopped retrying the Govee account sign-in"
    } else {
        "The bridge is running without Govee account data"
    };
    format!(
        "{lead}: {reason}\n\
         Devices that work over LAN or the Platform API keep their names, IDs and\n\
         controls. Rooms, Tap-to-Run and devices known only from the Govee account\n\
         that the bridge has not loaded yet stay unavailable.\n\
         Govee refused this sign-in, and sending it again cannot succeed, so the\n\
         bridge does not try it again until it is restarted. Make the change named\n\
         above, then restart the bridge. Keep the cache as it is; nothing in Home\n\
         Assistant is removed or renamed."
    )
}

/// The message for the one stop that remains: the Platform API is
/// configured, and there is neither a usable device list nor a saved one.
fn platform_stop_message(failure: DeviceListFailure) -> String {
    let (what, next) = match failure {
        DeviceListFailure::KeyRejected(status) => (
            format!("Govee rejected the configured API key (HTTP {status})"),
            "Check the API key in the configuration, then start the bridge again.",
        ),
        DeviceListFailure::Unreadable => (
            "Govee answered, but none of its device list could be read by this version".to_string(),
            "Waiting will not fix this. Please report it with the bridge version and your\n\
             device models; no IDs, keys or account details are needed.",
        ),
        DeviceListFailure::Unavailable => (
            "Govee's API did not return your device list".to_string(),
            "This is usually temporary. Start the bridge again later. The Docker setup from\n\
             the guide restarts it by itself; the add-on does so only while its watchdog is\n\
             switched on.",
        ),
        DeviceListFailure::FailedMomentsAgo => (
            "requesting your device list from Govee failed less than a minute ago".to_string(),
            "The message of that earlier stop names the cause. Govee is asked again when the\n\
             bridge starts a minute or more after it.",
        ),
    };
    format!(
        "The bridge has stopped: {what}, and no saved device list is available.\n\
         Starting without the list would give your devices new, less descriptive entity\n\
         IDs in Home Assistant, which can break automations and dashboards.\n\
         {next}\n\
         Keep your credentials and the cache as they are, and do not delete devices in\n\
         Home Assistant: nothing there has been removed."
    )
}

impl ServeCommand {
    pub async fn run(&self, args: &crate::Args) -> anyhow::Result<()> {
        log::info!("Starting service. version {}", govee_version());
        let state = Arc::new(crate::service::state::State::new());

        // First, use the HTTP APIs to determine the list of devices and
        // their names.

        if let Ok(client) = args.api_args.api_client() {
            if let Err(err) =
                enumerate_devices_via_platform_api(state.clone(), Some(client.clone())).await
            {
                log::debug!("Initial platform API discovery failed: {err:#}");
                anyhow::bail!("{}", platform_stop_message(DeviceListFailure::of(&err)));
            }

            // only record the client after we've completed the
            // initial platform disco attempt
            state.set_platform_client(client).await;

            // spawn periodic discovery task
            let state = state.clone();
            tokio::spawn(async move {
                loop {
                    sleep(Duration::from_secs(600)).await;
                    if let Err(err) = enumerate_devices_via_platform_api(state.clone(), None).await
                    {
                        log::error!("Error during periodic platform API discovery: {err:#}");
                    }
                }
            });
        }
        if let Ok(client) = args.undoc_args.api_client() {
            // The account is optional: when it cannot be used, the bridge
            // starts with what LAN and the Platform API provide.
            let first = account_pass(&state, &client, false, |acct| {
                start_iot_client(&args.undoc_args, state.clone(), Some(acct))
            })
            .await;

            // Only the sign-in above may ask Govee to email a 2FA code, and
            // only it uses a configured code. The client kept for retries
            // and for lookups while serving does neither. It also remembers
            // a sign-in Govee refused for good, above or later, and then
            // signs in no more: the retry is for outages.
            let client = client.with_code(None).without_verification_requests();
            state.set_undoc_client(client.clone()).await;

            // spawn periodic discovery task
            let state = state.clone();
            let args = args.undoc_args.clone();
            tokio::spawn(async move {
                let mut last = first;
                loop {
                    sleep(Duration::from_secs(600)).await;
                    let had_iot = state.get_iot_client().await.is_some();
                    let pass = account_pass(&state, &client, true, |acct| {
                        start_iot_client(&args, state.clone(), Some(acct))
                    })
                    .await;
                    if recovery_is_due(last, pass, had_iot) {
                        announce_account_recovery(&state).await;
                    }
                    last = pass;
                }
            });
        }

        // Now start LAN discovery

        let options = args.lan_disco_args.to_disco_options()?;
        if !options.is_empty() {
            log::info!("Starting LAN discovery");
            let state = state.clone();
            let (client, mut scan) = LanClient::new(options).await?;

            state.set_lan_client(client.clone()).await;

            tokio::spawn(async move {
                while let Some(lan_device) = scan.recv().await {
                    log::trace!("LAN disco: {lan_device:?}");
                    state
                        .device_mut(&lan_device.sku, &lan_device.device)
                        .await
                        .set_lan_device(lan_device.clone());

                    let state = state.clone();
                    let client = client.clone();
                    tokio::spawn(async move {
                        let requested = std::time::Instant::now();
                        if let Ok(status) =
                            client.query_status_respecting_breaker(&lan_device).await
                        {
                            state
                                .device_mut(&lan_device.sku, &lan_device.device)
                                .await
                                .set_lan_device_status_from_query(status, requested);

                            log::trace!("LAN disco: update and notify {}", lan_device.device);
                            state.notify_of_state_change(&lan_device.device).await.ok();
                        }
                    });
                }
            });

            // A query_status retry cycle is ~2.45s with default policy;
            // we show a warning for devices that didn't respond in the
            // section below, so in the interest of reducing false
            // positives we wait a few cycles' worth to provide
            // high-signal warnings.
            log::info!("Waiting 10 seconds for LAN API discovery");
            sleep(Duration::from_secs(10)).await;
        }

        log::info!("Devices returned from Govee's APIs");
        for device in state.devices().await {
            log::info!("{device}");
            if let Some(lan) = &device.lan_device {
                log::info!("  LAN API: ip={:?}", lan.ip);
            }
            if let Some(http_info) = &device.http_device_info {
                let kind = &http_info.device_type;
                let rgb = http_info.supports_rgb();
                let bright = http_info.supports_brightness();
                let color_temp = http_info.get_color_temperature_range();
                let segment_rgb = http_info.supports_segmented_rgb();
                log::info!(
                    "  Platform API: {kind}. supports_rgb={rgb} supports_brightness={bright}"
                );
                log::info!("                color_temp={color_temp:?} segment_rgb={segment_rgb:?}");
                log::trace!("{http_info:#?}");
            }
            if let Some(undoc) = &device.undoc_device_info {
                let room = &undoc.room_name;
                let supports_iot = undoc.entry.device_ext.device_settings.topic.is_some();
                let ble_only = undoc.entry.device_ext.device_settings.wifi_name.is_none();
                log::info!(
                    "  Undoc: room={room:?} supports_iot={supports_iot} ble_only={ble_only}"
                );
                log::trace!("{undoc:#?}");
            }
            if let Some(quirk) = device.resolve_quirk() {
                log::info!("  {quirk:?}");

                // Sanity check for LAN devices: if we don't see an API for it,
                // it may indicate a networking issue
                if quirk.lan_api_capable && device.lan_device.is_none() {
                    log::warn!(
                        "  This device should be available via the LAN API, \
                        but didn't respond to probing yet. Possible causes:"
                    );
                    log::warn!("  1) LAN API needs to be enabled in the Govee Home App.");
                    log::warn!("  2) The device is offline.");
                    log::warn!("  3) A network configuration issue is preventing communication.");
                    log::warn!(
                        "  4) The device needs a firmware update before it can enable LAN API."
                    );
                    log::warn!(
                        "  5) The hardware version of the device is too old to enable the LAN API."
                    );
                }
            } else if device.http_device_info.is_none() {
                log::warn!("  Unknown device type. Cannot map to Home Assistant.");
                if state.get_platform_client().await.is_none() {
                    log::warn!(
                        "  Recommendation: configure your Govee API Key so that \
                                  metadata can be fetched from Govee"
                    );
                }
            }

            log::info!("");
        }

        // Start periodic status polling
        {
            let state = state.clone();
            tokio::spawn(async move {
                if let Err(err) = periodic_state_poll(state).await {
                    log::error!("periodic_state_poll: {err:#}");
                }
            });
        }

        // start advertising on local mqtt
        spawn_hass_integration(state.clone(), &args.hass_args).await?;

        run_http_server(state.clone(), self.http_port)
            .await
            .with_context(|| format!("Starting HTTP service on port {}", self.http_port))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn time() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn purifier() -> Device {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let info: crate::platform_api::HttpDeviceInfo =
            serde_json::from_value(fixture["data"][0].clone()).unwrap();
        let mut device = Device::new(&info.sku, &info.device);
        device.set_http_device_info(info);
        device.set_iot_device_status(crate::lan_api::DeviceStatus::default());
        device.last_iot_device_status_update = Some(time());
        assert!(device.needs_platform_poll());
        device
    }

    #[tokio::test]
    async fn one_failed_discovery_refresh_cannot_block_other_devices_metadata() {
        let info = purifier().http_device_info.unwrap();
        let mut first = info.clone();
        first.device = "first-metadata-fixture".to_string();
        let mut second = info;
        second.device = "second-metadata-fixture".to_string();
        let state = Arc::new(crate::service::state::State::new());
        let notified = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        update_platform_devices(&state, vec![first, second], 1, no_pending, |id| {
            let state = state.clone();
            let notified = notified.clone();
            async move {
                // Both metadata records must be stored before any discovery
                // callback is allowed to fail or wait on external I/O.
                for expected in ["first-metadata-fixture", "second-metadata-fixture"] {
                    assert!(state
                        .device_by_id(expected)
                        .await
                        .unwrap()
                        .http_device_info
                        .is_some());
                }
                notified.lock().await.push(id.clone());
                anyhow::ensure!(id != "first-metadata-fixture", "synthetic refresh failure");
                Ok(())
            }
        })
        .await;
        assert_eq!(
            *notified.lock().await,
            ["first-metadata-fixture", "second-metadata-fixture"]
        );
    }

    async fn no_pending(_: String) -> bool {
        false
    }

    /// The account's device list with its first device given the id and
    /// model of a device the Platform API also lists.
    fn account_list_naming(info: &HttpDeviceInfo) -> String {
        let mut list: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/undoc-device-list.json")).unwrap();
        list["devices"][0]["device"] = info.device.clone().into();
        list["devices"][0]["sku"] = info.sku.clone().into();
        list["devices"][0]["groupId"] = 1001.into();
        assert_eq!(list["groups"][0]["groupId"], 1001);
        assert_eq!(list["groups"][0]["groupName"], "Bedroom");
        list.to_string()
    }

    /// The account's own device list, asked for with email and password, has
    /// an entry this version cannot read. The first pass at startup goes on
    /// without the account, the devices from the Platform API stay, and the
    /// rooms arrive once the list can be read again.
    #[tokio::test]
    async fn an_odd_entry_in_the_account_list_does_not_stop_the_start() {
        use crate::undoc_api::test::{
            account_cache_guard, account_service, sign_in_ok, AccountReplies,
        };

        let _guard = account_cache_guard().await;
        let (info, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let good = account_list_naming(&info);
        for odd in [
            serde_json::json!({"sku": "GeneralGroup", "device": "room"}),
            serde_json::json!({"sku": null}),
            serde_json::json!("not a device"),
        ] {
            crate::cache::invalidate_key("undoc-api", "account-info").ok();
            let state: StateHandle = Arc::new(crate::service::state::State::new());
            update_platform_devices(&state, vec![info.clone()], 1, no_pending, |_| async {
                Ok(())
            })
            .await;
            let mut list: serde_json::Value = serde_json::from_str(&good).unwrap();
            list["devices"].as_array_mut().unwrap().push(odd.clone());
            let (base, replies, _requested) = account_service(AccountReplies {
                login: (200, sign_in_ok()),
                devices: (200, list.to_string()),
            });
            let client = GoveeUndocumentedApi::new(
                format!("{}@example.com", uuid::Uuid::new_v4().simple()),
                uuid::Uuid::new_v4().to_string(),
            )
            .with_api_base_for_test(base);

            let pass = account_pass(&state, &client, false, |_| async {
                panic!("no IoT connection without the account's list")
            })
            .await;
            assert_eq!(pass, AccountPass::ListFailed, "{odd}");
            assert_eq!(client.sign_in_refusal(), None, "the pass is repeated");
            let device = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(device.name(), "Fixture neighbour");
            assert!(device.is_controllable());
            assert!(device.room_name().is_none());
            assert_eq!(state.devices().await.len(), 1);

            replies.lock().unwrap().devices = (200, good.clone());
            let pass = account_pass(&state, &client, true, |_| async { Ok(()) }).await;
            assert_eq!(pass, AccountPass::Ready);
            let device = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(device.room_name(), Some("Bedroom"));
        }
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// Issue 62 end to end, against loopback fixtures only: a sign-in that
    /// fails in an outage neither stops the bridge nor touches the devices
    /// it has; every retry asks Govee again; and when the account answers
    /// the room arrives and the IoT connection is started once, by the same
    /// step startup uses, with a failed first start retried and no second
    /// connection beside a running one.
    #[tokio::test]
    async fn an_outage_keeps_devices_and_recovers_without_a_restart() {
        use crate::undoc_api::test::{
            account_cache_guard, account_service, sign_in_ok, AccountReplies,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = account_cache_guard().await;
        let (info, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        update_platform_devices(&state, vec![info.clone()], 1, no_pending, |_| async {
            Ok(())
        })
        .await;

        let (base, replies, requested) = account_service(AccountReplies {
            login: (503, "{}".to_string()),
            devices: (200, account_list_naming(&info)),
        });
        let client = GoveeUndocumentedApi::new(
            format!("{}@example.com", uuid::Uuid::new_v4().simple()),
            uuid::Uuid::new_v4().to_string(),
        )
        .with_api_base_for_test(base)
        .with_code(None)
        .without_verification_requests();

        let starts = Arc::new(AtomicUsize::new(0));
        let failing_start = |starts: Arc<AtomicUsize>| {
            move |_acct: LoginAccountResponse| async move {
                starts.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("synthetic IoT transport failure")
            }
        };
        let working_start = |starts: Arc<AtomicUsize>, state: StateHandle| {
            move |acct: LoginAccountResponse| async move {
                starts.fetch_add(1, Ordering::SeqCst);
                crate::service::iot::install_iot_session(
                    state,
                    mosquitto_rs::Client::with_auto_id()?,
                    acct,
                )
                .await
            }
        };

        // Govee's account service is failing, twice.
        for _ in 0..2 {
            let pass = account_pass(&state, &client, true, failing_start(starts.clone())).await;
            assert_eq!(pass, AccountPass::ListFailed);
        }
        assert_eq!(
            starts.load(Ordering::SeqCst),
            0,
            "no IoT start without a sign-in"
        );
        let paths = requested.lock().unwrap().clone();
        assert_eq!(paths.len(), 2, "every pass asks Govee again: {paths:?}");
        assert!(
            paths.iter().all(|path| path.ends_with("/v2/login")),
            "{paths:?}"
        );
        assert_eq!(client.sign_in_refusal(), None, "an outage is no refusal");
        let device = state.device_by_id(&info.device).await.unwrap();
        assert_eq!(device.name(), "Fixture neighbour", "the name stays");
        assert!(device.http_device_info.is_some());
        assert!(device.room_name().is_none());
        assert!(device.is_controllable());
        assert_eq!(state.devices().await.len(), 1, "no device is dropped");

        // The account answers again, but the first IoT start fails: the
        // list is kept, and the bridge goes on.
        replies.lock().unwrap().login = (200, sign_in_ok());
        let pass = account_pass(&state, &client, true, failing_start(starts.clone())).await;
        assert_eq!(pass, AccountPass::IotFailed);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let device = state.device_by_id(&info.device).await.unwrap();
        assert_eq!(device.room_name(), Some("Bedroom"), "the room has arrived");
        assert_eq!(device.name(), "Fixture neighbour");
        assert!(state.get_iot_client().await.is_none());

        // The next pass starts it; later passes leave the running one alone.
        let pass = account_pass(
            &state,
            &client,
            true,
            working_start(starts.clone(), state.clone()),
        )
        .await;
        assert_eq!(pass, AccountPass::Ready);
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        let session = state.get_iot_client().await.unwrap().session();
        for _ in 0..2 {
            let pass = account_pass(
                &state,
                &client,
                true,
                working_start(starts.clone(), state.clone()),
            )
            .await;
            assert_eq!(pass, AccountPass::Ready);
        }
        assert_eq!(
            starts.load(Ordering::SeqCst),
            2,
            "no second start beside a running connection"
        );
        assert_eq!(state.get_iot_client().await.unwrap().session(), session);
        assert_eq!(
            requested
                .lock()
                .unwrap()
                .iter()
                .filter(|path| path.ends_with("/verification"))
                .count(),
            0
        );
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
    }

    /// Each way Govee refuses a sign-in for good, as `serve` meets it: at
    /// startup, then on the client kept for retries. The bridge keeps its
    /// devices, and after the refused sign-in nothing more reaches the
    /// account service: not from the periodic pass, not from a Tap-to-Run
    /// lookup, and not once Govee would accept the sign-in. A restart signs
    /// in again.
    #[tokio::test]
    async fn no_sign_in_reaches_govee_after_a_refusal() {
        use crate::undoc_api::test::{
            account_cache_guard, account_service, sign_in_ok, sign_in_requests, AccountReplies,
            SIGN_IN_NEEDS_2FA,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = account_cache_guard().await;
        let (info, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        // The answer, the configured 2FA code, and the emails the sign-in
        // at startup asks Govee for.
        for (refusal, code, emails) in [
            (r#"{"status":400,"message":"fixture"}"#, None, 0),
            (SIGN_IN_NEEDS_2FA, None, 1),
            (r#"{"status":455,"message":"fixture"}"#, Some("123456"), 0),
        ] {
            crate::cache::invalidate_key("undoc-api", "account-info").ok();
            crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").ok();
            let state: StateHandle = Arc::new(crate::service::state::State::new());
            update_platform_devices(&state, vec![info.clone()], 1, no_pending, |_| async {
                Ok(())
            })
            .await;
            let (base, replies, requested) = account_service(AccountReplies {
                login: (200, refusal.to_string()),
                devices: (200, account_list_naming(&info)),
            });
            let email = format!("{}@example.com", uuid::Uuid::new_v4().simple());
            let starts = Arc::new(AtomicUsize::new(0));
            let failing_start = |starts: Arc<AtomicUsize>| {
                move |_acct: LoginAccountResponse| async move {
                    starts.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("synthetic IoT transport failure")
                }
            };

            let password = uuid::Uuid::new_v4().to_string();

            // Startup, in the order `serve` uses.
            let startup = GoveeUndocumentedApi::new(email.clone(), password.clone())
                .with_api_base_for_test(base.clone())
                .with_code(code.map(str::to_string));
            let first = account_pass(&state, &startup, false, failing_start(starts.clone())).await;
            assert_eq!(first, AccountPass::ListFailed, "{refusal}");
            let client = startup.with_code(None).without_verification_requests();
            state.set_undoc_client(client.clone()).await;
            let after_startup = requested.lock().unwrap().clone();
            assert_eq!(sign_in_requests(&requested), 1, "{after_startup:?}");
            assert_eq!(after_startup.len(), 1 + emails, "{after_startup:?}");
            assert!(client.sign_in_refusal().is_some(), "{refusal}");
            assert_eq!(
                client.take_refusal_notice(),
                None,
                "{refusal}: the pass at startup has told the user"
            );

            // Govee still refuses: three periodic passes and a Tap-to-Run
            // lookup send nothing.
            for _ in 0..3 {
                let pass = account_pass(&state, &client, true, failing_start(starts.clone())).await;
                assert_eq!(pass, AccountPass::ListFailed);
            }
            let lookup = state
                .get_undoc_client()
                .await
                .unwrap()
                .parse_one_clicks()
                .await
                .err()
                .expect("the lookup has no sign-in to use");
            assert!(
                format!("{lookup:#}").contains("not sent again until the bridge is restarted"),
                "{lookup:#}"
            );
            assert!(
                crate::cache::CACHE
                    .load()
                    .topic("undoc-api")
                    .unwrap()
                    .get("one-click-shortcuts")
                    .unwrap()
                    .is_none(),
                "the lookup leaves no failure behind for the next start"
            );

            // Govee would accept the sign-in by now, and the short record
            // of a failed request has run out: still nothing is sent.
            replies.lock().unwrap().login = (200, sign_in_ok());
            crate::cache::invalidate_key("undoc-api", "account-info").ok();
            for _ in 0..3 {
                let pass = account_pass(&state, &client, true, failing_start(starts.clone())).await;
                assert_eq!(pass, AccountPass::ListFailed);
            }
            assert!(state
                .get_undoc_client()
                .await
                .unwrap()
                .login_account_cached()
                .await
                .is_err());
            assert_eq!(
                *requested.lock().unwrap(),
                after_startup,
                "{refusal}: nothing reached the account service after the refused sign-in"
            );
            assert_eq!(starts.load(Ordering::SeqCst), 0, "no IoT start either");
            let device = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(device.name(), "Fixture neighbour", "the name stays");
            assert!(device.http_device_info.is_some());
            assert!(device.room_name().is_none());
            assert!(device.is_controllable());
            assert_eq!(state.devices().await.len(), 1, "no device is dropped");

            // A restart builds a new client, and that one signs in.
            let restarted = GoveeUndocumentedApi::new(email, password)
                .with_api_base_for_test(base)
                .without_verification_requests();
            let pass = account_pass(&state, &restarted, false, failing_start(starts.clone())).await;
            assert_eq!(pass, AccountPass::IotFailed, "{refusal}");
            assert_eq!(sign_in_requests(&requested), 2);
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            let device = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(device.room_name(), Some("Bedroom"), "the room has arrived");
            assert_eq!(device.name(), "Fixture neighbour");
        }
        crate::cache::invalidate_key("undoc-api", "account-info").ok();
        crate::cache::invalidate_key("undoc-api", "one-click-shortcuts").ok();
    }

    #[test]
    fn home_assistant_is_told_when_a_pass_changes_what_it_can_show() {
        use AccountPass::{IotFailed, ListFailed, Ready};
        // The account or the IoT connection arrived.
        assert!(recovery_is_due(ListFailed, IotFailed, false));
        assert!(recovery_is_due(ListFailed, Ready, false));
        assert!(recovery_is_due(IotFailed, Ready, false));
        // The connection ended and this pass started it again.
        assert!(recovery_is_due(Ready, Ready, false));
        // Nothing new.
        assert!(!recovery_is_due(Ready, Ready, true));
        assert!(!recovery_is_due(IotFailed, IotFailed, false));
        for last in [ListFailed, IotFailed, Ready] {
            assert!(!recovery_is_due(last, ListFailed, false));
            assert!(!recovery_is_due(last, ListFailed, true));
        }
    }

    #[test]
    fn the_stop_message_names_the_cause_and_never_says_to_remove_credentials() {
        let rejected = platform_stop_message(DeviceListFailure::KeyRejected(401));
        assert!(rejected.contains("rejected the configured API key (HTTP 401)"));
        let unreadable = platform_stop_message(DeviceListFailure::Unreadable);
        assert!(unreadable.contains("could be read by this version"));
        assert!(unreadable.contains("Waiting will not fix this"));
        let outage = platform_stop_message(DeviceListFailure::Unavailable);
        assert!(outage.contains("did not return your device list"));
        assert!(outage.contains("usually temporary"));
        assert!(outage.contains("only while its watchdog is"));
        let repeated = platform_stop_message(DeviceListFailure::FailedMomentsAgo);
        assert!(repeated.contains("earlier stop names the cause"));
        assert!(!repeated.contains("usually temporary"));
        for message in [rejected, unreadable, outage, repeated] {
            assert!(message.starts_with("The bridge has stopped"), "{message}");
            assert!(
                message.contains("no saved device list is available"),
                "{message}"
            );
            assert!(
                message.contains("Keep your credentials and the cache"),
                "{message}"
            );
            assert!(!message.to_lowercase().contains("remove your"), "{message}");
        }
    }

    #[test]
    fn the_account_warning_says_the_bridge_runs_and_no_email_was_requested() {
        for background in [false, true] {
            let message = govee_failure_message("fixture reason.", background);
            assert!(message.contains("fixture reason."));
            assert!(message.contains("keep their names, IDs and"), "{message}");
            assert!(message.contains("never requests a 2FA email"), "{message}");
            assert!(message.contains("Keep your credentials and the cache"));
            assert!(!message.to_lowercase().contains("remove your"));
        }
        assert!(govee_failure_message("x", false).contains("The bridge is running"));
    }

    #[test]
    fn the_refusal_warning_says_what_to_do_and_that_nothing_is_retried() {
        for background in [false, true] {
            let message = sign_in_refusal_message("fixture reason.", background);
            assert!(message.contains("fixture reason."));
            assert!(message.contains("keep their names, IDs and"), "{message}");
            assert!(
                message.contains("does not try it again until it is restarted"),
                "{message}"
            );
            assert!(message.contains("then restart the bridge"), "{message}");
            assert!(message.contains("Keep the cache as it is"), "{message}");
            assert!(!message.contains("retried every 10 minutes"), "{message}");
            assert!(!message.to_lowercase().contains("remove your"), "{message}");
        }
        assert!(sign_in_refusal_message("x", false).contains("The bridge is running"));
        assert!(sign_in_refusal_message("x", true).contains("has stopped retrying"));
    }

    #[tokio::test]
    async fn an_unchanged_list_refreshes_a_device_with_a_pending_removal() {
        let info = purifier().http_device_info.unwrap();
        let state = Arc::new(crate::service::state::State::new());
        let notified = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let notify = |id: String| {
            let notified = notified.clone();
            async move {
                notified.lock().await.push(id);
                Ok(())
            }
        };
        let pending = |_: String| async { true };
        update_platform_devices(&state, vec![info.clone()], 1, pending, notify).await;
        update_platform_devices(&state, vec![info.clone()], 2, pending, notify).await;
        assert_eq!(
            notified.lock().await.len(),
            2,
            "a new fetch can confirm the removal"
        );
        // A cached copy keeps its fetch time and cannot confirm anything.
        update_platform_devices(&state, vec![info], 2, pending, notify).await;
        assert_eq!(notified.lock().await.len(), 2, "the same fetch again");
    }

    #[tokio::test]
    async fn an_unchanged_device_list_refreshes_no_discovery() {
        let info = purifier().http_device_info.unwrap();
        let state = Arc::new(crate::service::state::State::new());
        let notified = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let notify = |id: String| {
            let notified = notified.clone();
            async move {
                notified.lock().await.push(id);
                Ok(())
            }
        };
        update_platform_devices(&state, vec![info.clone()], 1, no_pending, notify).await;
        update_platform_devices(&state, vec![info.clone()], 2, no_pending, notify).await;
        assert_eq!(
            notified.lock().await.len(),
            1,
            "the repeat list is unchanged"
        );
        assert_eq!(
            state
                .device_by_id(&info.device)
                .await
                .unwrap()
                .http_device_list_fetched_at_ms,
            Some(2),
            "the device records the fetch that last listed it"
        );

        let mut renamed = info;
        renamed.device_name = "Renamed purifier".to_string();
        update_platform_devices(&state, vec![renamed], 3, no_pending, notify).await;
        assert_eq!(notified.lock().await.len(), 2, "a changed device refreshes");
    }

    /// One failed request is answered with a saved list. When that list is
    /// older than what the running bridge knows, the device keeps its current
    /// name, and Home Assistant is told nothing.
    #[tokio::test]
    async fn an_older_saved_list_does_not_replace_a_newer_description() {
        let current = purifier().http_device_info.unwrap();
        let mut older = current.clone();
        older.device_name = "Earlier name".to_string();
        let state = Arc::new(crate::service::state::State::new());
        update_platform_devices(&state, vec![current.clone()], 9, no_pending, |_| async {
            Ok(())
        })
        .await;
        for fetched_at_ms in [7, LEGACY_DEVICE_LIST_FETCHED_AT_MS] {
            update_platform_devices(
                &state,
                vec![older.clone()],
                fetched_at_ms,
                |_| async { true },
                |id| async move { panic!("{id} did not change") },
            )
            .await;
            let device = state.device_by_id(&current.device).await.unwrap();
            assert_eq!(device.name(), current.device_name);
            assert_eq!(device.http_device_list_fetched_at_ms, Some(9));
        }

        // The clock ran ahead and is corrected: a list fetched now counts.
        let now = Utc::now().timestamp_millis() as u64;
        for (info, fetched_at_ms) in [(current, now + 3_600_000), (older, now)] {
            update_platform_devices(
                &state,
                vec![info.clone()],
                fetched_at_ms,
                no_pending,
                |_| async { Ok(()) },
            )
            .await;
            let device = state.device_by_id(&info.device).await.unwrap();
            assert_eq!(device.name(), info.device_name);
        }
    }

    /// After Purge Caches no saved description is left, but the running bridge
    /// still knows the control Govee now sends in an unreadable form.
    #[tokio::test]
    async fn a_running_bridge_keeps_a_control_that_becomes_unreadable() {
        let (_, marked) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let mut full = marked.clone();
        full.capabilities.pop();
        let brightness = full.capabilities[2].clone();
        assert_eq!(brightness.instance, "brightness");
        let mut without = marked;
        without.capabilities.remove(2);

        // As read when the last fully readable list is older than the
        // brightness control.
        let mut stood_in = without.clone();
        let mut oldest = full.clone();
        oldest.capabilities.remove(2);
        stood_in.stand_in_from(&oldest);
        assert!(!stood_in.lacks_unreadable_controls());
        assert!(!stood_in.supports_brightness());

        let state = Arc::new(crate::service::state::State::new());
        for (info, fetched_at_ms) in [(full, 1), (without.clone(), 2), (without, 3), (stood_in, 4)]
        {
            let id = info.device.clone();
            update_platform_devices(&state, vec![info], fetched_at_ms, no_pending, |_| async {
                Ok(())
            })
            .await;
            let device = state.device_by_id(&id).await.unwrap();
            let info = device.http_device_info.unwrap();
            assert!(info.supports_brightness(), "list {fetched_at_ms}");
            assert_eq!(
                info.unreadable_capabilities().len(),
                usize::from(fetched_at_ms > 1)
            );
        }
    }

    #[tokio::test]
    async fn an_earlier_description_only_fills_in_for_a_device_without_one() {
        let earlier = purifier().http_device_info.unwrap();
        let state = Arc::new(crate::service::state::State::new());
        let unreadable = DeviceListFetch {
            fetched_at_ms: 9,
            devices: vec![],
            unreadable: vec![earlier.clone()],
            skipped_rows: 0,
            saved_fallback: false,
        };
        record_device_list(&state, unreadable.clone()).await;
        let restarted = state.device_by_id(&earlier.device).await.unwrap();
        assert_eq!(restarted.name(), earlier.device_name);
        assert_eq!(
            restarted.http_device_list_fetched_at_ms,
            Some(LEGACY_DEVICE_LIST_FETCHED_AT_MS),
            "no evidence that a control was removed"
        );

        let mut current = earlier.clone();
        current.device_name = "Renamed purifier".to_string();
        let readable = DeviceListFetch {
            fetched_at_ms: 7,
            devices: vec![current],
            unreadable: vec![],
            skipped_rows: 0,
            saved_fallback: false,
        };
        record_device_list(&state, readable).await;
        record_device_list(&state, unreadable).await;
        let running = state.device_by_id(&earlier.device).await.unwrap();
        assert_eq!(running.name(), "Renamed purifier");
        assert_eq!(running.http_device_list_fetched_at_ms, Some(7));
    }

    #[test]
    fn fresh_iot_packets_cannot_starve_an_appliance_platform_poll() {
        let mut device = purifier();
        device.last_http_device_state_update = Some(time() - chrono::Duration::seconds(901));
        device.last_polled = Some(time() - chrono::Duration::seconds(901));
        assert!(needs_state_poll(&device, time()));

        device.last_http_device_state_update = Some(time());
        assert!(!needs_state_poll(&device, time()));
    }

    #[test]
    fn absent_platform_observation_requires_poll_despite_fresh_iot() {
        let device = purifier();
        assert!(needs_state_poll(&device, time()));
    }

    #[test]
    fn failed_platform_polls_keep_the_retry_throttle() {
        let mut device = purifier();
        for age in [-60, 0, 899, 900] {
            device.last_polled = Some(time() - chrono::Duration::seconds(age));
            assert!(!needs_state_poll(&device, time()), "last poll age={age}");
        }
        device.last_polled = Some(time() - chrono::Duration::seconds(901));
        assert!(needs_state_poll(&device, time()));
    }

    #[test]
    fn platform_observation_retains_the_existing_poll_interval_boundary() {
        let mut device = purifier();
        device.last_http_device_state_update = Some(time() - chrono::Duration::seconds(900));
        assert!(!needs_state_poll(&device, time()));
        device.last_http_device_state_update = Some(time() - chrono::Duration::seconds(901));
        assert!(needs_state_poll(&device, time()));
    }

    #[test]
    fn failed_platform_poll_retries_after_its_backoff() {
        let mut device = purifier();
        device.platform_poll_retry_at = Some(time() + chrono::Duration::seconds(60));
        assert!(!needs_state_poll(&device, time()));
        assert!(!needs_state_poll(
            &device,
            time() + chrono::Duration::seconds(59)
        ));
        assert!(needs_state_poll(
            &device,
            time() + chrono::Duration::seconds(60)
        ));
    }

    #[test]
    fn platform_poll_backoff_doubles_up_to_the_poll_interval() {
        let mut device = purifier();
        for expected in [60, 120, 240, 480, 900, 900, 900] {
            let before = Utc::now();
            device.note_platform_poll_attempt();
            let delay = device.platform_poll_retry_at.unwrap() - before;
            let expected = chrono::Duration::seconds(expected);
            assert!(delay >= expected, "{delay} < {expected}");
            assert!(delay < expected + chrono::Duration::seconds(5), "{delay}");
        }
        device.note_platform_poll_success();
        assert_eq!(device.platform_poll_failures, 0);
        assert_eq!(device.platform_poll_retry_at, None);
    }

    #[test]
    fn lan_light_without_iot_is_not_sent_to_platform_while_lan_is_fresh() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let mut info: crate::platform_api::HttpDeviceInfo =
            serde_json::from_value(fixture["data"][0].clone()).unwrap();
        info.sku = "H9999".to_string();
        info.device_type = DeviceType::Light;
        let mut device = Device::new(&info.sku, &info.device);
        device.set_http_device_info(info);
        assert!(device.needs_platform_poll());
        device.set_lan_device_status(crate::lan_api::DeviceStatus::default());
        device.last_lan_device_status_update = Some(time());
        assert!(!needs_state_poll(&device, time()));
        device.last_lan_device_status_update = Some(time() - chrono::Duration::seconds(901));
        assert!(needs_state_poll(&device, time()));
    }

    #[test]
    fn iot_capable_lights_and_native_humidifiers_still_use_latest_device_state() {
        for sku in ["H6073", "H7160"] {
            let mut device = Device::new(sku, "AA:BB:CC:DD:EE:FF:11:22");
            assert!(!device.needs_platform_poll(), "{sku}");
            device.set_iot_device_status(crate::lan_api::DeviceStatus::default());
            device.last_iot_device_status_update = Some(time());
            assert!(!needs_state_poll(&device, time()), "{sku}");
            device.last_iot_device_status_update = Some(time() - chrono::Duration::seconds(901));
            assert!(needs_state_poll(&device, time()), "{sku}");
        }
    }
}
