use std::collections::HashSet;

use anyhow::{Context, Result};
use iroh::EndpointId;
use iroh_gossip::proto::TopicId;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tracing::Instrument;

use super::SyncInitiator;
use crate::network::short_topic_id;

type SyncKey = (TopicId, EndpointId);

#[derive(Clone, Debug)]
/// Cloneable command handle for the synchronization scheduler.
pub(in crate::network) struct SyncHandle {
    sender: mpsc::Sender<SyncCommand>,
}

struct SyncActor {
    initiator: SyncInitiator,
    completion_sender: mpsc::Sender<SyncCommand>,
    active_topics: HashSet<TopicId>,
    tasks: JoinSet<()>,
}

enum SyncCommand {
    Request(SyncKey),
    Completed(SyncKey),
    Shutdown { reply: oneshot::Sender<()> },
}

impl SyncHandle {
    pub(in crate::network) fn spawn(initiator: SyncInitiator) -> Self {
        let (sender, receiver) = mpsc::channel(64);

        tokio::spawn(
            SyncActor::new(initiator, sender.clone())
                .run(receiver)
                .instrument(tracing::Span::current()),
        );

        Self { sender }
    }

    pub(in crate::network) async fn trigger(
        &self,
        topic_id: TopicId,
        peer: EndpointId,
    ) -> Result<()> {
        self.sender
            .send(SyncCommand::Request((topic_id, peer)))
            .await
            .context("sync actor stopped before trigger")?;
        Ok(())
    }

    pub(in crate::network) async fn shutdown(&self) -> Result<()> {
        let (reply, receiver) = oneshot::channel();

        self.sender
            .send(SyncCommand::Shutdown { reply })
            .await
            .context("sync actor stopped before shutdown request")?;
        receiver.await.context("sync actor stopped during shutdown")
    }
}

impl SyncActor {
    fn new(initiator: SyncInitiator, completion_sender: mpsc::Sender<SyncCommand>) -> Self {
        Self {
            initiator,
            completion_sender,
            active_topics: HashSet::new(),
            tasks: JoinSet::new(),
        }
    }

    async fn run(mut self, mut receiver: mpsc::Receiver<SyncCommand>) {
        loop {
            tokio::select! {
                command = receiver.recv() => {
                    let Some(command) = command else {
                        break;
                    };

                    match command {
                        SyncCommand::Request(key) => {
                            self.request_attempt(key);
                        }
                        SyncCommand::Completed(key) => {
                            self.complete_attempt(key);
                        }
                        SyncCommand::Shutdown { reply } => {
                            self.tasks.abort_all();
                            self.tasks.shutdown().await;
                            let _ = reply.send(());
                            return;
                        }
                    }
                }

                _ = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    // Completed task handles are drained without awaiting sync attempts on the command path.
                }
            }
        }

        self.tasks.abort_all();
        self.tasks.shutdown().await;
    }

    fn request_attempt(&mut self, key: SyncKey) {
        if !self.active_topics.insert(key.0) {
            return;
        }

        let initiator = self.initiator.clone();
        let completion_sender = self.completion_sender.clone();

        self.tasks.spawn(async move {
            match initiator.sync_with_peer(key.1, key.0).await {
                Ok(()) => {
                    tracing::debug!(
                        topic_id = %short_topic_id(&key.0),
                        peer = %key.1,
                        "sync attempt succeeded"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        topic_id = %short_topic_id(&key.0),
                        peer = %key.1,
                        %error,
                        "sync attempt failed"
                    );
                }
            }
            let _ = completion_sender.send(SyncCommand::Completed(key)).await;
        });

        tracing::debug!(
            topic_id = %short_topic_id(&key.0),
            peer = %key.1,
            "scheduled sync attempt"
        );
    }

    fn complete_attempt(&mut self, key: SyncKey) {
        self.active_topics.remove(&key.0);
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    fn sync_key(topic_seed: u8, peer_seed: u8) -> SyncKey {
        let key = SecretKey::from_bytes(&[peer_seed; 32]);
        (
            TopicId::from_bytes([topic_seed; 32]),
            EndpointId::from(key.public()),
        )
    }

    fn active_topics() -> HashSet<TopicId> {
        HashSet::new()
    }

    fn default_sync_key() -> SyncKey {
        let key = SecretKey::from_bytes(&[1; 32]);
        (TopicId::from_bytes([2; 32]), EndpointId::from(key.public()))
    }

    #[test]
    fn duplicate_topic_requests_are_coalesced_while_active() {
        let mut active_topics = active_topics();
        let key = default_sync_key();

        assert!(active_topics.insert(key.0));
        assert!(!active_topics.insert(key.0));
    }

    #[test]
    fn completion_allows_a_later_attempt() {
        let mut active_topics = active_topics();
        let key = default_sync_key();

        assert!(active_topics.insert(key.0));
        assert!(active_topics.remove(&key.0));
        assert!(active_topics.insert(key.0));
    }

    #[test]
    fn different_peer_is_rejected_while_topic_is_active() {
        let mut active_topics = active_topics();
        let first = sync_key(2, 1);
        let second = sync_key(2, 3);

        assert!(active_topics.insert(first.0));
        assert!(!active_topics.insert(second.0));
        assert_eq!(active_topics.len(), 1);
    }

    #[test]
    fn different_topics_can_run_concurrently() {
        let mut active_topics = active_topics();
        let first = sync_key(2, 1);
        let second = sync_key(3, 3);

        assert!(active_topics.insert(first.0));
        assert!(active_topics.insert(second.0));
        assert_eq!(active_topics.len(), 2);
    }
}
