use crate::hass_mqtt::base::EntityConfig;
use crate::service::hass::HassClient;
use crate::service::state::StateHandle;
use anyhow::Context;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveryConfig {
    integration: &'static str,
    unique_id: String,
    device_id: String,
    payload: Value,
}

pub fn discovery_config<T: Serialize>(
    integration: &'static str,
    base: &EntityConfig,
    config: &T,
) -> anyhow::Result<DiscoveryConfig> {
    Ok(DiscoveryConfig {
        integration,
        unique_id: base.unique_id.clone(),
        device_id: base
            .device
            .identifiers
            .first()
            .context("discovery device has no identifier")?
            .clone(),
        payload: serde_json::to_value(config)?,
    })
}

impl DiscoveryConfig {
    fn topic(&self, prefix: &str) -> String {
        format!("{prefix}/{}/{}/config", self.integration, self.unique_id)
    }

    fn command_topics(&self) -> impl Iterator<Item = &str> {
        self.payload.as_object().into_iter().flat_map(|object| {
            object.iter().filter_map(|(name, value)| {
                (name == "command_topic" || name.ends_with("_command_topic"))
                    .then(|| value.as_str())
                    .flatten()
            })
        })
    }

    pub(crate) async fn publish(
        &self,
        state: &StateHandle,
        client: &HassClient,
    ) -> anyhow::Result<()> {
        client
            .publish_obj(
                self.topic(&state.get_hass_disco_prefix().await),
                &self.payload,
            )
            .await
    }
}

#[async_trait]
pub trait EntityInstance: Send + Sync {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig>;

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        let config = self.discovery_config()?;
        config.publish(state, client).await
    }
    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()>;
}

#[async_trait]
pub(crate) trait DiscoveryPublisher: Send + Sync {
    async fn publish_discovery(
        &self,
        entity: &(dyn EntityInstance + Send + Sync),
        state: &StateHandle,
        registration: bool,
    ) -> anyhow::Result<()>;
    async fn remove_discovery(&self, topic: &str) -> anyhow::Result<()>;
    /// Tell Home Assistant the bridge is online. Entities announced outside
    /// a registration subscribe to the availability topic after its last
    /// (non-retained) message, so they need it sent again.
    async fn announce_available(&self) -> anyhow::Result<()>;
}

type DeviceDiscoveryCache = Arc<Mutex<BTreeMap<String, Value>>>;

/// Cache key marking a published config as degraded (a state-only entity).
const DEGRADED_KEY: &str = "__degraded";

