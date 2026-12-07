use crate::network::messaging::{GossipPayload, sign_head_hint, verify_gossip_payload};
use crate::network::persistence::SessionStore;
use crate::network::sync::SyncHandle;
use crate::network::{
    MessageDraft, NwChatMember, NwChatMemberStatus, short_endpoint_id, short_topic_id, sign_message,
};
use futures_lite::StreamExt;
use iroh_gossip::api::Event as GossipEvent;
use iroh_gossip::{
    api::{GossipReceiver, GossipSender},
    net::Gossip,
};
use rand::seq::SliceRandom;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::Instrument;

const MAX_BOOTSTRAP_PEERS: usize = 5;

pub struct ChatSession {
    pub store: Arc<SessionStore>,
    pub sender: GossipSender,
    pub receive_handle: JoinHandle<()>,
}

impl Drop for ChatSession {
    fn drop(&mut self) {
        self.receive_handle.abort();
    }
}

impl ChatSession {
    pub async fn spawn(
        store: SessionStore,
        gossip: &Gossip,
        sync_handle: SyncHandle,
    ) -> anyhow::Result<Self> {
        let store = Arc::new(store);
        let bootstrap_ids = select_bootstrap_peers(
            store.chat().members.as_slice(),
            store.profile().contact.endpoint_id,
        );

        let topic_id = store.topic_id();
        tracing::debug!(
            topic_id = %short_topic_id(&topic_id),
            bootstrap_peers = bootstrap_ids.len(),
            "subscribing to gossip topic"
        );

        let connection = gossip.subscribe(topic_id, bootstrap_ids).await?;
        let (sender, receiver) = connection.split();

        let receive_store = Arc::clone(&store);

        let receive_span = tracing::info_span!("chat_session", topic = %short_topic_id(&topic_id));
        let handle = tokio::spawn(
            async move {
                match receive_loop(receiver, receive_store, sync_handle).await {
                    Ok(()) => {}
                    Err(error) => {
                        tracing::error!(error = %error, "receive loop failed");
                    }
                }
            }
            .instrument(receive_span),
        );

        Ok(ChatSession {
            store,
            sender,
            receive_handle: handle,
        })
    }

    pub async fn send(&self, message_data: MessageDraft) -> anyhow::Result<()> {
        let profile = self.store.profile();
        let topic_id = self.store.topic_id();
        let message = sign_message(&profile.secret_key, topic_id, message_data)?;

        self.store.record_message(message.clone()).await?;
        let head_hint = sign_head_hint(
            &profile.secret_key,
            topic_id,
            self.store.ledger_head().await?,
        )?;
        let bytes = postcard::to_stdvec(&GossipPayload::Chat { message, head_hint })?;
        self.sender.broadcast(bytes.into()).await?;
        tracing::info!(
            topic_id = %short_topic_id(&topic_id),
            "gossip message broadcast submitted"
        );

        Ok(())
    }

    pub async fn refresh_peers(&self, members: &[NwChatMember]) -> anyhow::Result<()> {
        let peers = select_bootstrap_peers(members, self.store.profile().contact.endpoint_id);
        let peer_count = peers.len();

        self.sender.join_peers(peers).await?;
        tracing::debug!(
            topic_id = %short_topic_id(&self.store.topic_id()),
            peer_count,
            "gossip peers refreshed"
        );

        Ok(())
    }
}

