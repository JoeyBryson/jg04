use anyhow::Result;
use iroh::{EndpointId, endpoint::presets};
use iroh_gossip::proto::TopicId;
use tokio::runtime::Runtime;

use crate::database::client::DbClient;
use crate::ffi_error::FfiError;
use crate::network::NetworkStatusListener;
use crate::network::NwChatMember;
use crate::ui::UiNetworkStatus;

use crate::network::application::NwService;

/// Synchronous facade and runtime owner for the networking layer. Async
/// application work is run on its retained runtime through [`NwService`].
pub struct NwCore {
    // Retained to keep networking tasks spawned on this runtime alive.
    runtime: Runtime,
    service: NwService,
    is_shutdown: bool,
}

impl NwCore {
    pub fn spawn(db_client: DbClient, preset: impl presets::Preset) -> Result<Self> {
        let runtime = Runtime::new()?;
        let service = runtime.block_on(NwService::spawn(db_client, preset))?;

        Ok(Self {
            runtime,
            service,
            is_shutdown: false,
        })
    }

    pub fn send_message(&self, content: String, topic_id: TopicId) -> Result<(), FfiError> {
        self.runtime
            .block_on(self.service.send_message(topic_id, content))
            .map_err(FfiError::from)
    }

    pub fn create_chat(
        &self,
        members: Vec<NwChatMember>,
        name: Option<String>,
    ) -> Result<String, FfiError> {
        self.runtime
            .block_on(self.service.create_chat(members, name))
            .map_err(FfiError::from)
    }

    pub fn sync_with_peer(&self, topic_id: TopicId, peer: EndpointId) -> Result<(), FfiError> {
        self.runtime
            .block_on(self.service.sync_with_peer(topic_id, peer))
            .map_err(FfiError::from)
    }

    pub fn notify_network_change(&self) {
        self.runtime.block_on(self.service.network_change());
    }

    pub fn network_status(&self) -> UiNetworkStatus {
        self.service.network_status()
    }

    pub fn register_network_status_listener(
        &self,
        listener: Box<dyn NetworkStatusListener>,
    ) -> Result<(), FfiError> {
        self.runtime
            .block_on(self.service.register_network_status_listener(listener))
            .map_err(FfiError::from)
    }

    pub fn shutdown(&mut self) {
        if self.is_shutdown {
            return;
        }

        if let Err(error) = self.runtime.block_on(self.service.shutdown()) {
            tracing::warn!(error = %error, "graceful shutdown failed");
        }
        self.is_shutdown = true;
    }
}

impl Drop for NwCore {
    fn drop(&mut self) {
        self.shutdown();
    }
}
