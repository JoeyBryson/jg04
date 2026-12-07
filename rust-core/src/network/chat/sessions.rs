use std::collections::HashMap;

use anyhow::{Result, anyhow};
use iroh_gossip::net::Gossip;
use iroh_gossip::proto::TopicId;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;

use super::session::ChatSession;
use crate::network::MessageDraft;
use crate::network::persistence::SessionManagerStore;
use crate::network::status::NetworkStatusHandle;
use crate::network::sync::SyncHandle;
use crate::network::{NwChat, NwChatMember, NwChatMemberStatus, short_topic_id};

#[derive(Clone, Debug)]
/// Cloneable command handle for the actor that owns all active chat sessions.
pub struct ChatSessionsHandle {
    sender: mpsc::Sender<ChatSessionCommand>,
}

enum ChatSessionCommand {
    AddChat {
        chat: NwChat,
        reply: oneshot::Sender<Result<()>>,
    },
    CreateChat {
        members: Vec<NwChatMember>,
        name: Option<String>,
        reply: oneshot::Sender<Result<TopicId>>,
    },
    SendMessage {
        topic_id: TopicId,
        message_data: MessageDraft,
        reply: oneshot::Sender<Result<()>>,
    },
    RefreshPeers {
        topic_id: Option<TopicId>,
        reply: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<()>>,
    },
}

impl ChatSessionsHandle {
    pub async fn spawn(
        gossip: Gossip,
        store: SessionManagerStore,
        sync_scheduler: SyncHandle,
        status: NetworkStatusHandle,
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::channel(32);

        let mut sessions = HashMap::new();
        for chat in store.chats().await? {
            Self::add_chat_session(
                &mut sessions,
                chat,
                &store,
                &gossip,
                sync_scheduler.clone(),
                &status,
            )
            .await?;
        }

        tokio::spawn(
            Self::command_loop(receiver, sessions, gossip, store, sync_scheduler, status)
                .instrument(tracing::Span::current()),
        );

        Ok(Self { sender })
    }

    pub async fn request_add_chat(&self, chat: NwChat) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(ChatSessionCommand::AddChat { chat, reply })
            .await?;

