use crate::hass_mqtt::base::EntityConfig;
use crate::hass_mqtt::command_routes::CommandTopic;
use crate::hass_mqtt::instance::{
    discovery_config, publish_entity_config, DiscoveryConfig, EntityInstance,
};
use crate::service::hass::HassClient;
use crate::service::state::StateHandle;
use async_trait::async_trait;
use serde::Serialize;

#[derive(Serialize, Clone, Debug)]
pub struct SceneConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    pub command_topic: CommandTopic,
    pub payload_on: String,
}

impl SceneConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("scene", state, client, &self.base, self).await
    }
}

#[async_trait]
impl EntityInstance for SceneConfig {
    fn discovery_config(&self) -> anyhow::Result<DiscoveryConfig> {
        discovery_config("scene", &self.base, &self)
    }

    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.publish(state, client).await
    }

    async fn notify_state(&self, _client: &HassClient) -> anyhow::Result<()> {
        // Scenes have no state
        Ok(())
    }
}
