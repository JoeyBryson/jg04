use std::time::SystemTime;

use anyhow::Result;
use iroh::Endpoint;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh_gossip::net::Gossip;
use iroh_gossip::proto::TopicId;

use crate::database::client::DbClient;
use crate::network::MessageDraft;
use crate::network::chat::ChatSessionsHandle;
use crate::network::control::{ChatInvitesHandle, ControlProtocol};
use crate::network::persistence::{InviteStore, SessionManagerStore, SyncStore};
use crate::network::status::{NetworkStatusHandle, NetworkStatusListener};
use crate::network::sync::{SyncHandle, SyncInitiator, SyncProtocol};
use crate::network::{CONTROL_ALPN, GOSSIP_MAX_MESSAGE_SIZE, NwChatMember, SYNC_ALPN};
use crate::ui::UiNetworkStatus;

/// Coordinates networking use cases across persisted state, live chat
/// sessions, and invitation delivery.
pub(in crate::network) struct NwService {
    router: Router,
    chat_sessions: ChatSessionsHandle,
    chat_invites: ChatInvitesHandle,
    sync_scheduler: SyncHandle,
    status: NetworkStatusHandle,
}

impl NwService {
    pub(in crate::network) async fn spawn(
        db_client: DbClient,
        preset: impl presets::Preset,
    ) -> Result<Self> {
        let profile = db_client.get_nw_profile_async().await?;

        let endpoint = Endpoint::builder(preset)
            .secret_key(profile.secret_key.clone())
            .alpns(vec![
                CONTROL_ALPN.to_vec(),
                SYNC_ALPN.to_vec(),
                iroh_gossip::ALPN.to_vec(),
            ])
            .bind()
            .await?;

        let status = NetworkStatusHandle::spawn(endpoint.clone());

        let gossip = Gossip::builder()
            .max_message_size(GOSSIP_MAX_MESSAGE_SIZE)
            .spawn(endpoint.clone());
        let sync_store = SyncStore::new(db_client.clone());
        let sync_protocol = SyncProtocol {
            store: sync_store.clone(),
            span: tracing::Span::current(),
        };
        let sync_initiator = SyncInitiator::new(endpoint.clone(), sync_store);
        let sync_scheduler = SyncHandle::spawn(sync_initiator.clone());
        let chat_sessions = ChatSessionsHandle::spawn(
            gossip.clone(),
            SessionManagerStore::new(db_client.clone()).await?,
            sync_scheduler.clone(),
            status.clone(),
        )
        .await?;

        let control_protocol = ControlProtocol {
            chat_sessions: chat_sessions.clone(),
            span: tracing::Span::current(),
        };
        let router = Router::builder(endpoint)
            .accept(CONTROL_ALPN, control_protocol)
            .accept(SYNC_ALPN, sync_protocol)
            .accept(iroh_gossip::ALPN, gossip)
            .spawn();

        let chat_invites = ChatInvitesHandle::spawn(
            router.clone(),
            InviteStore::new(db_client.clone()),
            chat_sessions.clone(),
        )
        .await?;

        Ok(Self {
            router,
            chat_sessions,
            chat_invites,
            sync_scheduler,
            status,
        })
    }

    pub(in crate::network) async fn network_change(&self) {
        tracing::info!("network change received; refreshing endpoint and gossip peers");
        self.router.endpoint().network_change().await;
        if let Err(error) = self.chat_sessions.request_refresh_peers(None).await {
            tracing::warn!(%error, "failed to refresh gossip peers after network change");
        }
    }

    pub(in crate::network) fn network_status(&self) -> UiNetworkStatus {
        self.status.snapshot()
    }

    pub(in crate::network) async fn register_network_status_listener(
        &self,
        listener: Box<dyn NetworkStatusListener>,
    ) -> Result<()> {
        self.status.register_listener(listener).await
    }

    pub(in crate::network) async fn create_chat(
        &self,
        members: Vec<NwChatMember>,
        name: Option<String>,
    ) -> Result<String> {
        let topic_id = self
            .chat_sessions
            .request_create_chat(members, name)
            .await?;

        self.chat_invites.request_invite_delivery().await?;

        Ok(topic_id.to_string())
    }

    pub(in crate::network) async fn send_message(
        &self,
        topic_id: TopicId,
        content: String,
    ) -> Result<()> {
        let sent_at = i64::try_from(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )?;

        let message_data = MessageDraft { content, sent_at };

        self.chat_sessions
            .request_send_message(topic_id, message_data)
            .await?;

        Ok(())
    }

    pub(in crate::network) async fn sync_with_peer(
        &self,
        topic_id: TopicId,
        peer: iroh::EndpointId,
    ) -> Result<()> {
        self.sync_scheduler.trigger(topic_id, peer).await
    }

    pub(in crate::network) async fn shutdown(&mut self) -> Result<()> {
        self.sync_scheduler.shutdown().await?;
        self.chat_sessions.shutdown().await?;
        self.chat_invites.shutdown().await?;
        self.status.shutdown().await
    }
}