        receiver.await?
    }

    pub async fn request_create_chat(
        &self,
        members: Vec<NwChatMember>,
        name: Option<String>,
    ) -> Result<TopicId> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(ChatSessionCommand::CreateChat {
                members,
                name,
                reply,
            })
            .await?;

        receiver.await?
    }

    pub async fn request_send_message(
        &self,
        topic_id: TopicId,
        message_data: MessageDraft,
    ) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(ChatSessionCommand::SendMessage {
                topic_id,
                message_data,
                reply,
            })
            .await?;

        let result = receiver.await?;

        if let Err(error) = &result {
            tracing::warn!(error = %error, "send request failed");
        }

        result
    }

    pub(in crate::network) async fn request_refresh_peers(
        &self,
        topic_id: Option<TopicId>,
    ) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(ChatSessionCommand::RefreshPeers { topic_id, reply })
            .await?;

        receiver.await?
    }

    pub(in crate::network) async fn shutdown(&self) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(ChatSessionCommand::Shutdown { reply })
            .await
            .map_err(|_| anyhow!("chat session actor stopped before shutdown request"))?;

        receiver
            .await
            .map_err(|_| anyhow!("chat session actor stopped during shutdown"))?
    }

    async fn save_chat_and_start_session(
        sessions: &mut HashMap<TopicId, ChatSession>,
        mut chat: NwChat,
        store: &SessionManagerStore,
        gossip: &Gossip,
        sync_scheduler: &SyncHandle,
        status: &NetworkStatusHandle,
    ) -> Result<()> {
        if sessions.contains_key(&chat.topic_id) {
            return Ok(());
        }

        let local_endpoint_id = store.profile().contact.endpoint_id;
        let local_member = chat
            .members
            .iter_mut()
            .find(|member| member.contact.endpoint_id == local_endpoint_id)
            .ok_or_else(|| anyhow!("invited chat does not include the local user"))?;
        local_member.status = NwChatMemberStatus::Joined;

        store.save_chat(chat.clone()).await?;

        Self::add_chat_session(
            sessions,
            chat,
            store,
            gossip,
            sync_scheduler.clone(),
            status,
        )
        .await
    }

    async fn add_chat_session(
        sessions: &mut HashMap<TopicId, ChatSession>,
        chat: NwChat,
        store: &SessionManagerStore,
        gossip: &Gossip,
        sync_scheduler: SyncHandle,
        status: &NetworkStatusHandle,
    ) -> Result<()> {
        let topic_id = chat.topic_id;

        if sessions.contains_key(&topic_id) {
            return Err(anyhow!("chat already in sessions"));
        }

        let session =
            ChatSession::spawn(store.spawn_session_store(chat), gossip, sync_scheduler).await?;

        sessions.insert(topic_id, session);
        publish_session_count(status, sessions.len()).await;

        tracing::info!(topic_id = %short_topic_id(&topic_id), "chat session started");

        Ok(())
    }

    async fn command_loop(
        mut receiver: mpsc::Receiver<ChatSessionCommand>,
        mut sessions: HashMap<TopicId, ChatSession>,
        gossip: Gossip,
        store: SessionManagerStore,
        sync_scheduler: SyncHandle,
        status: NetworkStatusHandle,
    ) {
        let mut network_status = status.subscribe();
        let mut previous_connectivity = connectivity_snapshot(&network_status.borrow());

        loop {
            let command = tokio::select! {
                command = receiver.recv() => command,
                changed = network_status.changed() => {
                    if changed.is_err() {
                        tracing::warn!("network status watcher stopped");
                        continue;
                    }

                    let current = connectivity_snapshot(&network_status.borrow_and_update());
                    let refresh_peers =
                        should_refresh_peers(previous_connectivity, current);
                    previous_connectivity = current;

                    if refresh_peers {
                        tracing::info!(
                            relay_connected = current.relay_connected,
                            relay_addresses = current.relay_addresses,
                            direct_addresses = current.direct_addresses,
                            "network connectivity changed; refreshing gossip peers"
                        );
                        if let Err(error) =
                            Self::refresh_session_peers(&sessions, &store, None).await
                        {
                            tracing::warn!(
                                %error,
                                "gossip peer refresh after connectivity change failed"
                            );
                        }
                    }
                    continue;
                }
            };
            let Some(command) = command else {
                break;
            };

            match command {
                ChatSessionCommand::AddChat { chat, reply } => {
                    let result = Self::save_chat_and_start_session(
                        &mut sessions,
                        chat,
                        &store,
                        &gossip,
                        &sync_scheduler,
                        &status,
                    )
                    .await;

                    let _ = reply.send(result);
                }

                ChatSessionCommand::CreateChat {
                    members,
                    name,
                    reply,
                } => {
                    let result = Self::create_chat_and_start_session(
                        &mut sessions,
                        members,
                        name,
                        &store,
                        &gossip,
                        &sync_scheduler,
                        &status,
                    )
                    .await;

                    let _ = reply.send(result);
                }

                ChatSessionCommand::SendMessage {
                    topic_id,
                    message_data,
                    reply,
                } => {
                    let result = match sessions.get(&topic_id) {
                        Some(session) => session.send(message_data).await,
                        None => Err(anyhow!(
                            "no active chat session for topic ID: {}",
                            short_topic_id(&topic_id)
                        )),
                    };

                    if let Err(error) = &result {
                        tracing::warn!(topic_id = %short_topic_id(&topic_id), error = %error, "send failed");
                    }

                    let _ = reply.send(result);
                }

                ChatSessionCommand::RefreshPeers { topic_id, reply } => {
                    let result = Self::refresh_session_peers(&sessions, &store, topic_id).await;

                    let _ = reply.send(result);
                }

                ChatSessionCommand::Shutdown { reply } => {
                    sessions.clear();
                    publish_session_count(&status, 0).await;
                    let _ = reply.send(Ok(()));
                    return;
                }
            }
        }

        sessions.clear();
        publish_session_count(&status, 0).await;
    }

    async fn refresh_session_peers(
        sessions: &HashMap<TopicId, ChatSession>,
        store: &SessionManagerStore,
        topic_id: Option<TopicId>,
    ) -> Result<()> {
        let chats = store.chats().await?;

        for chat in chats {
            if topic_id.is_some_and(|requested| requested != chat.topic_id) {
                continue;
            }

            let session = sessions
                .get(&chat.topic_id)
                .ok_or_else(|| anyhow!("no active chat session for persisted topic ID"))?;
            session.refresh_peers(&chat.members).await?;
        }

        Ok(())
    }

    async fn create_chat_and_start_session(
        sessions: &mut HashMap<TopicId, ChatSession>,
        mut members: Vec<NwChatMember>,
        name: Option<String>,
        store: &SessionManagerStore,
        gossip: &Gossip,
        sync_scheduler: &SyncHandle,
        status: &NetworkStatusHandle,
    ) -> Result<TopicId> {
        members.push(NwChatMember {
            contact: store.profile().contact.clone(),
            status: NwChatMemberStatus::Joined,
        });

        let topic_id = TopicId::from_bytes(rand::random());
        let chat = NwChat {
            name,
            members,
            topic_id,
        };

        tracing::info!(topic_id = %short_topic_id(&topic_id), "creating chat session");

        Self::save_chat_and_start_session(sessions, chat, store, gossip, sync_scheduler, status)
            .await?;
        Ok(topic_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConnectivitySnapshot {
    relay_connected: bool,
    relay_addresses: u32,
    direct_addresses: u32,
}

fn connectivity_snapshot(status: &crate::ui::UiNetworkStatus) -> ConnectivitySnapshot {
    let relay_connected = status.relay.as_ref().is_some_and(|relay| relay.connected);
    ConnectivitySnapshot {
        relay_connected,
        relay_addresses: status.relay_address_count,
        direct_addresses: status.direct_address_count,
    }
}

fn should_refresh_peers(previous: ConnectivitySnapshot, current: ConnectivitySnapshot) -> bool {
    let previous_had_addresses = previous.relay_addresses > 0 || previous.direct_addresses > 0;
    let current_has_addresses = current.relay_addresses > 0 || current.direct_addresses > 0;
    let address_set_changed = previous.relay_addresses != current.relay_addresses
        || previous.direct_addresses != current.direct_addresses;

    (!previous.relay_connected && current.relay_connected)
        || (!previous_had_addresses && current_has_addresses)
        || (previous.relay_connected && current.relay_connected && address_set_changed)
}

async fn publish_session_count(status: &NetworkStatusHandle, count: usize) {
    let count = match u32::try_from(count) {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(%error, "failed to convert active gossip session count");
            return;
        }
    };

    if let Err(error) = status.set_gossip_session_count(count).await {
        tracing::warn!(%error, "failed to publish gossip session count");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::presets;
    use iroh::{Endpoint, SecretKey};

    use crate::database::manager::DbManager;
    use crate::network::persistence::SyncStore;
    use crate::network::sync::SyncInitiator;
    use crate::network::{NwContact, NwProfile};

    #[test]
    fn connectivity_recovery_triggers_peer_refresh_without_polling() {
        let offline = ConnectivitySnapshot {
            relay_connected: false,
            relay_addresses: 0,
            direct_addresses: 0,
        };
        let direct_only = ConnectivitySnapshot {
            direct_addresses: 1,
            ..offline
        };
        let relay_online = ConnectivitySnapshot {
            relay_connected: true,
            relay_addresses: 1,
            ..direct_only
        };

        assert!(should_refresh_peers(offline, direct_only));
        assert!(should_refresh_peers(direct_only, relay_online));
        assert!(!should_refresh_peers(relay_online, relay_online));
    }

    #[test]
    fn connectivity_loss_does_not_redial_stale_addresses() {
        let online = ConnectivitySnapshot {
            relay_connected: true,
            relay_addresses: 1,
            direct_addresses: 2,
        };
        let disconnected_with_stale_addresses = ConnectivitySnapshot {
            relay_connected: false,
            ..online
        };

        assert!(!should_refresh_peers(
            online,
            disconnected_with_stale_addresses
        ));
    }

    #[tokio::test]
    async fn status_publication_failure_is_non_fatal() -> Result<()> {
        let status = NetworkStatusHandle::spawn_without_endpoint();
        status.shutdown().await?;

        publish_session_count(&status, 1).await;

        assert_eq!(status.snapshot().gossip_session_count, 0);
        Ok(())
    }

    #[test]
    fn failed_subscription_does_not_increment_count() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let db = DbManager::spawn(
            temp_dir
                .path()
                .join("app.db")
                .to_string_lossy()
                .into_owned(),
        )?;
        let client = db.spawn_client_raw();
        let secret_key = SecretKey::from_bytes(&[1; 32]);
        let contact = NwContact {
            name: "Alice".to_owned(),
            endpoint_id: secret_key.public(),
        };
        let profile = NwProfile {
            secret_key: secret_key.clone(),
            contact: contact.clone(),
        };
        client.set_profile(profile)?;
        let runtime = tokio::runtime::Runtime::new()?;

        runtime.block_on(async move {
            let endpoint = Endpoint::builder(presets::Minimal)
                .secret_key(secret_key)
                .bind()
                .await?;
            let gossip = Gossip::builder().spawn(endpoint.clone());
            let sync_scheduler =
                SyncHandle::spawn(SyncInitiator::new(endpoint, SyncStore::new(client.clone())));
            let status = NetworkStatusHandle::spawn_without_endpoint();
            let sessions = ChatSessionsHandle::spawn(
                gossip.clone(),
                SessionManagerStore::new(client).await?,
                sync_scheduler.clone(),
                status.clone(),
            )
            .await?;

            gossip.shutdown().await?;

            let result = sessions
                .request_add_chat(NwChat {
                    name: Some("cannot subscribe".to_owned()),
                    topic_id: TopicId::from_bytes([2; 32]),
                    members: vec![NwChatMember {
                        contact,
                        status: NwChatMemberStatus::Joined,
                    }],
                })
                .await;

            assert!(result.is_err());
            assert_eq!(status.snapshot().gossip_session_count, 0);

            sessions.shutdown().await?;
            sync_scheduler.shutdown().await?;
            status.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        })
    }
}