#[derive(Default)]
pub(crate) struct DiscoveryRegistry {
    by_device: Mutex<HashMap<String, DeviceDiscoveryCache>>,
    /// Per device, each published topic a complete list left out, with the
    /// fetch time of the device list that first left it out.
    missing_since: Mutex<HashMap<String, BTreeMap<String, u64>>>,
    refresh_permits: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl DiscoveryRegistry {
    pub(crate) async fn acquire(&self, device_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let permit = self
            .refresh_permits
            .lock()
            .await
            .entry(device_id.to_string())
            .or_default()
            .clone();
        permit.lock_owned().await
    }

    pub(crate) async fn current_device(
        &self,
        state: &StateHandle,
        identifier: &str,
        device_id: &str,
    ) -> (
        tokio::sync::OwnedMutexGuard<()>,
        Option<crate::service::device::Device>,
    ) {
        let permit = self.acquire(identifier).await;
        (permit, state.device_by_id(device_id).await)
    }

    async fn cache_for(&self, device_id: &str) -> DeviceDiscoveryCache {
        self.by_device
            .lock()
            .await
            .entry(device_id.to_string())
            .or_default()
            .clone()
    }

    /// Mark every published config of a device stale, so the next pass that
    /// lists it resends it. A forced registration calls this before its
    /// enumeration, which can fail after Home Assistant lost the configs.
    pub(crate) async fn mark_stale(&self, device_id: &str) {
        let cache = self.cache_for(device_id).await;
        for payload in cache.lock().await.values_mut() {
            *payload = Value::Null;
        }
    }

    /// Whether a published topic of this device waits for a later device
    /// list to confirm its removal.
    pub(crate) async fn has_pending_removal(&self, device_id: &str) -> bool {
        self.missing_since
            .lock()
            .await
            .get(device_id)
            .is_some_and(|pending| !pending.is_empty())
    }

    /// Publish changed discovery and remove topics that are no longer listed.
    /// Removal is skipped when enumeration marked the list incomplete (for
    /// example after a failed cloud fetch), so a transient error cannot delete
    /// working entities and their Home Assistant customisations.
    pub(crate) async fn refresh<P: DiscoveryPublisher>(
        &self,
        entities: &EntityList,
        state: &StateHandle,
        publisher: &P,
        force: bool,
        empty_device: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut announced = false;
        let result = self
            .reconcile(
                entities,
                state,
                publisher,
                force,
                empty_device,
                &mut announced,
            )
            .await;
        // A forced registration marks the bridge online once it is done.
        // Any other pass that announced a config does it here, even if a
        // later publish failed, so what it did announce becomes available.
        if announced && !force {
            let available = publisher.announce_available().await;
            result?;
            available?;
            return Ok(());
        }
        result
    }

    async fn reconcile<P: DiscoveryPublisher>(
        &self,
        entities: &EntityList,
        state: &StateHandle,
        publisher: &P,
        force: bool,
        empty_device: Option<&str>,
        announced: &mut bool,
    ) -> anyhow::Result<()> {
        let remove_missing = entities.is_complete();
        let reset_omissions = entities.inventory_degraded;
        let prefix = state.get_hass_disco_prefix().await;
        let mut grouped = BTreeMap::<String, Vec<_>>::new();
        if let Some(device) = empty_device {
            grouped.entry(device.to_string()).or_default();
        }
        for entity in &entities.entities {
            let config = entity.discovery_config()?;
            grouped
                .entry(config.device_id.clone())
                .or_default()
                .push((entity, config, false));
        }
        // Home Assistant may not have a state-only entity's config: it lost
        // it in a restart (a forced pass), or it never saw the entity (no
        // cache entry). Announce the degraded config so the entity exists,
        // and keep it stale so the full config is sent once its lookup
        // succeeds.
        for entity in &entities.state_only {
            let config = entity.discovery_config()?;
            grouped
                .entry(config.device_id.clone())
                .or_default()
                .push((entity, config, true));
        }

        for (device_id, entries) in grouped {
            // One publisher per device, including removal and cache updates.
            // Retain only successfully published payloads so failures retry.
            let device_cache = self.cache_for(&device_id).await;
            let mut previous = device_cache.lock().await;
            let desired: HashSet<_> = entries
                .iter()
                .map(|(_, config, _)| config.topic(&prefix))
                .collect();
            // A topic listed again is no longer pending removal. A control this
            // version cannot read hides what the device really lists, so then no
            // omission noted before may be confirmed by the first readable list
            // after it. Cleared before publishing, so a failed publish cannot
            // keep the mark.
            if let Some(pending) = self.missing_since.lock().await.get_mut(&device_id) {
                pending.retain(|topic, _| !reset_omissions && !desired.contains(topic));
            }
            if force {
                // A forced registration re-announces everything. Until each
                // topic is published again, mark it stale, so a skipped or
                // failed topic is resent by the next pass that lists it, and
                // a complete pass that does not starts or completes its
                // removal as below.
                for payload in previous.values_mut() {
                    *payload = Value::Null;
                }
            }
            for (entity, config, degraded) in entries {
                let topic = config.topic(&prefix);
                // A degraded config is sent where Home Assistant may lack it:
                // never published, or stale after a forced pass. A full
                // config already published keeps its effects.
                let stale = if degraded {
                    match previous.get(&topic) {
                        None | Some(Value::Null) => true,
                        Some(cached) => cached
                            .get(DEGRADED_KEY)
                            .is_some_and(|d| d != &config.payload),
                    }
                } else {
                    previous.get(&topic) != Some(&config.payload)
                };
                if force || stale {
                    publisher
                        .publish_discovery(entity.as_ref(), state, force)
                        .await?;
                    *announced = true;
                    // A degraded config is recorded as such, so it is never
                    // mistaken for the full one and is resent when it changes.
                    let cached = if degraded {
                        serde_json::json!({ DEGRADED_KEY: config.payload })
                    } else {
                        config.payload
                    };
                    previous.insert(topic, cached);
                }
            }
            if !remove_missing {
                continue;
            }
            let unlisted = previous.keys().filter(|topic| !desired.contains(*topic));
            let removed: Vec<_> = match entities.device_list_refresh {
                // Lists not built from a Govee device list, such as the
                // one-click scenes, remove at the first complete pass.
                None => unlisted.cloned().collect(),
                // A list an earlier version cached has no fetch time, and may
                // be older than what Home Assistant shows. It neither starts
                // nor confirms a removal.
                Some(crate::platform_api::LEGACY_DEVICE_LIST_FETCHED_AT_MS) => vec![],
                // Govee can leave a control out of one device list by
                // mistake. Remove a topic only when a complete list from a
                // later fetch still leaves it out, so one bad list costs
                // nothing.
                Some(fetched) => {
                    let mut missing_since = self.missing_since.lock().await;
                    let pending = missing_since.entry(device_id.clone()).or_default();
                    let mut removed = vec![];
                    for topic in unlisted {
                        match pending.get(topic) {
                            Some(&first) if fetched > first => removed.push(topic.clone()),
                            Some(_) => {}
                            None => {
                                pending.insert(topic.clone(), fetched);
                            }
                        }
                    }
                    removed
                }
            };
            for topic in removed {
                publisher.remove_discovery(&topic).await?;
                previous.remove(&topic);
                if let Some(pending) = self.missing_since.lock().await.get_mut(&device_id) {
                    pending.remove(&topic);
                }
            }
        }
        Ok(())
    }
}

pub async fn publish_entity_config<T: Serialize>(
    integration: &str,
    state: &StateHandle,
    client: &HassClient,
    base: &EntityConfig,
    config: &T,
) -> anyhow::Result<()> {
    let disco = state.get_hass_disco_prefix().await;
    let topic = format!(
        "{disco}/{integration}/{unique_id}/config",
        unique_id = base.unique_id
    );

    client.publish_obj(topic, config).await
}

#[derive(Default, Clone)]
pub struct EntityList {
    entities: Vec<Arc<dyn EntityInstance + Send + Sync + 'static>>,
    /// Entities whose state is published but whose discovery config is not
    /// refreshed this pass, because it was built from a failed lookup or
    /// without a control this version cannot read.
    state_only: Vec<Arc<dyn EntityInstance + Send + Sync + 'static>>,
    /// Entities built without a control Govee listed in a form this version
    /// cannot read. Their config would be a guess, so none is published;
    /// they still report state and still take the commands they can serve.
    held: Vec<Arc<dyn EntityInstance + Send + Sync + 'static>>,
    incomplete: bool,
    /// The device has a control this version cannot read. Nothing of the
    /// device is removed, but unlike `incomplete` this says nothing about
    /// the controls that were read: commands are still checked against them.
    inventory_degraded: bool,
    /// Fetch time of the Govee device list this list was built from. `None`
    /// for lists that do not come from one, which remove at once.
    device_list_refresh: Option<u64>,
}

impl EntityList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record which device-list refresh this list was built from, so a
    /// removal waits for a later one.
    pub fn set_device_list_refresh(&mut self, refresh: Option<u64>) {
        self.device_list_refresh = refresh;
    }

    #[cfg(test)]
    pub fn device_list_refresh(&self) -> Option<u64> {
        self.device_list_refresh
    }

