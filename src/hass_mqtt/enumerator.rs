use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::button::ButtonConfig;
use crate::hass_mqtt::climate::TargetTemperatureEntity;
use crate::hass_mqtt::fan::Fan;
use crate::hass_mqtt::humidifier::Humidifier;
use crate::hass_mqtt::instance::EntityList;
use crate::hass_mqtt::light::DeviceLight;
use crate::hass_mqtt::number::{MusicSensitivityNumber, WorkModeNumber};
use crate::hass_mqtt::scene::SceneConfig;
use crate::hass_mqtt::select::{SceneModeSelect, WorkModeSelect};
use crate::hass_mqtt::sensor::{
    CapabilitySensor, DeviceStatusDiagnostic, GlobalFixedDiagnostic, RiceCookerProgramSensor,
    RiceCookerSetTemperatureSensor, SceneInfoSensor,
};
use crate::hass_mqtt::switch::CapabilitySwitch;
use crate::hass_mqtt::work_mode::ParsedWorkMode;
use crate::platform_api::{DeviceCapability, DeviceCapabilityKind, DeviceType};
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{availability_topic, oneclick_topic, purge_cache_topic};
use crate::service::state::StateHandle;
use crate::version_info::govee_version;
#[cfg(test)]
use anyhow::Context;

use uuid::Uuid;

#[cfg(test)]
pub async fn enumerate_all_entites(state: &StateHandle) -> anyhow::Result<EntityList> {
    let mut entities = EntityList::new();

    enumerate_global_entities(state, &mut entities).await?;
    enumerate_scenes(state, &mut entities).await?;

    let devices = state.devices().await;

    for d in &devices {
        // Isolate one device's enumeration failure from the rest: a single
        // malformed capability (for example an empty `instance` name from
        // the Platform API, rejected by `instantiate_route`) must not take
        // every other device's entities down with it. Build into a scratch
        // list and merge only on success, so a failure partway through a
        // device's entities doesn't leave a partial set behind for it.
        let mut device_entities = EntityList::new();
        match enumerate_entities_for_device(d, state, &mut device_entities)
            .await
            .with_context(|| format!("Config::for_device({d})"))
        {
            Ok(()) => entities.extend(device_entities),
            Err(err) => log::error!("Skipping entities for device {d}: {err:#}"),
        }
    }

    Ok(entities)
}

pub(crate) async fn enumerate_global_entities(
    _state: &StateHandle,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    entities.add(GlobalFixedDiagnostic::new("Version", govee_version()));
    entities.add(ButtonConfig::new("Purge Caches", purge_cache_topic()?));
    Ok(())
}

/// Add one-click scenes. A failed cloud fetch marks the list incomplete so
/// discovery keeps the scenes that were already published.
pub(crate) async fn enumerate_scenes(
    state: &StateHandle,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    if let Some(undoc) = state.get_undoc_client().await {
        match undoc.parse_one_clicks().await {
            Ok(items) => {
                for oc in items {
                    let unique_id = format!(
                        "gv2mqtt-one-click-{}",
                        Uuid::new_v5(&Uuid::NAMESPACE_DNS, oc.name.as_bytes()).simple()
                    );
                    entities.add(SceneConfig {
                        base: EntityConfig {
                            availability_topic: availability_topic(),
                            name: Some(oc.name.to_string()),
                            entity_category: None,
                            origin: Origin::default(),
                            device: Device::this_service(),
                            unique_id: unique_id.clone(),
                            device_class: None,
                            icon: None,
                        },
                        command_topic: oneclick_topic()?,
                        payload_on: oc.name,
                    });
                }
            }
            Err(err) => {
                log::warn!("Failed to parse one-clicks: {err:#}");
                entities.mark_incomplete();
            }
        }
    }

    Ok(())
}

async fn entities_for_work_mode(
    d: &ServiceDevice,
    state: &StateHandle,
    cap: &DeviceCapability,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    let mut work_modes = ParsedWorkMode::with_capability(cap)?;
    work_modes.adjust_for_device(&d.sku);
    // Values whose mode name could not be matched leave out the speed or
    // preset controls built from them. That is not the device losing them,
    // so the list is incomplete and the published ones are kept.
    if work_modes.lost_nested_values() {
        entities.mark_incomplete();
    }

    let quirk = d.resolve_quirk();

    for work_mode in work_modes.modes.values() {
        // A mode or preset with a non-integer value is malformed metadata,
        // not a removed control, so the list is incomplete and anything
        // published from it is kept.
        let Some(mode_num) = work_mode.value.as_i64() else {
            entities.mark_incomplete();
            log::warn!(
                "Skipping work mode with a non-integer value: {}",
                work_mode.name
            );
            continue;
        };

        let show_as_preset = work_mode.should_show_as_preset()
            || quirk
                .as_ref()
                .map(|q| q.should_show_mode_as_preset(&work_mode.name))
                .unwrap_or(false);

        if show_as_preset {
            if work_mode.values.is_empty() {
                entities.add(ButtonConfig::activate_work_mode_preset(
                    d,
                    &format!("Activate Mode: {}", work_mode.label()),
                    &work_mode.name,
                    mode_num,
                    work_mode.default_value(),
                )?);
            } else {
                for value in &work_mode.values {
                    let Some(mode_value) = value.value.as_i64() else {
                        entities.mark_incomplete();
                        log::warn!(
                            "Skipping preset with a non-integer value: {} {}",
                            work_mode.name,
                            value.computed_label
                        );
                        continue;
                    };
                    entities.add(ButtonConfig::activate_work_mode_preset(
                        d,
                        &value.computed_label,
                        &work_mode.name,
                        mode_num,
                        mode_value,
                    )?);
                }
            }
        } else {
            // A skipped number may have been published before, so the list
            // is incomplete and the published one is kept.
            let Some(range) = work_mode.numeric_value_bounds() else {
                entities.mark_incomplete();
                log::warn!(
                    "Skipping work-mode number with invalid numeric bounds: {}",
                    work_mode.name
                );
                continue;
            };
            let label = work_mode.label().to_string();

            match WorkModeNumber::new(
                d,
                state,
                label,
                &work_mode.name,
                work_mode.value.clone(),
                Some(range),
            ) {
                Ok(number) => entities.add(number),
                Err(error) => {
                    entities.mark_incomplete();
                    log::warn!(
                        "Skipping invalid work-mode number {}: {error:#}",
                        work_mode.name
                    )
                }
            }
        }
    }

    entities.add(WorkModeSelect::new(d, &work_modes, state)?);

    Ok(())
}

pub async fn enumerate_entities_for_device(
    d: &ServiceDevice,
    state: &StateHandle,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    // Removal of a control waits for a later device list than this one.
    entities.set_device_list_refresh(d.http_device_list_fetched_at_ms);
    enumerate_device_entities(d, state, entities, true).await
}

pub(crate) async fn enumerate_command_entities_for_device(
    d: &ServiceDevice,
    state: &StateHandle,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    enumerate_device_entities(d, state, entities, false).await
}

/// Which of a device's combined entities a control this version could not
/// read may shape. Such an entity is built from several controls, so its
/// config without the unreadable one would be a guess. None is affected when
/// an earlier description of the device stands in for what could not be read.
#[derive(Default)]
struct UnreadableControls {
    any: bool,
    light: bool,
    appliance: bool,
    scene_select: bool,
}

