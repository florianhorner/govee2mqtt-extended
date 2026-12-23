use crate::lan_api::Client as LanClient;
use crate::platform_api::{
    DeviceListFetch, DeviceType, GoveeApiClient, HttpDeviceInfo, LEGACY_DEVICE_LIST_FETCHED_AT_MS,
};
use crate::service::device::Device;
use crate::service::hass::spawn_hass_integration;
use crate::service::http::run_http_server;
use crate::service::iot::start_iot_client;
use crate::service::state::StateHandle;
use crate::undoc_api::GoveeUndocumentedApi;
use crate::version_info::govee_version;
use crate::UndocApiArguments;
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
    let mut changed = Vec::with_capacity(devices.len());
    for info in devices {
        let device_id = info.device.clone();
        let (unchanged, new_fetch) = {
            let mut device = state.device_mut(&info.sku, &info.device).await;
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

async fn enumerate_devices_via_undo_api(
    state: StateHandle,
    client: Option<GoveeUndocumentedApi>,
    args: &UndocApiArguments,
) -> anyhow::Result<()> {
    let (client, needs_start) = match client {
        Some(client) => (client, true),
        None => match state.get_undoc_client().await {
            Some(client) => (client, false),
            None => return Ok(()),
        },
    };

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

    if needs_start {
        start_iot_client(args, state.clone(), Some(acct)).await?;
    }
    Ok(())
}

const ISSUE_76_EXPLANATION: &str = "\
    Startup paused: Govee's API did not return your device list.\n\
    Continuing without it would cause devices to get new, less descriptive\n\
    entity IDs in Home Assistant, which can break automations and dashboards.\n\
    \n\
    Workaround: remove your Govee API credentials from the configuration.\n\
    This limits govee2mqtt to LAN-only control (no cloud-only devices,\n\
    less descriptive entity names).\n\
    \n\
    Details: https://github.com/wez/govee2mqtt/issues/76";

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
                anyhow::bail!(
                    "Error during initial platform API discovery: {err:#}\n{ISSUE_76_EXPLANATION}"
                );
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
            if let Err(err) = enumerate_devices_via_undo_api(
                state.clone(),
                Some(client.clone()),
                &args.undoc_args,
            )
            .await
            {
                anyhow::bail!(
                    "Error during initial undoc API discovery: {err:#}\n{ISSUE_76_EXPLANATION}"
                );
            }

            // only record the client after we've completed the
            // initial undoc disco attempt
            state.set_undoc_client(client.with_code(None)).await;

            // spawn periodic discovery task
            let state = state.clone();
            let args = args.undoc_args.clone();
            tokio::spawn(async move {
                loop {
                    sleep(Duration::from_secs(600)).await;
                    if let Err(err) =
                        enumerate_devices_via_undo_api(state.clone(), None, &args).await
                    {
                        log::error!("Error during periodic undoc API discovery: {err:#}");
                    }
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

    #[tokio::test]
    async fn an_earlier_description_only_fills_in_for_a_device_without_one() {
        let earlier = purifier().http_device_info.unwrap();
        let state = Arc::new(crate::service::state::State::new());
        let unreadable = DeviceListFetch {
            fetched_at_ms: 9,
            devices: vec![],
            unreadable: vec![earlier.clone()],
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