pub async fn receive_loop(
    mut receiver: GossipReceiver,
    store: Arc<SessionStore>,
    sync_scheduler: SyncHandle,
) -> anyhow::Result<()> {
    while let Some(gossip_event) = receiver.try_next().await? {
        match gossip_event {
            GossipEvent::NeighborUp(peer) => {
                let initiates_sync =
                    should_initiate_sync(store.profile().contact.endpoint_id, peer);
                tracing::info!(
                    topic_id = %short_topic_id(&store.topic_id()),
                    peer = %short_endpoint_id(&peer),
                    initiates_sync,
                    "gossip neighbor up"
                );
                if !initiates_sync {
                    continue;
                }
                if let Err(error) = sync_scheduler.trigger(store.topic_id(), peer).await {
                    tracing::warn!(error = %error, "failed to schedule sync for neighboring peer");
                }
            }
            GossipEvent::NeighborDown(peer) => {
                tracing::info!(
                    topic_id = %short_topic_id(&store.topic_id()),
                    peer = %short_endpoint_id(&peer),
                    "gossip neighbor down"
                );
            }
            GossipEvent::Received(gossip_message) => {
                let payload: GossipPayload = match postcard::from_bytes(&gossip_message.content) {
                    Ok(payload) => payload,
                    Err(error) => {
                        tracing::warn!(error = %error, "ignoring undecodable gossip payload");
                        continue;
                    }
                };

                if let Err(error) = verify_gossip_payload(&payload, store.topic_id()) {
                    tracing::warn!(error = %error, "ignoring invalid gossip payload");
                    continue;
                }

                let head_hint = match payload {
                    GossipPayload::Chat { message, head_hint } => {
                        let author = message.author;
                        if let Err(error) = store.record_message(message).await {
                            tracing::warn!(error = %error, "ignoring message from a non-joined chat member");
                            continue;
                        }
                        tracing::info!(
                            topic_id = %short_topic_id(&store.topic_id()),
                            author = %short_endpoint_id(&author),
                            "gossip chat message received and stored"
                        );
                        head_hint
                    }
                    GossipPayload::HeadHint(head_hint) => {
                        tracing::debug!(
                            topic_id = %short_topic_id(&store.topic_id()),
                            author = %short_endpoint_id(&head_hint.author),
                            "gossip head hint received"
                        );
                        head_hint
                    }
                };

                let local_head = match store.ledger_head().await {
                    Ok(head) => head,
                    Err(error) => {
                        tracing::warn!(error = %error, "failed to read local ledger head");
                        continue;
                    }
                };
                let local = store.profile().contact.endpoint_id;
                let is_direct_neighbor = receiver
                    .neighbors()
                    .any(|neighbor| neighbor == head_hint.author);
                if head_hint.author != local && is_direct_neighbor && local_head != head_hint.head {
                    if let Err(error) = sync_scheduler
                        .trigger(store.topic_id(), head_hint.author)
                        .await
                    {
                        tracing::warn!(error = %error, "failed to schedule sync from head hint");
                    }
                }
            }
            GossipEvent::Lagged => {
                tracing::warn!("message receiver lagged");
            }
        }
    }

    Ok(())
}

fn should_initiate_sync(local: iroh::EndpointId, peer: iroh::EndpointId) -> bool {
    local < peer
}

fn select_bootstrap_peers(
    members: &[NwChatMember],
    local: iroh::EndpointId,
) -> Vec<iroh::EndpointId> {
    let mut peers = members
        .iter()
        .filter(|member| {
            member.status == NwChatMemberStatus::Joined && member.contact.endpoint_id != local
        })
        .map(|member| member.contact.endpoint_id)
        .collect::<Vec<_>>();
    peers.shuffle(&mut rand::rng());
    peers.truncate(MAX_BOOTSTRAP_PEERS);
    peers
}

#[cfg(test)]
mod tests {
    use crate::network::NwContact;
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn bootstrap_candidates_are_limited_to_five_joined_remote_peers() {
        let local = SecretKey::from_bytes(&[100; 32]).public();
        let members = (1..=8)
            .map(|seed| NwChatMember {
                contact: NwContact {
                    name: format!("peer-{seed}"),
                    endpoint_id: SecretKey::from_bytes(&[seed; 32]).public(),
                },
                status: NwChatMemberStatus::Joined,
            })
            .chain([NwChatMember {
                contact: NwContact {
                    name: "local".to_owned(),
                    endpoint_id: local,
                },
                status: NwChatMemberStatus::Joined,
            }])
            .collect::<Vec<_>>();

        let candidates = select_bootstrap_peers(&members, local);

        assert_eq!(candidates.len(), MAX_BOOTSTRAP_PEERS);
        assert!(candidates.iter().all(|candidate| *candidate != local));
    }

    #[test]
    fn only_lower_endpoint_initiates_automatic_sync() {
        let lower = SecretKey::from_bytes(&[1; 32]).public();
        let higher = SecretKey::from_bytes(&[2; 32]).public();

        let (lower, higher) = if lower < higher {
            (lower, higher)
        } else {
            (higher, lower)
        };

        assert!(should_initiate_sync(lower, higher));
        assert!(!should_initiate_sync(higher, lower));
    }
}