    pub fn add<E: EntityInstance + Send + Sync + 'static>(&mut self, e: E) {
        self.entities.push(Arc::new(e));
    }

    /// Publish this entity's state but keep its previously published
    /// discovery config, and mark the list incomplete so it is not removed.
    /// A forced registration, or a pass for an entity never announced,
    /// still sends this config, marked stale.
    pub fn add_state_only<E: EntityInstance + Send + Sync + 'static>(&mut self, e: E) {
        self.state_only.push(Arc::new(e));
        self.incomplete = true;
    }

    /// An entity built without a control this version cannot read, but which
    /// the bridge would also announce if Govee had not listed the device at
    /// all. It is announced where Home Assistant may lack it, as with
    /// `add_state_only`, and never replaces a fuller config sent before.
    pub fn add_reduced<E: EntityInstance + Send + Sync + 'static>(&mut self, e: E) {
        self.state_only.push(Arc::new(e));
        self.inventory_degraded = true;
    }

    /// Keep this entity's state and commands but publish no config for it,
    /// because a control it is built from could not be read.
    pub fn add_held<E: EntityInstance + Send + Sync + 'static>(&mut self, e: E) {
        self.held.push(Arc::new(e));
        self.inventory_degraded = true;
    }

    /// Record that the device lists a control this version cannot read, so
    /// nothing published for it is removed.
    pub fn mark_inventory_degraded(&mut self) {
        self.inventory_degraded = true;
    }

    #[cfg(test)]
    pub fn held_len(&self) -> usize {
        self.held.len()
    }

    /// Append another list's entities. Used to merge a device's entities in
    /// only after that device's enumeration has fully succeeded, so a
    /// failure partway through doesn't leave a partial set behind.
    #[cfg(test)]
    pub fn extend(&mut self, other: EntityList) {
        self.incomplete |= other.incomplete;
        self.inventory_degraded |= other.inventory_degraded;
        self.entities.extend(other.entities);
        self.state_only.extend(other.state_only);
        self.held.extend(other.held);
    }

    pub fn len(&self) -> usize {
        self.entities.len() + self.state_only.len()
    }

    #[cfg(test)]
    pub fn state_only_len(&self) -> usize {
        self.state_only.len()
    }

    /// Record that enumeration skipped entities after an error, so missing
    /// entries must not be treated as removed.
    pub fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    /// Whether a topic missing from this list may be removed.
    pub fn is_complete(&self) -> bool {
        !self.incomplete && !self.inventory_degraded
    }

    /// Whether this list names every command the device can be shown to
    /// take. A control that could not be read does not make it incomplete:
    /// that control gives no authority to pass its commands on.
    pub fn lists_every_readable_command(&self) -> bool {
        !self.incomplete
    }

    #[cfg(test)]
    pub fn discovery_payloads(&self) -> anyhow::Result<Vec<Value>> {
        self.entities
            .iter()
            .map(|entity| Ok(entity.discovery_config()?.payload))
            .collect()
    }

    pub fn command_topics(&self) -> anyhow::Result<HashSet<String>> {
        let mut topics = HashSet::new();
        for entity in self
            .entities
            .iter()
            .chain(&self.state_only)
            .chain(&self.held)
        {
            let config = entity.discovery_config()?;
            topics.extend(config.command_topics().map(str::to_string));
        }
        Ok(topics)
    }

    pub async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        for e in self
            .entities
            .iter()
            .chain(&self.state_only)
            .chain(&self.held)
        {
            e.notify_state(client)
                .await
                .context("EntityList::notify_state")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ConfigEntity(DiscoveryConfig);

    #[async_trait]
    impl EntityInstance for ConfigEntity {
        fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
            Ok(self.0.clone())
        }

        async fn notify_state(&self, _client: &HassClient) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<(String, Value, bool)>>,
        fail_next: AtomicBool,
        fail_id: Mutex<Option<String>>,
        /// How often the bridge was announced online.
        announced: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl DiscoveryPublisher for Recorder {
        async fn publish_discovery(
            &self,
            entity: &(dyn EntityInstance + Send + Sync),
            state: &StateHandle,
            registration: bool,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(
                !self.fail_next.swap(false, Ordering::SeqCst),
                "publish failed"
            );
            let config = entity.discovery_config()?;
            anyhow::ensure!(
                self.fail_id.lock().await.as_deref() != Some(config.unique_id.as_str()),
                "publish failed"
            );
            self.events.lock().await.push((
                config.topic(&state.get_hass_disco_prefix().await),
                config.payload,
                registration,
            ));
            Ok(())
        }

        async fn remove_discovery(&self, topic: &str) -> anyhow::Result<()> {
            anyhow::ensure!(
                !self.fail_next.swap(false, Ordering::SeqCst),
                "remove failed"
            );
            self.events
                .lock()
                .await
                .push((topic.to_string(), Value::Null, false));
            Ok(())
        }

        async fn announce_available(&self) -> anyhow::Result<()> {
            self.announced.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn state() -> StateHandle {
        let state: StateHandle = Arc::new(crate::service::state::State::new());
        state
            .set_hass_disco_prefix("homeassistant".to_string())
            .await;
        state
    }

    fn entities(configs: &[(&str, Value)]) -> EntityList {
        let mut result = EntityList::new();
        for (id, payload) in configs {
            result.add(ConfigEntity(DiscoveryConfig {
                integration: "fan",
                unique_id: id.to_string(),
                device_id: "gv2mqtt-fixture".to_string(),
                payload: payload.clone(),
            }));
        }
        result
    }

    fn held(mut list: EntityList, id: &str, payload: Value) -> EntityList {
        list.add_held(ConfigEntity(DiscoveryConfig {
            integration: "fan",
            unique_id: id.to_string(),
            device_id: "gv2mqtt-fixture".to_string(),
            payload,
        }));
        list
    }

    /// A device with a control that cannot be read keeps everything it has
    /// published, however often the unreadable list comes back, and the
    /// entity built from that control gets no guessed config in its place.
    #[tokio::test]
    async fn repeated_lists_with_an_unreadable_control_remove_and_guess_nothing() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = entities(&[
            ("light", json!({"effects": ["a", "b"]})),
            ("toggle", json!({"b": 2})),
            ("switch", json!({"c": 3})),
        ]);
        registry
            .refresh(&at(full, 1), &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 3);

        // The toggle is now unreadable and the light depends on it. Two
        // fresh lists and a Home Assistant restart in between.
        let degraded = || {
            held(
                entities(&[("switch", json!({"c": 3}))]),
                "light",
                json!({"effects": []}),
            )
        };
        assert!(!degraded().is_complete());
        for (refresh, force) in [(2, false), (3, false), (3, true), (4, false)] {
            registry
                .refresh(&at(degraded(), refresh), &state, &recorder, force, None)
                .await
                .unwrap();
        }
        let events = recorder.events.lock().await;
        assert!(
            events.iter().all(|(_, payload, _)| !payload.is_null()),
            "nothing is removed: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|(_, payload, _)| payload != &json!({"effects": []})),
            "the light is not republished without the control it is built from"
        );
        assert_eq!(
            events
                .iter()
                .filter(
                    |(topic, _, registration)| topic.ends_with("/switch/config") && *registration
                )
                .count(),
            1,
            "the readable control is announced again when Home Assistant restarts"
        );
        assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);
    }

    /// The light configs Home Assistant gets for one device described as each
    /// of `infos` in turn, then once more when Home Assistant itself restarts.
    async fn light_configs(
        infos: &[Option<&crate::platform_api::HttpDeviceInfo>],
        lan: bool,
    ) -> Vec<Value> {
        const ID: &str = "AA:BB:CC:DD:EE:FF:11:22";
        const SKU: &str = "H9999";
        let state = state().await;
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let passes = infos.iter().map(|info| (*info, false));
        let restart = (*infos.last().unwrap(), true);
        for (info, force) in passes.chain([restart]) {
            let device = {
                let mut device = state.device_mut(SKU, ID).await;
                device.set_scene_catalog(crate::service::state::SceneCatalogCache {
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
                if lan {
                    device.set_lan_device(
                        serde_json::from_value(json!({
                            "device": ID, "sku": SKU, "bleVersionHard": "", "bleVersionSoft": "",
                            "wifiVersionHard": "", "wifiVersionSoft": "",
                        }))
                        .unwrap(),
                    );
                }
                device.http_device_info = info.cloned();
                device.clone()
            };
            let mut entities = EntityList::new();
            crate::hass_mqtt::enumerator::enumerate_entities_for_device(
                &device,
                &state,
                &mut entities,
            )
            .await
            .unwrap();
            registry
                .refresh(&entities, &state, &recorder, force, None)
                .await
                .unwrap();
        }
        let events = recorder.events.lock().await;
        events
            .iter()
            .filter(|(topic, _, _)| topic.starts_with("homeassistant/light/"))
            .map(|(_, payload, _)| payload.clone())
            .collect()
    }

    /// One control that shapes a light cannot be read. Compared with a version
    /// that drops the whole entry, Home Assistant gets no less: the earlier
    /// description if there is one, or else what the LAN alone tells.
    #[tokio::test]
    async fn a_light_with_an_unreadable_control_is_announced_as_before() {
        let (_, marked) = crate::platform_api::test::devices_with_an_unreadable_control(None);
        let mut full = marked;
        full.capabilities.pop();
        for instance in ["brightness", "colorRgb", "lightScene", "musicMode"] {
            let mut odd = full.clone();
            let cap = odd
                .capabilities
                .iter_mut()
                .find(|cap| cap.instance == instance)
                .unwrap();
            *cap = crate::platform_api::DeviceCapability::unreadable(Some(&cap.kind.clone()));

            // a) An earlier description stands in: the full light, also when
            // Home Assistant restarts.
            let mut stood_in = odd.clone();
            stood_in.stand_in_from(&full);
            for lan in [false, true] {
                let dropped = light_configs(&[Some(&full)], lan).await;
                assert_eq!(dropped.len(), 2);
                assert_eq!(dropped[0]["brightness"], true);
                assert_eq!(dropped[0]["effect_list"], json!(["Aurora"]));
                assert_eq!(
                    light_configs(&[Some(&stood_in)], lan).await,
                    dropped,
                    "{instance}, lan={lan}"
                );
            }

            // b) No earlier description, but the light answers on the LAN.
            let dropped = light_configs(&[None], true).await;
            let mut announced = light_configs(&[Some(&odd)], true).await;
            assert_eq!(announced[0]["device"]["name"], "Fixture backlight");
            for payload in &mut announced {
                payload["device"]["name"] = dropped[0]["device"]["name"].clone();
            }
            assert_eq!(announced, dropped, "{instance}");
            assert_eq!(announced.len(), 2);

            // It never replaces the full light Home Assistant already has;
            // only when Home Assistant restarts is it sent.
            let kept = light_configs(&[Some(&full), Some(&odd)], true).await;
            assert_eq!(kept.len(), 2, "{instance}");
            assert_eq!(kept[0]["device"]["name"], "Fixture backlight");
            assert_eq!(kept[0]["brightness"], true);

            // c) Neither: the light is held, also when Home Assistant
            // restarts, and without its entry there was none either.
            assert!(light_configs(&[None], false).await.is_empty());
            assert!(
                light_configs(&[Some(&odd)], false).await.is_empty(),
                "{instance}"
            );
        }
    }

    /// An omission noted before a control became unreadable must not be
    /// confirmed by the first readable list afterwards: it takes two.
    #[tokio::test]
    async fn an_unreadable_control_resets_an_omission_noted_before_it() {
        let state = state().await;
        let full = || entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": 2}))]);
        let without_preset = || entities(&[("fan", json!({"a": 1}))]);
        let removed = |events: &[(String, Value, bool)]| {
            events.iter().any(|(_, payload, _)| payload.is_null())
        };
        for publish_fails in [false, true] {
            let registry = DiscoveryRegistry::default();
            let recorder = Recorder::default();
            registry
                .refresh(&at(full(), 1), &state, &recorder, false, None)
                .await
                .unwrap();
            registry
                .refresh(&at(without_preset(), 2), &state, &recorder, false, None)
                .await
                .unwrap();
            assert!(registry.has_pending_removal("gv2mqtt-fixture").await);

            let mut degraded = entities(&[("fan", json!({"a": 2}))]);
            degraded.mark_inventory_degraded();
            recorder.fail_next.store(publish_fails, Ordering::SeqCst);
            let refreshed = registry
                .refresh(&at(degraded, 3), &state, &recorder, false, None)
                .await;
            assert_eq!(refreshed.is_err(), publish_fails);
            assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);

            registry
                .refresh(&at(without_preset(), 4), &state, &recorder, false, None)
                .await
                .unwrap();
            assert!(
                !removed(&recorder.events.lock().await),
                "one readable list after the unreadable one removes nothing"
            );
            registry
                .refresh(&at(without_preset(), 5), &state, &recorder, false, None)
                .await
                .unwrap();
            assert!(
                removed(&recorder.events.lock().await),
                "two readable lists still remove what both leave out"
            );
        }
    }

    #[test]
    fn a_held_entity_keeps_its_commands_without_making_the_list_a_guess() {
        let list = held(
            entities(&[("switch", json!({"command_topic": "gv2mqtt/switch/x"}))]),
            "light",
            json!({"command_topic": "gv2mqtt/light/x"}),
        );
        assert!(!list.is_complete(), "nothing may be removed");
        assert!(
            list.lists_every_readable_command(),
            "commands are still checked against what was read"
        );
        assert_eq!(list.held_len(), 1);
        assert_eq!(list.len(), 1, "a held entity is not announced");
        assert_eq!(
            list.command_topics().unwrap(),
            HashSet::from([
                "gv2mqtt/switch/x".to_string(),
                "gv2mqtt/light/x".to_string()
            ])
        );
    }

    /// The list as built after the given device-list refresh.
    fn at(mut list: EntityList, refresh: u64) -> EntityList {
        list.set_device_list_refresh(Some(refresh));
        list
    }

    #[tokio::test]
    async fn a_control_left_out_of_one_device_list_is_kept() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = || entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": 2}))]);
        let without_preset = || entities(&[("fan", json!({"a": 1}))]);
        registry
            .refresh(&at(full(), 1), &state, &recorder, false, None)
            .await
            .unwrap();
        // Refresh 2 leaves the preset out. State updates enumerate the same
        // list again, which is not a new device list.
        for _ in 0..3 {
            registry
                .refresh(&at(without_preset(), 2), &state, &recorder, false, None)
                .await
                .unwrap();
        }
        assert!(registry.has_pending_removal("gv2mqtt-fixture").await);
        // Refresh 3 lists it again: nothing was removed or resent.
        registry
            .refresh(&at(full(), 3), &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 2);
        assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);

        // Left out of two device lists in a row, it is removed.
        for refresh in [4, 5] {
            registry
                .refresh(
                    &at(without_preset(), refresh),
                    &state,
                    &recorder,
                    false,
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            recorder.events.lock().await.last().unwrap(),
            &(
                "homeassistant/fan/preset/config".to_string(),
                Value::Null,
                false
            )
        );
        assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);
    }

    /// A list an earlier version cached has no fetch time. Served during an
    /// outage, it must not count as the first of two lists leaving a control
    /// out, or the next real list would remove it.
    #[tokio::test]
    async fn a_legacy_cached_list_neither_starts_nor_confirms_a_removal() {
        use crate::platform_api::LEGACY_DEVICE_LIST_FETCHED_AT_MS as LEGACY;
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = || entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": 2}))]);
        let without_preset = || entities(&[("fan", json!({"a": 1}))]);
        let preset_removed = |events: &[(String, Value, bool)]| {
            events
                .iter()
                .any(|(topic, payload, _)| topic.ends_with("/preset/config") && payload.is_null())
        };
        registry
            .refresh(&at(full(), 5), &state, &recorder, false, None)
            .await
            .unwrap();
        registry
            .refresh(
                &at(without_preset(), LEGACY),
                &state,
                &recorder,
                false,
                None,
            )
            .await
            .unwrap();
        assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);
        // The first real list to leave it out only starts the removal.
        registry
            .refresh(&at(without_preset(), 6), &state, &recorder, false, None)
            .await
            .unwrap();
        assert!(!preset_removed(&recorder.events.lock().await));
        assert!(registry.has_pending_removal("gv2mqtt-fixture").await);
        // A legacy list cannot confirm it either.
        registry
            .refresh(
                &at(without_preset(), LEGACY),
                &state,
                &recorder,
                false,
                None,
            )
            .await
            .unwrap();
        assert!(!preset_removed(&recorder.events.lock().await));
        registry
            .refresh(&at(without_preset(), 7), &state, &recorder, false, None)
            .await
            .unwrap();
        assert!(preset_removed(&recorder.events.lock().await));
    }

    /// Home Assistant subscribes to the non-retained availability topic when
    /// a config arrives, so an entity announced after registration stays
    /// unavailable unless the bridge says it is online again.
    #[tokio::test]
    async fn announcing_a_config_after_registration_marks_the_bridge_online() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let announced = || recorder.announced.load(Ordering::SeqCst);
        let one = || entities(&[("fan", json!({"a": 1}))]);
        let two = || entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": 2}))]);

        // Registration marks the bridge online itself, after its delay.
        registry
            .refresh(&one(), &state, &recorder, true, None)
            .await
            .unwrap();
        assert_eq!(announced(), 0);
        // Nothing new: nothing to announce.
        registry
            .refresh(&one(), &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(announced(), 0);
        // A control that appears later is followed by "online".
        registry
            .refresh(&two(), &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(announced(), 1);

        // A pass that announces one config and then fails still marks the
        // bridge online, because the announced one would not be resent.
        let three = || {
            entities(&[
                ("fan", json!({"a": 2})),
                ("preset", json!({"b": 2})),
                ("speed", json!({"c": 3})),
            ])
        };
        *recorder.fail_id.lock().await = Some("speed".to_string());
        assert!(registry
            .refresh(&three(), &state, &recorder, false, None)
            .await
            .is_err());
        assert_eq!(announced(), 2);
    }

    #[tokio::test]
    async fn a_forced_pass_keeps_then_completes_a_pending_removal() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = || entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": 2}))]);
        let without_preset = || entities(&[("fan", json!({"a": 1}))]);
        let preset_removed = |events: &[(String, Value, bool)]| {
            events
                .iter()
                .any(|(topic, payload, _)| topic.ends_with("/preset/config") && payload.is_null())
        };
        registry
            .refresh(&at(full(), 1), &state, &recorder, false, None)
            .await
            .unwrap();
        registry
            .refresh(&at(without_preset(), 2), &state, &recorder, false, None)
            .await
            .unwrap();
        // Home Assistant restarts before a later list: the forced pass
        // resends the fan and keeps the preset pending.
        registry
            .refresh(&at(without_preset(), 2), &state, &recorder, true, None)
            .await
            .unwrap();
        assert!(!preset_removed(&recorder.events.lock().await));
        assert!(registry.has_pending_removal("gv2mqtt-fixture").await);

        // A forced pass from a later list completes the removal.
        registry
            .refresh(&at(without_preset(), 3), &state, &recorder, true, None)
            .await
            .unwrap();
        assert!(preset_removed(&recorder.events.lock().await));
        assert!(!registry.has_pending_removal("gv2mqtt-fixture").await);
    }

    #[tokio::test]
    async fn a_failed_pass_that_lists_a_control_again_clears_its_mark() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = |b: i64| entities(&[("fan", json!({"a": 1})), ("preset", json!({"b": b}))]);
        let without_preset = || entities(&[("fan", json!({"a": 1}))]);
        registry
            .refresh(&at(full(2), 1), &state, &recorder, false, None)
            .await
            .unwrap();
        registry
            .refresh(&at(without_preset(), 2), &state, &recorder, false, None)
            .await
            .unwrap();
        // The list that brings the preset back fails to publish its change.
        *recorder.fail_id.lock().await = Some("preset".to_string());
        assert!(registry
            .refresh(&at(full(3), 3), &state, &recorder, false, None)
            .await
            .is_err());
        *recorder.fail_id.lock().await = None;
        // One more omission is the first in a row, not the second.
        registry
            .refresh(&at(without_preset(), 4), &state, &recorder, false, None)
            .await
            .unwrap();
        assert!(recorder
            .events
            .lock()
            .await
            .iter()
            .all(|event| event.1 != Value::Null));
    }

    #[tokio::test]
    async fn discovery_changes_publish_once_and_registration_forces_a_resend() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[(
            "fan",
            json!({"speed_range_max": 3, "preset_modes": ["Sleep", "Turbo"]}),
        )]);
        registry
            .refresh(&original, &state, &recorder, true, None)
            .await
            .unwrap();
        registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 1);

        let changed = entities(&[(
            "fan",
            json!({"speed_range_max": 2, "preset_modes": ["Sleep"]}),
        )]);
        registry
            .refresh(&changed, &state, &recorder, false, None)
            .await
            .unwrap();
        registry
            .refresh(&changed, &state, &recorder, false, None)
            .await
            .unwrap();
        registry
            .refresh(&changed, &state, &recorder, true, None)
            .await
            .unwrap();
        let events = recorder.events.lock().await;
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].1["speed_range_max"], 2);
        assert_eq!(events[1].1["preset_modes"], json!(["Sleep"]));
        assert_eq!(
            events.iter().map(|event| event.2).collect::<Vec<_>>(),
            [true, false, true]
        );
    }

    #[tokio::test]
    async fn removed_discovery_topics_are_cleared_including_an_empty_device() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[
            (
                "fan",
                json!({"command_topic":"gv2mqtt/fan/fixture/command"}),
            ),
            (
                "preset",
                json!({"command_topic":"gv2mqtt/fixture/set-work-mode"}),
            ),
        ]);
        registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .unwrap();
        let remaining = || {
            entities(&[(
                "fan",
                json!({"command_topic":"gv2mqtt/fan/fixture/command"}),
            )])
        };
        for refresh in [1, 2] {
            registry
                .refresh(&at(remaining(), refresh), &state, &recorder, false, None)
                .await
                .unwrap();
        }
        for refresh in [2, 3] {
            registry
                .refresh(
                    &at(EntityList::new(), refresh),
                    &state,
                    &recorder,
                    false,
                    Some("gv2mqtt-fixture"),
                )
                .await
                .unwrap();
        }
        let events = recorder.events.lock().await;
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[2],
            (
                "homeassistant/fan/preset/config".to_string(),
                Value::Null,
                false
            )
        );
        assert_eq!(
            events[3],
            (
                "homeassistant/fan/fan/config".to_string(),
                Value::Null,
                false
            )
        );
    }

    #[tokio::test]
    async fn incomplete_lists_keep_existing_discovery_until_a_full_refresh() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[("service", json!({"a": 1})), ("scene", json!({"b": 2}))]);
        registry
            .refresh(&original, &state, &recorder, true, None)
            .await
            .unwrap();
        // A failed scene fetch leaves only the service entity in the list.
        let mut partial = entities(&[("service", json!({"a": 1}))]);
        partial.mark_incomplete();
        registry
            .refresh(&partial, &state, &recorder, true, None)
            .await
            .unwrap();
        assert!(recorder
            .events
            .lock()
            .await
            .iter()
            .all(|event| event.1 != Value::Null));

        // Like the service device's own list, this one does not come from a
        // Govee device list, so one complete pass removes the scene.
        let complete = entities(&[("service", json!({"a": 1}))]);
        registry
            .refresh(&complete, &state, &recorder, false, None)
            .await
            .unwrap();
        let events = recorder.events.lock().await;
        assert_eq!(
            events.last().unwrap(),
            &(
                "homeassistant/fan/scene/config".to_string(),
                Value::Null,
                false
            )
        );
    }

    #[tokio::test]
    async fn state_only_entities_keep_their_published_config() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[("service", json!({"a": 1})), ("light", json!({"fx": [1]}))]);
        registry
            .refresh(&original, &state, &recorder, true, None)
            .await
            .unwrap();
        let published = recorder.events.lock().await.len();

        // The light's effects could not be loaded: it stays for state updates,
        // with a payload that would otherwise replace the published one.
        let mut partial = entities(&[("service", json!({"a": 1}))]);
        partial.add_state_only(ConfigEntity(DiscoveryConfig {
            integration: "fan",
            unique_id: "light".to_string(),
            device_id: "gv2mqtt-fixture".to_string(),
            payload: json!({"fx": []}),
        }));
        assert!(!partial.is_complete());
        assert_eq!(partial.len(), 2);
        registry
            .refresh(&partial, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), published);

        // Home Assistant restarts while the lookup still fails: the forced
        // registration announces the light without effects, so it does not
        // go missing, and once scenes load again the full config is sent.
        registry
            .refresh(&partial, &state, &recorder, true, None)
            .await
            .unwrap();
        assert!(recorder.events.lock().await.contains(&(
            "homeassistant/fan/light/config".to_string(),
            json!({"fx": []}),
            true
        )));
        registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(
            recorder.events.lock().await.last().unwrap(),
            &(
                "homeassistant/fan/light/config".to_string(),
                json!({"fx": [1]}),
                false
            )
        );
    }

    #[tokio::test]
    async fn a_state_only_entity_home_assistant_never_saw_is_announced_once() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let mut list = EntityList::new();
        list.add_state_only(ConfigEntity(DiscoveryConfig {
            integration: "fan",
            unique_id: "light".to_string(),
            device_id: "gv2mqtt-fixture".to_string(),
            payload: json!({"fx": []}),
        }));
        for _ in 0..2 {
            registry
                .refresh(&list, &state, &recorder, false, None)
                .await
                .unwrap();
        }
        assert_eq!(
            *recorder.events.lock().await,
            [(
                "homeassistant/fan/light/config".to_string(),
                json!({"fx": []}),
                false
            )]
        );
    }

    #[tokio::test]
    async fn a_device_marked_stale_resends_its_configs_on_the_next_pass() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let list = entities(&[("service", json!({"a": 1}))]);
        registry
            .refresh(&list, &state, &recorder, true, None)
            .await
            .unwrap();
        // A forced registration whose enumeration failed after Home
        // Assistant restarted.
        registry.mark_stale("gv2mqtt-fixture").await;
        registry
            .refresh(&list, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn a_degraded_entity_is_resent_after_a_failed_forced_pass() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let full = entities(&[("service", json!({"a": 1})), ("light", json!({"fx": [1]}))]);
        registry
            .refresh(&full, &state, &recorder, false, None)
            .await
            .unwrap();
        let mut degraded = entities(&[("service", json!({"a": 1}))]);
        degraded.add_state_only(ConfigEntity(DiscoveryConfig {
            integration: "fan",
            unique_id: "light".to_string(),
            device_id: "gv2mqtt-fixture".to_string(),
            payload: json!({"fx": []}),
        }));
        recorder.fail_next.store(true, Ordering::SeqCst);
        assert!(registry
            .refresh(&degraded, &state, &recorder, true, None)
            .await
            .is_err());
        let before = recorder.events.lock().await.len();
        registry
            .refresh(&degraded, &state, &recorder, false, None)
            .await
            .unwrap();
        assert!(recorder.events.lock().await[before..]
            .iter()
            .any(|event| event.0 == "homeassistant/fan/light/config"));

        // A changed degraded config, a renamed device for example, is sent.
        let before = recorder.events.lock().await.len();
        let mut renamed = entities(&[("service", json!({"a": 1}))]);
        renamed.add_state_only(ConfigEntity(DiscoveryConfig {
            integration: "fan",
            unique_id: "light".to_string(),
            device_id: "gv2mqtt-fixture".to_string(),
            payload: json!({"fx": [], "name": "new"}),
        }));
        registry
            .refresh(&renamed, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), before + 1);
    }

    #[tokio::test]
    async fn failed_forced_registration_resends_on_the_next_pass() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let list = entities(&[("service", json!({"a": 1})), ("scene", json!({"b": 2}))]);
        registry
            .refresh(&list, &state, &recorder, true, None)
            .await
            .unwrap();

        // Home Assistant restarts and the first publish of the forced
        // registration fails, so neither config is re-announced.
        recorder.fail_next.store(true, Ordering::SeqCst);
        assert!(registry
            .refresh(&list, &state, &recorder, true, None)
            .await
            .is_err());
        let before = recorder.events.lock().await.len();
        registry
            .refresh(&list, &state, &recorder, false, None)
            .await
            .unwrap();
        let events = recorder.events.lock().await;
        let resent: Vec<_> = events[before..].iter().map(|e| e.0.as_str()).collect();
        assert_eq!(
            resent,
            [
                "homeassistant/fan/service/config",
                "homeassistant/fan/scene/config"
            ]
        );
    }

    #[tokio::test]
    async fn state_only_changes_on_a_real_purifier_resend_no_discovery() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
        let info: crate::platform_api::HttpDeviceInfo =
            serde_json::from_value(fixture["data"][0].clone()).unwrap();
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        state
            .device_mut(&info.sku, &info.device)
            .await
            .set_http_device_info(info.clone());
        let enumerate = || async {
            let device = state.device_by_id(&info.device).await.unwrap();
            let mut entities = EntityList::new();
            crate::hass_mqtt::enumerator::enumerate_command_entities_for_device(
                &device,
                &state,
                &mut entities,
            )
            .await
            .unwrap();
            entities
        };
        let first = enumerate().await;
        assert!(first.len() > 3);
        registry
            .refresh(&first, &state, &recorder, false, None)
            .await
            .unwrap();
        let published = recorder.events.lock().await.len();
        assert_eq!(published, first.len());

        for on in [true, false] {
            state
                .device_mut(&info.sku, &info.device)
                .await
                .set_iot_device_status(crate::lan_api::DeviceStatus {
                    on,
                    ..Default::default()
                });
            let next = enumerate().await;
            registry
                .refresh(&next, &state, &recorder, false, None)
                .await
                .unwrap();
        }
        assert_eq!(recorder.events.lock().await.len(), published);
    }

    #[tokio::test]
    async fn failed_discovery_publications_and_removals_remain_retryable() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[("fan", json!({"speed_range_max": 3}))]);
        recorder.fail_next.store(true, Ordering::SeqCst);
        assert!(registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .is_err());
        registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 1);

        // The first list that leaves the fan out only marks it.
        registry
            .refresh(
                &at(EntityList::new(), 1),
                &state,
                &recorder,
                false,
                Some("gv2mqtt-fixture"),
            )
            .await
            .unwrap();
        recorder.fail_next.store(true, Ordering::SeqCst);
        assert!(registry
            .refresh(
                &at(EntityList::new(), 2),
                &state,
                &recorder,
                false,
                Some("gv2mqtt-fixture")
            )
            .await
            .is_err());
        registry
            .refresh(
                &at(EntityList::new(), 2),
                &state,
                &recorder,
                false,
                Some("gv2mqtt-fixture"),
            )
            .await
            .unwrap();
        assert_eq!(recorder.events.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn partial_publication_is_remembered_for_removal_after_metadata_reverts() {
        let registry = DiscoveryRegistry::default();
        let recorder = Recorder::default();
        let state = state().await;
        let original = entities(&[("A", json!({"speed_range_max": 3}))]);
        registry
            .refresh(&original, &state, &recorder, false, None)
            .await
            .unwrap();
        let expanded = entities(&[
            ("A", json!({"speed_range_max": 3})),
            ("B", json!({"preset_modes": ["Sleep"]})),
            ("C", json!({"preset_modes": ["Turbo"]})),
        ]);
        *recorder.fail_id.lock().await = Some("C".to_string());
        assert!(registry
            .refresh(&expanded, &state, &recorder, false, None)
            .await
            .is_err());
        *recorder.fail_id.lock().await = None;
        for refresh in [1, 2] {
            let original = entities(&[("A", json!({"speed_range_max": 3}))]);
            registry
                .refresh(&at(original, refresh), &state, &recorder, false, None)
                .await
                .unwrap();
        }
        let events = recorder.events.lock().await;
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].0, "homeassistant/fan/B/config");
        assert_eq!(
            events[2],
            ("homeassistant/fan/B/config".to_string(), Value::Null, false)
        );
    }

    #[tokio::test]
    async fn discovery_serialization_does_not_block_other_device_permits() {
        let registry = Arc::new(DiscoveryRegistry::default());
        let first = registry.acquire("one").await;
        let waiting_registry = registry.clone();
        let waiter = tokio::spawn(async move { waiting_registry.acquire("one").await });
        tokio::task::yield_now().await;
        let other =
            tokio::time::timeout(std::time::Duration::from_secs(1), registry.acquire("two"))
                .await
                .unwrap();
        assert!(!waiter.is_finished());
        drop(other);
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_queued_refresh_reads_metadata_after_its_permit_is_granted() {
        let registry = Arc::new(DiscoveryRegistry::default());
        let state = state().await;
        let device_id = "AA:BB:CC:DD:EE:FF:11:22";
        {
            let mut device = state.device_mut("H7124", device_id).await;
            let fixture: Value =
                serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
            device
                .set_http_device_info(serde_json::from_value(fixture["data"][0].clone()).unwrap());
        }
        let first = registry.acquire("gv2mqtt-fixture").await;
        let pending_registry = registry.clone();
        let pending_state = state.clone();
        let waiter = tokio::spawn(async move {
            pending_registry
                .current_device(&pending_state, "gv2mqtt-fixture", device_id)
                .await
        });
        tokio::task::yield_now().await;
        {
            let mut device = state.device_mut("H7124", device_id).await;
            device.http_device_info.as_mut().unwrap().device_name = "Updated appliance".to_string();
        }
        drop(first);
        let (_permit, device) = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(device.unwrap().name(), "Updated appliance");
    }

    #[test]
    fn command_inventory_uses_only_actual_serialized_command_fields() {
        let list = entities(&[(
            "fan",
            json!({
                "command_topic": "gv2mqtt/fan/fixture/command",
                "percentage_command_topic": "gv2mqtt/fan/fixture/set-percentage",
                "preset_mode_command_topic": "gv2mqtt/fixture/set-work-mode",
                "state_topic": "gv2mqtt/fan/fixture/state",
                "oscillation_command_topic": null
            }),
        )]);
        assert_eq!(
            list.command_topics().unwrap(),
            HashSet::from([
                "gv2mqtt/fan/fixture/command".to_string(),
                "gv2mqtt/fan/fixture/set-percentage".to_string(),
                "gv2mqtt/fixture/set-work-mode".to_string()
            ])
        );
    }
}