impl UnreadableControls {
    fn of(d: &ServiceDevice) -> Self {
        let mut result = Self::default();
        let Some(info) = &d.http_device_info else {
            return result;
        };
        let kinds = info.unreadable_capabilities();
        result.any = !kinds.is_empty();
        if !info.lacks_unreadable_controls() {
            return result;
        }
        // An unreadable switch may be the one that turns the light on and off,
        // unless that one is among the readable controls.
        let light_switch_missing = d
            .get_light_power_toggle_instance_name()
            .is_none_or(|instance| info.capability_by_instance(instance).is_none());
        for kind in kinds {
            match kind {
                // Each of these only ever becomes an entity of its own.
                Some(
                    DeviceCapabilityKind::Property
                    | DeviceCapabilityKind::Event
                    | DeviceCapabilityKind::Online,
                ) => {}
                Some(DeviceCapabilityKind::Toggle | DeviceCapabilityKind::OnOff) => {
                    result.light |= light_switch_missing;
                    result.appliance = true;
                }
                Some(DeviceCapabilityKind::TemperatureSetting | DeviceCapabilityKind::WorkMode) => {
                    result.appliance = true
                }
                Some(
                    DeviceCapabilityKind::DynamicScene
                    | DeviceCapabilityKind::DynamicSetting
                    | DeviceCapabilityKind::Mode,
                ) => {
                    result.light = true;
                    result.appliance = true;
                    result.scene_select = true;
                }
                // A fan or humidifier with a nightlight is not built from
                // the nightlight's colours.
                Some(
                    DeviceCapabilityKind::ColorSetting
                    | DeviceCapabilityKind::SegmentColorSetting
                    | DeviceCapabilityKind::MusicSetting,
                ) => result.light = true,
                Some(DeviceCapabilityKind::Range) => {
                    result.light = true;
                    result.appliance = true;
                }
                Some(DeviceCapabilityKind::Other(_)) | None => {
                    result.light = true;
                    result.appliance = true;
                    result.scene_select = true;
                }
            }
        }
        result
    }
}

/// A device known only from the Govee account, with no LAN or Platform API
/// route, can only be controlled over the account's IoT connection.
async fn needs_absent_iot_session(d: &ServiceDevice, state: &StateHandle) -> bool {
    d.undoc_device_info.is_some()
        && d.lan_device.is_none()
        && d.http_device_info.is_none()
        && state.get_iot_client().await.is_none()
}

async fn enumerate_device_entities(
    d: &ServiceDevice,
    state: &StateHandle,
    entities: &mut EntityList,
    fetch_scenes: bool,
) -> anyhow::Result<()> {
    if !d.is_controllable() {
        // Controllability comes from cloud metadata that can be briefly
        // missing; keep any published entities rather than removing them all.
        entities.mark_incomplete();
        return Ok(());
    }

    if needs_absent_iot_session(d, state).await {
        // Announcing controls that cannot reach the device would be a
        // promise the bridge cannot keep. Whatever is published stays, and
        // the device is announced once the IoT connection is up.
        entities.mark_incomplete();
        return Ok(());
    }

    let unreadable = UnreadableControls::of(d);
    if unreadable.any {
        entities.mark_inventory_degraded();
    }
    let has_light = |d: &ServiceDevice| {
        d.supports_rgb() || d.get_color_temperature_range().is_some() || d.supports_brightness()
    };
    // What the bridge knows of this device without Govee's device list. An
    // entity this alone gives is announced even when a control that shapes it
    // cannot be read; any other is held.
    let (light_without_list, type_without_list) = {
        let mut unlisted = d.clone();
        unlisted.http_device_info = None;
        (has_light(&unlisted), unlisted.device_type())
    };

    entities.add(DeviceStatusDiagnostic::new(d, state));
    entities.add(ButtonConfig::request_platform_data_for_device(d)?);

    // Add scene cycling buttons for devices that support scenes
    if d.supports_rgb() || d.get_color_temperature_range().is_some() {
        entities.add(ButtonConfig::scene_next_for_device(d)?);
        entities.add(ButtonConfig::scene_prev_for_device(d)?);
        entities.add(SceneInfoSensor::new(d, state));
    }

    if has_light(d) {
        let light = if fetch_scenes {
            DeviceLight::for_device(d, state, None).await
        } else {
            DeviceLight::for_device_with_scene_fetch(d, state, None, false).await
        };
        let light = light?;
        // A light or appliance nightlight whose scene list is unavailable
        // keeps its published config, effects included, but still reports
        // its state. A forced registration announces it without effects.
        if unreadable.light && !light_without_list {
            entities.add_held(light);
        } else if light.effects_unavailable {
            entities.add_state_only(light);
        } else if unreadable.light {
            entities.add_reduced(light);
        } else {
            entities.add(light);
        }
    }

    // A fan or purifier gets a native `fan.*` entity. Additive: the switch,
    // work-mode buttons and select all still appear, because users automate
    // against them today (upstream wez/govee2mqtt#283).
    if matches!(d.device_type(), DeviceType::Fan | DeviceType::AirPurifier) {
        if let Some(fan) = Fan::new(d, state).await? {
            // A work-mode capability that fails to parse, or whose speed
            // values match no mode name, builds a fan without its speed and
            // preset controls. Publishing that over the full config would
            // remove them, so keep the published config and send only state
            // until the metadata parses again. A fan Home Assistant never saw
            // still gets this config once.
            let has_work_mode = d
                .http_device_info
                .as_ref()
                .is_some_and(|info| info.capability_by_instance("workMode").is_some());
            let degraded = has_work_mode
                && ParsedWorkMode::with_device(d).map_or(true, |modes| modes.lost_nested_values());
            if unreadable.appliance {
                entities.add_held(fan);
            } else if degraded {
                entities.add_state_only(fan);
            } else {
                entities.add(fan);
            }
        }
    }

    if matches!(
        d.device_type(),
        DeviceType::Humidifier | DeviceType::Dehumidifier
    ) {
        let humidifier = Humidifier::new(d, state).await?;
        if unreadable.appliance && type_without_list == d.device_type() {
            entities.add_reduced(humidifier);
        } else if unreadable.appliance {
            entities.add_held(humidifier);
        } else {
            entities.add(humidifier);
        }
    }

    // Rice cookers (H7180) never appear in the Platform API, so their
    // read-only state sensors are declared from the quirk identity
    // rather than from capability metadata. The values come from the
    // device's account-topic reports; see the rice cooker codecs in
    // ble.rs. No write controls: the command direction has never been
    // captured.
    let is_rice_cooker =
        matches!(d.device_type(), DeviceType::Other(ref t) if t == "devices.types.rice_cooker");
    if is_rice_cooker {
        entities.add(RiceCookerProgramSensor::new(d, state));
        entities.add(RiceCookerSetTemperatureSensor::new(d, state).await);
    }

    // A rice cooker has no light effects, so it skips the scene lookup: a
    // cold cache would otherwise block each of its reports on a request to
    // Govee's light-effect service.
    if d.device_type() != DeviceType::Light && !is_rice_cooker {
        let scenes = if fetch_scenes {
            SceneModeSelect::new(d, state).await
        } else {
            SceneModeSelect::with_scene_fetch(d, state, false).await
        };
        match scenes {
            Ok(Some(scenes))
                if unreadable.scene_select && type_without_list != DeviceType::Light =>
            {
                entities.add_reduced(scenes)
            }
            Ok(Some(scenes)) if unreadable.scene_select => entities.add_held(scenes),
            Ok(Some(scenes)) => entities.add(scenes),
            Ok(None) => {}
            // A failed scene lookup must not cost the device its other
            // entities or their state updates; keep the published select.
            Err(err) => {
                entities.mark_incomplete();
                log::warn!("Scene list for {d} is unavailable: {err:#}");
            }
        }
    }

    if let Some(info) = &d.http_device_info {
        for cap in &info.capabilities {
            if cap.is_unreadable() {
                // Reported when the device list was read. The control is
                // neither offered nor taken as gone.
                continue;
            }
            match &cap.kind {
                DeviceCapabilityKind::Toggle | DeviceCapabilityKind::OnOff => {
                    entities.add(CapabilitySwitch::new(d, state, cap).await?);
                }
                DeviceCapabilityKind::MusicSetting
                    if cap.has_music_mode_options() && !d.avoid_platform_api() =>
                {
                    // Styles already ship as `Music: <name>` light effects; the
                    // only thing HA cannot reach is the sensitivity parameter.
                    //
                    // Gated on the same condition `device_set_scene` uses to
                    // pick the Platform branch. Devices we deliberately keep off
                    // the Platform API (the `with_broken_platform` quirks) take
                    // the LAN path, which cannot carry sensitivity — publishing
                    // the entity there would echo a value that never applies.
                    entities.add(MusicSensitivityNumber::new(d, state)?);
                    // Paired with the slider, under the same guard: HA cannot
                    // return a number to "unknown" on its own, so the button is
                    // the only way back to the Platform API default.
                    entities.add(ButtonConfig::clear_music_sensitivity_for_device(d)?);
                }

                DeviceCapabilityKind::ColorSetting
                | DeviceCapabilityKind::SegmentColorSetting
                | DeviceCapabilityKind::MusicSetting
                | DeviceCapabilityKind::Event
                | DeviceCapabilityKind::Mode
                | DeviceCapabilityKind::DynamicScene => {}

                DeviceCapabilityKind::Range if cap.instance == "brightness" => {}
                DeviceCapabilityKind::Range if cap.instance == "humidity" => {}
                DeviceCapabilityKind::WorkMode => {
                    // Isolated, not propagated. `Fan::new` promises a device
                    // with unparseable work-mode metadata still gets its power
                    // switch, sensors and an on/off-only fan -- but that
                    // promise was hollow while this `?` aborted the whole
                    // device's enumeration two arms later, discarding the
                    // entity list built for the device.
                    //
                    // Same isolation the per-device loop already applies, one
                    // level down: one malformed capability costs its own
                    // entities, not the device's.
                    if let Err(err) = entities_for_work_mode(d, state, cap, entities).await {
                        entities.mark_incomplete();
                        log::error!(
                            "Skipping work-mode entities for {d}: {err:#}. The \
                             device keeps its other entities."
                        );
                    }
                }

                DeviceCapabilityKind::Property => {
                    entities.add(CapabilitySensor::new(d, state, cap).await?);
                }

                DeviceCapabilityKind::TemperatureSetting => {
                    entities.add(TargetTemperatureEntity::new(d, state, cap).await?);
                }

                kind => {
                    log::warn!(
                        "Do something about {kind:?} {} for {d} {cap:?}",
                        cap.instance
                    );
                }
            }
        }

        if let Some(segments) = info.supports_segmented_rgb() {
            for n in segments {
                let segment = if fetch_scenes {
                    DeviceLight::for_device(d, state, Some(n)).await?
                } else {
                    DeviceLight::for_device_with_scene_fetch(d, state, Some(n), false).await?
                };
                if unreadable.light {
                    entities.add_held(segment);
                } else {
                    entities.add(segment);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::platform_api::{DeviceParameters, HttpDeviceInfo};
    use crate::service::state::{
        SceneCatalogCache, SceneCatalogCategory, SceneCatalogEntry, State,
    };
    use std::sync::Arc;

    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:11:22";

    #[tokio::test]
    async fn failed_scene_lookup_keeps_the_device_and_marks_the_list_incomplete() {
        let mut fixture = crate::platform_api::test::SceneCatalogFixture::new(&[], vec![]).await;
        fixture.fail_platform_refresh().await;
        fixture.info.device_type = DeviceType::AirPurifier;
        // An RGB nightlight, whose effect list comes from the same lookup.
        fixture.info.capabilities.push(DeviceCapability {
            kind: crate::platform_api::DeviceCapabilityKind::ColorSetting,
            instance: "colorRgb".to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        });
        let state: StateHandle = Arc::new(State::new());
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };

        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect("a scene lookup failure must not fail the device");
        assert!(entities.len() > 0, "the device keeps its other entities");
        assert!(
            !entities.is_complete(),
            "the published scene select and nightlight must not be removed"
        );
        // The nightlight keeps reporting state but is not republished with
        // an emptied effect list.
        assert_eq!(
            entities.state_only_len(),
            1,
            "the nightlight still reports state"
        );
        let payloads = entities.discovery_payloads().unwrap();
        assert!(
            !payloads
                .iter()
                .any(|payload| payload.get("supported_color_modes").is_some()),
            "no light config with an emptied effect list goes out"
        );
    }

    /// The unique ids of the scene selects published for `device` when its
    /// cached scene catalog holds one scene, so no request leaves the test.
    async fn scene_select_ids(device: &ServiceDevice) -> Vec<String> {
        let state: StateHandle = Arc::new(State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![SceneCatalogCategory {
                    name: "All".to_string(),
                    scenes: vec![SceneCatalogEntry {
                        name: "Sunrise".to_string(),
                        icon_urls: vec![],
                        hint: None,
                    }],
                }],
            });
        }

        let mut entities = EntityList::new();
        enumerate_entities_for_device(device, &state, &mut entities)
            .await
            .expect("enumeration must not fail");
        entities
            .discovery_payloads()
            .unwrap()
            .iter()
            .filter_map(|payload| payload["unique_id"].as_str())
            .filter(|id| id.ends_with("-mode-scene"))
            .map(str::to_string)
            .collect()
    }

    /// A rice cooker has no light effects. Every report it sends reaches the
    /// enumerator, so a scene lookup there would put a request to Govee's
    /// light-effect service in front of each report whenever the scene cache
    /// is cold. The cached scene below stands in for that lookup.
    #[tokio::test]
    async fn a_rice_cooker_does_not_look_up_scenes() {
        let cooker = ServiceDevice::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");
        assert_eq!(
            scene_select_ids(&cooker).await,
            Vec::<String>::new(),
            "a rice cooker must not get a scene select"
        );
    }

    /// The control for the test above: the same catalog gives another
    /// non-light device its scene select, so the rice cooker result comes
    /// from the exclusion and not from the way the catalog is seeded.
    #[tokio::test]
    async fn a_kettle_still_gets_its_scene_select() {
        let kettle = ServiceDevice::new("H7170", "16:03:AA:BB:CC:DD:EE:00");
        assert_eq!(scene_select_ids(&kettle).await.len(), 1);
    }

    /// The exclusion removes the scene lookup and nothing else: both cooker
    /// sensors are still published.
    #[tokio::test]
    async fn a_rice_cooker_still_publishes_its_two_sensors() {
        let cooker = ServiceDevice::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");
        let state: StateHandle = Arc::new(State::new());
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&cooker, &state, &mut entities)
            .await
            .expect("enumeration must not fail");
        assert!(entities.is_complete());
        let names: Vec<String> = entities
            .discovery_payloads()
            .unwrap()
            .iter()
            .filter_map(|payload| payload["name"].as_str().map(str::to_string))
            .collect();
        for name in ["Program", "Set Temperature"] {
            assert!(
                names.iter().any(|n| n == name),
                "missing {name} sensor in {names:?}"
            );
        }
    }

    #[tokio::test]
    async fn failed_scene_lookup_keeps_a_lights_published_effects() {
        let mut fixture = crate::platform_api::test::SceneCatalogFixture::new(&[], vec![]).await;
        fixture.fail_platform_refresh().await;
        fixture.info.device_type = DeviceType::Light;
        fixture.info.capabilities.push(DeviceCapability {
            kind: crate::platform_api::DeviceCapabilityKind::ColorSetting,
            instance: "colorRgb".to_string(),
            parameters: None,
            alarm_type: None,
            event_state: None,
        });
        let state: StateHandle = Arc::new(State::new());
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };

        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect("a scene lookup failure must not fail the light");
        assert_eq!(
            entities.state_only_len(),
            1,
            "the light still reports state"
        );
        assert!(
            !entities
                .discovery_payloads()
                .unwrap()
                .iter()
                .any(|payload| payload.get("supported_color_modes").is_some()),
            "no light config with an emptied effect list goes out"
        );
    }

    #[tokio::test]
    async fn failed_fallback_scene_lookup_keeps_the_scene_select() {
        // No nightlight, so only the scene select can mark the list
        // incomplete. The Platform API lists no names and the fallback
        // lookup fails.
        let mut fixture = crate::platform_api::test::SceneCatalogFixture::new(&[], vec![]).await;
        fixture.fail_undoc_lookup().await;
        fixture.info.device_type = DeviceType::AirPurifier;
        let state: StateHandle = Arc::new(State::new());
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };

        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect("a scene lookup failure must not fail the device");
        assert_eq!(entities.state_only_len(), 0);
        assert!(
            !entities.is_complete(),
            "the published scene select must not be removed"
        );
    }

    #[tokio::test]
    async fn failed_fallback_lookup_for_a_scene_less_appliance_keeps_the_list_complete() {
        let mut fixture = crate::platform_api::test::SceneCatalogFixture::new(&[], vec![]).await;
        fixture.fail_undoc_lookup().await;
        fixture.info.device_type = DeviceType::AirPurifier;
        fixture.info.capabilities.clear();
        let state: StateHandle = Arc::new(State::new());
        state.set_platform_client(fixture.client.clone()).await;
        let device = {
            let mut device = state
                .device_mut(&fixture.info.sku, &fixture.info.device)
                .await;
            device.set_http_device_info(fixture.info.clone());
            device.clone()
        };
        assert!(!device.may_have_scenes());

        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert!(
            entities.is_complete(),
            "a device without scenes must not block removal for good"
        );
    }

    #[tokio::test]
    async fn the_entity_list_records_the_device_list_refresh() {
        let mut device = h7124_as(DeviceType::AirPurifier);
        device.http_device_list_fetched_at_ms = Some(1_700_000_000_000);
        let state: StateHandle = Arc::new(State::new());
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert_eq!(entities.device_list_refresh(), Some(1_700_000_000_000));
    }

    #[tokio::test]
    async fn a_malformed_work_mode_marks_the_list_incomplete() {
        let device = h7124_with_malformed_work_mode(DeviceType::Heater);
        let state: StateHandle = Arc::new(State::new());
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert!(
            !entities.is_complete(),
            "published work-mode entities must survive a parse failure"
        );
    }

    #[tokio::test]
    async fn a_device_that_is_not_controllable_keeps_its_published_entities() {
        let device = device_with_capabilities("H6102", vec![]);
        assert!(!device.is_controllable());
        let state: StateHandle = Arc::new(State::new());
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert_eq!(entities.len(), 0);
        assert!(!entities.is_complete());
    }

    async fn state_with(info: &HttpDeviceInfo) -> (StateHandle, ServiceDevice) {
        let state: StateHandle = Arc::new(State::new());
        let device = {
            let mut device = state.device_mut(&info.sku, &info.device).await;
            device.set_http_device_info(info.clone());
            // No scene lookup leaves the process.
            device.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
            device.clone()
        };
        (state, device)
    }

    fn unique_ids(entities: &EntityList) -> Vec<String> {
        let mut ids: Vec<String> = entities
            .discovery_payloads()
            .unwrap()
            .iter()
            .map(|payload| payload["unique_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn an_unreadable_control_costs_only_itself() {
        let (neighbour, affected) =
            crate::platform_api::test::devices_with_an_unreadable_control(None);

        let (state, device) = state_with(&neighbour).await;
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert!(
            entities.is_complete(),
            "the neighbouring device is untouched"
        );
        assert_eq!(entities.held_len(), 0);

        let (state, device) = state_with(&affected).await;
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect("an unreadable control must not fail the device");
        assert!(
            !entities.is_complete(),
            "nothing published for the device may be removed"
        );
        assert!(entities.lists_every_readable_command());
        // A toggle only ever becomes its own switch, so the light, the
        // readable switches and the scene buttons are all announced.
        assert_eq!(entities.held_len(), 0);
        let ids = unique_ids(&entities);
        for expected in ["powerSwitch", "gradientToggle"] {
            assert!(
                ids.iter().any(|id| id.contains(expected)),
                "{expected} in {ids:?}"
            );
        }
        assert!(
            !ids.iter().any(|id| id.contains("fixtureToggle")),
            "the unreadable control is not offered: {ids:?}"
        );
        assert!(
            entities
                .discovery_payloads()
                .unwrap()
                .iter()
                .any(|payload| payload.get("supported_color_modes").is_some()),
            "the light is announced"
        );
    }

    #[tokio::test]
    async fn a_light_is_not_republished_without_a_control_that_shapes_it() {
        for control_type in [
            "devices.capabilities.mode",
            "devices.capabilities.dynamic_scene",
            "devices.capabilities.music_setting",
            "devices.capabilities.fixture_unknown",
        ] {
            let (_, affected) =
                crate::platform_api::test::devices_with_an_unreadable_control(Some(control_type));
            let (state, device) = state_with(&affected).await;
            let mut entities = EntityList::new();
            enumerate_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            assert!(!entities.is_complete(), "{control_type}");
            assert_eq!(entities.held_len(), 1, "{control_type}: the light is held");
            let payloads = entities.discovery_payloads().unwrap();
            assert!(
                !payloads
                    .iter()
                    .any(|payload| payload.get("supported_color_modes").is_some()),
                "{control_type}: no light config built without the control goes out"
            );
            // Its other controls are announced as usual.
            let ids = unique_ids(&entities);
            for expected in ["powerSwitch", "gradientToggle"] {
                assert!(
                    ids.iter().any(|id| id.contains(expected)),
                    "{control_type}: {expected} in {ids:?}"
                );
            }
            // The light still takes the commands its readable controls serve.
            assert!(
                entities
                    .command_topics()
                    .unwrap()
                    .iter()
                    .any(|topic| topic.starts_with("gv2mqtt/light/")),
                "{control_type}"
            );
        }
    }

    /// The purifier's nightlight colour cannot be read. Its fan is built from
    /// the power and work-mode controls alone, so it is announced; an
    /// unreadable work mode holds it.
    #[tokio::test]
    async fn an_unreadable_nightlight_colour_does_not_hold_the_fan() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        for (instance, announced) in [("colorRgb", true), ("workMode", false)] {
            let mut info: HttpDeviceInfo =
                serde_json::from_value(fixture["data"][0].clone()).unwrap();
            let cap = info
                .capabilities
                .iter_mut()
                .find(|cap| cap.instance == instance)
                .unwrap();
            *cap = DeviceCapability::unreadable(Some(&cap.kind.clone()));
            let (state, device) = state_with(&info).await;
            let mut entities = EntityList::new();
            enumerate_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            let fans = entities
                .discovery_payloads()
                .unwrap()
                .iter()
                .filter(|payload| payload.get("percentage_command_topic").is_some())
                .count();
            assert_eq!(fans, usize::from(announced), "{instance}");
        }
    }

    /// A light whose own switch cannot be read could not be switched, and an
    /// appliance's night light would always show as off, so both are held.
    /// Another unreadable switch does not hold them.
    #[tokio::test]
    async fn a_light_is_held_when_its_own_switch_cannot_be_read() {
        let (neighbour, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let purifier: HttpDeviceInfo = serde_json::from_value(fixture["data"][0].clone()).unwrap();
        // The purifier's fan is held along with its night light. Without a
        // power switch there is no fan to hold.
        for (info, instance, announced, held) in [
            (&neighbour, "powerSwitch", false, 1),
            (&neighbour, "gradientToggle", true, 0),
            (&purifier, "nightlightToggle", false, 2),
            (&purifier, "powerSwitch", true, 0),
        ] {
            let mut info = info.clone();
            let cap = info
                .capabilities
                .iter_mut()
                .find(|cap| cap.instance == instance)
                .unwrap();
            *cap = DeviceCapability::unreadable(Some(&cap.kind.clone()));
            let (state, device) = state_with(&info).await;
            let mut entities = EntityList::new();
            enumerate_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            let lights = entities
                .discovery_payloads()
                .unwrap()
                .iter()
                .filter(|payload| payload.get("supported_color_modes").is_some())
                .count();
            assert_eq!(lights, usize::from(announced), "{} {instance}", info.sku);
            assert_eq!(entities.held_len(), held, "{} {instance}", info.sku);
        }
    }

    /// A humidifier the bridge knows by its model is announced, with its scene
    /// select, even when a control that shapes both cannot be read. One it
    /// does not know by its model is held.
    #[tokio::test]
    async fn a_known_humidifier_is_announced_without_an_unreadable_control() {
        for (sku, held) in [("H7160", 0), ("H9999", 2)] {
            let (_, mut info) = crate::platform_api::test::devices_with_an_unreadable_control(
                Some("devices.capabilities.mode"),
            );
            info.sku = sku.to_string();
            info.device_type = DeviceType::Humidifier;
            info.capabilities
                .retain(|cap| cap.is_unreadable() || cap.instance == "powerSwitch");
            let (state, device) = state_with(&info).await;
            state
                .device_mut(&info.sku, &info.device)
                .await
                .set_scene_catalog(SceneCatalogCache {
                    platform_signature: None,
                    categories: vec![SceneCatalogCategory {
                        name: "All".to_string(),
                        scenes: vec![SceneCatalogEntry {
                            name: "Sunrise".to_string(),
                            icon_urls: vec![],
                            hint: None,
                        }],
                    }],
                });
            let mut entities = EntityList::new();
            enumerate_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            assert_eq!(entities.held_len(), held, "{sku}");
            assert_eq!(entities.state_only_len(), if held == 0 { 3 } else { 0 });
            assert!(!entities.is_complete());
            assert!(entities.lists_every_readable_command());
        }
    }

    fn account_entry(sku: &str, id: &str) -> crate::undoc_api::DeviceEntry {
        let list: crate::undoc_api::DevicesResponse =
            crate::platform_api::from_json(include_str!("../../test-data/undoc-device-list.json"))
                .unwrap();
        let mut entry = list
            .devices
            .into_iter()
            .find(|entry| entry.device_ext.device_settings.wifi_name.is_some())
            .expect("the fixture lists a Wi-Fi device");
        entry.sku = sku.to_string();
        entry.device = id.to_string();
        entry
    }

    /// Without account data a device is announced as on an install that has
    /// no account configured: same names, ids and topics, no room.
    #[tokio::test]
    async fn without_account_data_a_device_is_announced_the_same_minus_the_room() {
        let (neighbour, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);

        let (state, device) = state_with(&neighbour).await;
        let mut without_room = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut without_room)
            .await
            .unwrap();
        assert!(without_room.len() > 3);
        let without_room = without_room.discovery_payloads().unwrap();
        for payload in &without_room {
            assert_eq!(payload["device"]["name"], "Fixture neighbour");
            assert!(
                payload["device"].get("suggested_area").is_none(),
                "no room is suggested: {payload}"
            );
        }

        state
            .device_mut(&neighbour.sku, &neighbour.device)
            .await
            .set_undoc_device_info(
                account_entry(&neighbour.sku, &neighbour.device),
                Some("Fixture room"),
            );
        let device = state.device_by_id(&neighbour.device).await.unwrap();
        let mut with_room = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut with_room)
            .await
            .unwrap();
        let mut with_room = with_room.discovery_payloads().unwrap();
        for payload in &mut with_room {
            assert_eq!(payload["device"]["suggested_area"], "Fixture room");
            payload["device"]
                .as_object_mut()
                .unwrap()
                .remove("suggested_area");
        }
        assert_eq!(without_room, with_room, "the room is the only difference");
    }

    /// A device known only from the account can only be reached over the
    /// IoT connection. Until one is running it is not announced, and
    /// nothing already published for it is removed.
    #[tokio::test]
    async fn an_account_only_device_waits_for_the_iot_connection() {
        const ID: &str = "AA:BB:CC:DD:EE:FF:22:33";
        let state: StateHandle = Arc::new(State::new());
        let device = {
            let mut device = state.device_mut("H9997", ID).await;
            device.set_undoc_device_info(account_entry("H9997", ID), Some("Fixture room"));
            device.clone()
        };
        assert!(device.is_controllable());

        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert_eq!(entities.len(), 0, "no control is promised without a route");
        assert!(!entities.is_complete(), "and nothing published is removed");

        // The same device with a Platform entry does not wait.
        let (neighbour, _) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let mut info = neighbour;
        info.sku = "H9997".to_string();
        info.device = ID.to_string();
        state
            .device_mut("H9997", ID)
            .await
            .set_http_device_info(info);
        state
            .device_mut("H9997", ID)
            .await
            .set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        let device = state.device_by_id(ID).await.unwrap();
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        assert!(entities.len() > 3);
    }

    fn music_mode_capability(instance: &str) -> DeviceCapability {
        let info = crate::platform_api::test::music_device();
        let mut capability = info
            .capability_by_instance("musicMode")
            .cloned()
            .expect("fixture has a usable musicMode capability");
        capability.instance = instance.to_string();
        capability
    }

    fn device_with_capabilities(sku: &str, capabilities: Vec<DeviceCapability>) -> ServiceDevice {
        let mut device = ServiceDevice::new(sku, DEVICE_ID);
        device.http_device_info = Some(HttpDeviceInfo {
            sku: sku.to_string(),
            device: DEVICE_ID.to_string(),
            device_name: "Test Light".to_string(),
            device_type: DeviceType::Light,
            capabilities,
        });
        device
    }

    #[tokio::test]
    async fn unrepresentable_number_bounds_preserve_other_modes_and_work_mode_select() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let mut cap = fixture["data"][0]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|cap| cap["instance"] == "workMode")
            .unwrap()
            .clone();
        let gears = cap["parameters"]["fields"][1]["options"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|mode| mode["name"] == "gearMode")
            .unwrap();
        gears["options"] = serde_json::json!([
            {"name": "Low", "value": 16_777_217},
            {"name": "High", "value": 16_777_219}
        ]);
        let cap: DeviceCapability = serde_json::from_value(cap).unwrap();
        let device = device_with_capabilities("H9999", vec![cap.clone()]);
        let state = Arc::new(State::new());
        let mut entities = EntityList::new();
        entities_for_work_mode(&device, &state, &cap, &mut entities)
            .await
            .unwrap();
        let topics = entities.command_topics().unwrap();
        let id = crate::service::hass::topic_safe_id(&device);
        assert!(topics.contains(&format!("gv2mqtt/{id}/set-work-mode")));
        assert!(topics.contains(&format!("gv2mqtt/number/{id}/command/sleep/5")));
        assert!(!topics.contains(&format!("gv2mqtt/number/{id}/command/gearmode/1")));
        assert!(
            !entities.is_complete(),
            "a published gear number must survive an unrepresentable range"
        );
    }

    #[tokio::test]
    async fn heater_named_gears_keep_preset_buttons_instead_of_a_number() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            data: Vec<HttpDeviceInfo>,
        }
        let info = serde_json::from_str::<Fixture>(include_str!(
            "../../test-data/list_devices_issue4.json"
        ))
        .unwrap()
        .data
        .into_iter()
        .find(|device| device.sku == "H7131")
        .unwrap();
        let cap = info.capability_by_instance("workMode").unwrap().clone();
        let heater = device_with_capabilities("H7131", vec![cap.clone()]);
        let without_quirk = device_with_capabilities("TEST", vec![cap.clone()]);
        let state: StateHandle = Arc::new(State::new());

        let mut presets = EntityList::new();
        entities_for_work_mode(&heater, &state, &cap, &mut presets)
            .await
            .unwrap();
        let mut numeric = EntityList::new();
        entities_for_work_mode(&without_quirk, &state, &cap, &mut numeric)
            .await
            .unwrap();
        assert_eq!(
            presets.len(),
            6,
            "three gear buttons, two mode buttons and the select"
        );
        assert_eq!(
            numeric.len(),
            4,
            "one gear number, two mode buttons and the select"
        );
    }

    #[tokio::test]
    async fn invalid_numeric_metadata_skips_only_the_number() {
        let mut device = h7124_as(DeviceType::AirPurifier);
        let info = device.http_device_info.as_mut().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        // Named values cannot form a numeric control when one value is text.
        let mut json = serde_json::to_value(&*cap).unwrap();
        json["parameters"]["fields"][1]["options"][0]["options"][0]["value"] =
            serde_json::json!("invalid");
        *cap = serde_json::from_value(json).unwrap();
        let cap = cap.clone();
        let state: StateHandle = Arc::new(State::new());
        let mut entities = EntityList::new();
        entities_for_work_mode(&device, &state, &cap, &mut entities)
            .await
            .unwrap();
        assert_eq!(
            entities.len(),
            4,
            "three mode buttons and the select survive"
        );
        assert!(
            !entities.is_complete(),
            "a published gear number must survive invalid metadata"
        );
    }

    #[tokio::test]
    async fn a_mode_with_a_non_integer_value_keeps_the_list_incomplete() {
        let mut device = h7124_as(DeviceType::AirPurifier);
        let info = device.http_device_info.as_mut().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        // The Turbo mode's id arrives as text instead of an integer.
        let mut json = serde_json::to_value(&*cap).unwrap();
        json["parameters"]["fields"][0]["options"][3]["value"] = serde_json::json!("7");
        *cap = serde_json::from_value(json).unwrap();
        let cap = cap.clone();
        let state: StateHandle = Arc::new(State::new());
        let mut entities = EntityList::new();
        entities_for_work_mode(&device, &state, &cap, &mut entities)
            .await
            .unwrap();
        assert!(
            !entities.is_complete(),
            "a published Turbo button must survive a malformed mode id"
        );
    }

    /// Govee can localize the `modeValue` names and not the `workMode` names
    /// (upstream wez/govee2mqtt#645). The gear speeds then cannot be joined
    /// to their mode; that is not the device losing its gear control, so two
    /// such lists in a row must not remove it.
    #[tokio::test]
    async fn unmatched_localized_mode_values_keep_the_list_incomplete() {
        let parse = |rename: bool| {
            let mut device = h7124_as(DeviceType::AirPurifier);
            let info = device.http_device_info.as_mut().unwrap();
            let cap = info
                .capabilities
                .iter_mut()
                .find(|cap| cap.instance == "workMode")
                .unwrap();
            let mut json = serde_json::to_value(&*cap).unwrap();
            if rename {
                json["parameters"]["fields"][1]["options"][0]["name"] =
                    serde_json::json!("Gangschaltung");
            }
            *cap = serde_json::from_value(json).unwrap();
            let cap = cap.clone();
            (device, cap)
        };
        for (rename, complete) in [(false, true), (true, false)] {
            let (device, cap) = parse(rename);
            let state: StateHandle = Arc::new(State::new());
            let mut entities = EntityList::new();
            entities_for_work_mode(&device, &state, &cap, &mut entities)
                .await
                .unwrap();
            assert_eq!(
                entities.is_complete(),
                complete,
                "renamed modeValue: {rename}"
            );
        }
    }

    /// Work-mode metadata that does not parse builds an on/off-only fan. It
    /// must not replace the published fan with its speed and presets.
    #[tokio::test]
    async fn an_unparsable_work_mode_keeps_the_published_fan() {
        let mut device = h7124_as(DeviceType::AirPurifier);
        let info = device.http_device_info.as_mut().unwrap();
        let cap = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .unwrap();
        let mut json = serde_json::to_value(&*cap).unwrap();
        // No workMode field: the capability cannot be parsed.
        json["parameters"]["fields"][0]["fieldName"] = serde_json::json!("broken");
        *cap = serde_json::from_value(json).unwrap();
        assert!(ParsedWorkMode::with_device(&device).is_err());
        let state: StateHandle = Arc::new(State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .unwrap();
        let fan_id = format!(
            "gv2mqtt-{}-fan",
            crate::service::hass::topic_safe_id(&device)
        );
        assert!(!entities
            .discovery_payloads()
            .unwrap()
            .iter()
            .any(|payload| payload["unique_id"] == fan_id.as_str()));
        assert!(entities.state_only_len() > 0);
        assert!(!entities.is_complete());
    }

    /// With the gear speeds unmatched, the fan would lose its speed control.
    /// It must keep its published config and only send state.
    #[tokio::test]
    async fn unmatched_localized_mode_values_keep_the_published_fan() {
        for rename in [false, true] {
            let mut device = h7124_as(DeviceType::AirPurifier);
            if rename {
                let info = device.http_device_info.as_mut().unwrap();
                let cap = info
                    .capabilities
                    .iter_mut()
                    .find(|cap| cap.instance == "workMode")
                    .unwrap();
                let mut json = serde_json::to_value(&*cap).unwrap();
                json["parameters"]["fields"][1]["options"][0]["name"] =
                    serde_json::json!("Gangschaltung");
                *cap = serde_json::from_value(json).unwrap();
            }
            let state: StateHandle = Arc::new(State::new());
            {
                let mut canonical = state.device_mut(&device.sku, &device.id).await;
                canonical.set_scene_catalog(SceneCatalogCache {
                    platform_signature: None,
                    categories: vec![],
                });
            }
            let mut entities = EntityList::new();
            enumerate_entities_for_device(&device, &state, &mut entities)
                .await
                .unwrap();
            let fan_id = format!(
                "gv2mqtt-{}-fan",
                crate::service::hass::topic_safe_id(&device)
            );
            let fan_refreshed = entities
                .discovery_payloads()
                .unwrap()
                .iter()
                .any(|payload| payload["unique_id"] == fan_id.as_str());
            assert_eq!(fan_refreshed, !rename, "renamed modeValue: {rename}");
            assert_eq!(entities.state_only_len() > 0, rename);
        }
    }

    /// Issue 68: once its translated option name can be read, an H66A1 is an
    /// ordinary light. `movieMode` itself gets no entity and costs no other.
    #[tokio::test]
    async fn an_h66a1_with_a_translated_movie_mode_publishes_its_light_and_segments() {
        let info = crate::platform_api::test::h66a1_device();
        let segments = info
            .supports_segmented_rgb()
            .expect("a segmented light")
            .count();
        assert!(segments > 0);
        let mut device = ServiceDevice::new(&info.sku, &info.device);
        device.http_device_info = Some(info.clone());

        let state: StateHandle = Arc::new(State::new());
        state
            .device_mut(&device.sku, &device.id)
            .await
            .set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        let mut entities = EntityList::new();
        enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect("movieMode must not fail the device");
        assert!(entities.is_complete());
        assert_eq!(entities.state_only_len(), 0);

        let payloads = entities.discovery_payloads().unwrap();
        let light_id = format!("gv2mqtt-{}", crate::service::hass::topic_safe_id(&device));
        let light = payloads
            .iter()
            .find(|payload| payload["unique_id"] == light_id.as_str())
            .expect("the main light");
        assert_eq!(light["brightness"], true);
        assert!(light["supported_color_modes"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("rgb")));
        let segment_lights = payloads
            .iter()
            .filter_map(|payload| payload["unique_id"].as_str())
            .filter_map(|id| id.strip_prefix(&format!("{light_id}-")))
            .filter(|segment| segment.parse::<u32>().is_ok())
            .count();
        assert_eq!(segment_lights, segments);
        assert!(
            !payloads
                .iter()
                .any(|payload| payload.to_string().to_lowercase().contains("movie")),
            "movieMode itself is not offered"
        );

        // The same light without movieMode has exactly the same entities.
        let mut without = device.clone();
        without
            .http_device_info
            .as_mut()
            .unwrap()
            .capabilities
            .retain(|cap| cap.instance != "movieMode");
        assert_eq!(
            without
                .http_device_info
                .as_ref()
                .unwrap()
                .capabilities
                .len()
                + 1,
            info.capabilities.len()
        );
        assert_eq!(entity_count(&without).await, entities.len());
    }

    /// Enumerates against a state that already holds an (empty) scene catalog
    /// for the device, so the light entity's effect list is served from cache
    /// and no test ever reaches out to the Govee API.
    async fn entity_count(device: &ServiceDevice) -> usize {
        let state: StateHandle = Arc::new(State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }

        let mut entities = EntityList::new();
        enumerate_entities_for_device(device, &state, &mut entities)
            .await
            .expect("enumeration must not fail");
        entities.len()
    }

    /// The H7124 purifier this feature was built for, with its `device_type`
    /// swapped so the same capability list can be enumerated as two different
    /// device kinds.
    fn h7124_as(device_type: DeviceType) -> ServiceDevice {
        #[derive(serde::Deserialize)]
        struct DeviceListFixture {
            data: Vec<HttpDeviceInfo>,
        }
        let resp: DeviceListFixture =
            crate::platform_api::from_json(include_str!("../../test-data/purifier-h7124.json"))
                .unwrap();
        let mut info = resp.data.into_iter().next().unwrap();
        info.device_type = device_type;
        info.device = DEVICE_ID.to_string();

        let mut device = ServiceDevice::new("H7124", DEVICE_ID);
        device.http_device_info = Some(info);
        device
    }

    /// Give the H7124 fixture a `workMode` capability that the parser rejects,
    /// while leaving every other capability identical for differential tests.
    fn h7124_with_malformed_work_mode(device_type: DeviceType) -> ServiceDevice {
        let mut device = h7124_as(device_type);
        let info = device
            .http_device_info
            .as_mut()
            .expect("H7124 fixture has Platform API metadata");
        let work_mode = info
            .capabilities
            .iter_mut()
            .find(|cap| cap.instance == "workMode")
            .expect("H7124 fixture has a workMode capability");
        *work_mode = DeviceCapability {
            kind: DeviceCapabilityKind::WorkMode,
            instance: "workMode".to_string(),
            parameters: Some(DeviceParameters::Struct { fields: vec![] }),
            alarm_type: None,
            event_state: None,
        };
        device
    }

    /// An `AirPurifier` gains exactly one entity over the same capabilities
    /// enumerated as a `Heater`: the fan.
    ///
    /// `Heater` is the comparison because it shares every other branch --
    /// both are non-`Light` (so both get a scene-mode select) and neither is a
    /// humidifier -- so the delta isolates the fan dispatch arm itself.
    ///
    /// This is the test that was missing: every other fan test calls
    /// `Fan::new` directly, so deleting the `DeviceType::Fan | AirPurifier`
    /// arm from `enumerate_entities_for_device` left the whole suite green
    /// while the feature was entirely unreachable in production.
    #[tokio::test]
    async fn an_air_purifier_gains_exactly_one_entity_the_fan() {
        let as_heater = entity_count(&h7124_as(DeviceType::Heater)).await;
        let as_purifier = entity_count(&h7124_as(DeviceType::AirPurifier)).await;

        assert_eq!(
            as_purifier,
            as_heater + 1,
            "an air purifier must gain the fan entity and nothing else \
             (heater: {as_heater}, purifier: {as_purifier})"
        );
    }

    /// `DeviceType::Fan` takes the same arm. Asserted separately because the
    /// match covers two variants and a typo could drop either one.
    #[tokio::test]
    async fn a_fan_device_type_also_gains_the_fan_entity() {
        let as_heater = entity_count(&h7124_as(DeviceType::Heater)).await;
        let as_fan = entity_count(&h7124_as(DeviceType::Fan)).await;

        assert_eq!(as_fan, as_heater + 1);
    }

    /// The fan is additive. A purifier keeps the power switch, work-mode
    /// entities and scene select it had before, so existing automations that
    /// reference them keep working (upstream wez/govee2mqtt#283).
    #[tokio::test]
    async fn the_fan_is_additive_and_removes_nothing() {
        // The sibling test already pins the purifier-vs-heater delta. Asserting
        // it again here would make this test a duplicate, and a duplicate of a
        // DIFFERENTIAL check cannot see a regression that removes an entity
        // from BOTH device types -- which nearly every enumeration branch is,
        // since most are device-type independent.
        //
        // So this one keeps an absolute count instead. It is brittle by
        // design: it must be updated deliberately when the H7124's entity set
        // legitimately changes, which is the point.
        let as_purifier = entity_count(&h7124_as(DeviceType::AirPurifier)).await;

        assert_eq!(
            as_purifier, 16,
            "the H7124 publishes a fixed set from powerSwitch, workMode, \
             nightlightToggle, brightness, colorRgb, nightlightScene, \
             filterLifeTime and airQuality, plus the fan. A change here means \
             an entity appeared or vanished -- confirm which before updating \
             this number.\n\
             \n\
             The same device on real hardware publishes 17: `entity_count` \
             seeds an EMPTY scene catalog, so `SceneModeSelect` returns None \
             here and `select.<device>_mode_scene` is the one entity a live \
             run has and this test does not. Verified against an H7124 via \
             scripts/live_mqtt.py."
        );
    }

    /// A work-mode capability that cannot be parsed costs its own entities and
    /// nothing else.
    ///
    /// `Fan::new` promises a device with unusable work-mode metadata still gets
    /// its power switch, sensors and an on/off-only fan. That promise was
    /// hollow: `entities_for_work_mode(..)?` two arms later aborted the whole
    /// device, and `enumerate_all_entites` discarded the scratch list.
    #[tokio::test]
    async fn a_malformed_work_mode_does_not_cost_the_device_its_other_entities() {
        let as_heater = entity_count(&h7124_with_malformed_work_mode(DeviceType::Heater)).await;
        let as_purifier =
            entity_count(&h7124_with_malformed_work_mode(DeviceType::AirPurifier)).await;

        assert_eq!(
            as_purifier,
            as_heater + 1,
            "the malformed capability must cost only its own work-mode entities; \
             the purifier must retain the same non-fan baseline plus its \
             on/off-only fan (heater: {as_heater}, purifier: {as_purifier})"
        );
    }

    /// A Platform-API device that advertises `musicMode` gains exactly two
    /// extra entities: the sensitivity slider and the button that clears it.
    /// They ship together on purpose, because Home Assistant cannot return a
    /// number entity to "unknown" on its own. Measured as a delta against the
    /// same device without the capability, so unrelated entity additions to
    /// the enumerator do not make this test lie.
    #[tokio::test]
    async fn music_mode_capability_publishes_the_sensitivity_slider() {
        // H9999 is deliberately absent from the quirk table: no quirk means
        // no rgb/brightness inference, so only the capability list matters.
        let without = entity_count(&device_with_capabilities("H9999", vec![])).await;
        let with = entity_count(&device_with_capabilities(
            "H9999",
            // Platform responses are not guaranteed to preserve casing; the
            // production match is deliberately case-insensitive.
            vec![music_mode_capability("MusicMode")],
        ))
        .await;

        assert_eq!(
            with,
            without + 2,
            "musicMode must add the Music Sensitivity number and its clear button"
        );
    }

    /// The arm is guarded on the instance name, not just the capability kind.
    /// Other `MusicSetting` instances must keep falling through to the
    /// deliberate no-op arm rather than publishing a slider that maps to
    /// nothing (or hitting the `kind => warn` catch-all).
    #[tokio::test]
    async fn other_music_setting_instances_publish_nothing() {
        let without = entity_count(&device_with_capabilities("H9999", vec![])).await;
        let with = entity_count(&device_with_capabilities(
            "H9999",
            vec![music_mode_capability("musicScene")],
        ))
        .await;

        assert_eq!(with, without, "only the musicMode instance is actionable");
    }

    #[tokio::test]
    async fn unusable_music_mode_metadata_does_not_publish_the_slider() {
        let without = entity_count(&device_with_capabilities("H9999", vec![])).await;

        let mut missing_parameters = music_mode_capability("musicMode");
        missing_parameters.parameters = None;

        let mut empty_options = music_mode_capability("musicMode");
        let Some(DeviceParameters::Struct { fields }) = &mut empty_options.parameters else {
            panic!("fixture musicMode parameters must be a struct");
        };
        let field = fields
            .iter_mut()
            .find(|field| field.field_name == "musicMode")
            .expect("fixture has the musicMode field");
        let DeviceParameters::Enum { options } = &mut field.field_type else {
            panic!("fixture musicMode field must be an enum");
        };
        options.clear();

        let mut non_numeric_options = music_mode_capability("musicMode");
        let Some(DeviceParameters::Struct { fields }) = &mut non_numeric_options.parameters else {
            panic!("fixture musicMode parameters must be a struct");
        };
        let field = fields
            .iter_mut()
            .find(|field| field.field_name == "musicMode")
            .expect("fixture has the musicMode field");
        let DeviceParameters::Enum { options } = &mut field.field_type else {
            panic!("fixture musicMode field must be an enum");
        };
        for option in options {
            option.value = serde_json::json!("not-a-numeric-mode");
        }

        for capability in [missing_parameters, empty_options, non_numeric_options] {
            let with = entity_count(&device_with_capabilities("H9999", vec![capability])).await;
            assert_eq!(
                with, without,
                "a capability with no selectable styles must not add a dead slider"
            );
        }
    }

    /// Devices quirked off the Platform API take the LAN scene path, which
    /// cannot carry sensitivity. Publishing the slider there would echo a
    /// value that never reaches the device. H6141 is `with_broken_platform`.
    #[tokio::test]
    async fn broken_platform_quirks_do_not_publish_the_slider() {
        let quirked = device_with_capabilities("H6141", vec![music_mode_capability("musicMode")]);
        assert!(
            quirked.avoid_platform_api(),
            "H6141 must still be quirked off the Platform API, or this test \
             is guarding nothing"
        );

        let without = entity_count(&device_with_capabilities("H6141", vec![])).await;
        let with = entity_count(&quirked).await;

        assert_eq!(
            with, without,
            "a LAN-only device must not get a sensitivity slider"
        );
    }

    /// A malformed Platform API response (empty capability instance name)
    /// must fail enumeration loud through the real call graph -- not just
    /// `command_routes`'s own synthetic unit tests -- rather than let
    /// `instantiate_route` build a truncated command topic (`.../command/`)
    /// that no registered route pattern, and therefore no `hass.rs`
    /// subscription, would ever match.
    #[tokio::test]
    async fn a_capability_with_an_empty_instance_name_fails_enumeration() {
        let device = device_with_capabilities(
            "H9999",
            vec![DeviceCapability {
                kind: DeviceCapabilityKind::Toggle,
                instance: String::new(),
                parameters: None,
                alarm_type: None,
                event_state: None,
            }],
        );
        let state: StateHandle = Arc::new(State::new());
        {
            let mut canonical = state.device_mut(&device.sku, &device.id).await;
            canonical.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }

        let mut entities = EntityList::new();
        let error = enumerate_entities_for_device(&device, &state, &mut entities)
            .await
            .expect_err(
                "an empty capability instance must not silently advertise a malformed topic",
            );
        assert!(
            error.to_string().contains("empty parameter 'instance'"),
            "unexpected error: {error:#}"
        );
    }

    /// `enumerate_all_entites` must isolate one device's enumeration failure
    /// instead of propagating it with `?`: previously, the malformed device
    /// below would abort the whole batch and `enumerate_all_entites` would
    /// return `Err`, taking every other device's entities down with it (and,
    /// through `run_mqtt_loop`, the whole bridge process).
    #[tokio::test]
    async fn one_devices_malformed_capability_does_not_abort_the_rest() {
        let state: StateHandle = Arc::new(State::new());

        const GOOD_ID: &str = "AA:BB:CC:DD:EE:01";
        const BAD_ID: &str = "AA:BB:CC:DD:EE:02";

        {
            let mut good = state.device_mut("H9999", GOOD_ID).await;
            good.http_device_info = Some(HttpDeviceInfo {
                sku: "H9999".to_string(),
                device: GOOD_ID.to_string(),
                device_name: "Good Light".to_string(),
                device_type: DeviceType::Light,
                capabilities: vec![],
            });
            good.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }
        {
            let mut bad = state.device_mut("H9999", BAD_ID).await;
            bad.http_device_info = Some(HttpDeviceInfo {
                sku: "H9999".to_string(),
                device: BAD_ID.to_string(),
                device_name: "Bad Light".to_string(),
                device_type: DeviceType::Light,
                capabilities: vec![DeviceCapability {
                    kind: DeviceCapabilityKind::Toggle,
                    instance: String::new(),
                    parameters: None,
                    alarm_type: None,
                    event_state: None,
                }],
            });
            bad.set_scene_catalog(SceneCatalogCache {
                platform_signature: None,
                categories: vec![],
            });
        }

        let entities = enumerate_all_entites(&state)
            .await
            .expect("one device's malformed capability must not abort the whole batch");

        // Exact count, not just a lower bound: 2 unconditional global
        // entities (version diagnostic + purge-caches button) plus 2
        // unconditional per-device entities for the well-formed device
        // (status diagnostic + request-platform-data button). The malformed
        // device contributes exactly zero -- `enumerate_all_entites` merges
        // a device's entities in only after that device's enumeration fully
        // succeeds, so its partial progress (the two entities added before
        // its Toggle capability failed) is discarded, not published. This
        // holds regardless of `state.devices()` iteration order.
        assert_eq!(
            entities.len(),
            4,
            "the well-formed device's entities must register and the malformed \
             device must contribute none (no partial entity set): got {} entities",
            entities.len()
        );
    }
}
