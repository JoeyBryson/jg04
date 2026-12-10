use anyhow::{Context, Result};
use iroh::EndpointId;
use iroh_gossip::proto::TopicId;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{Id as TaskId, JoinError, JoinSet};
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
    in_flight: Vec<(TaskId, SyncKey)>,
    tasks: JoinSet<()>,
}

enum SyncCommand {
    Request(SyncKey),
    Shutdown { reply: oneshot::Sender<()> },
}

impl SyncHandle {
    pub(in crate::network) fn spawn(initiator: SyncInitiator) -> Self {
        let (sender, receiver) = mpsc::channel(64);

        let actor = SyncActor {
            initiator,
            in_flight: Vec::new(),
            tasks: JoinSet::new(),
        };

        tokio::spawn(actor.run(receiver).instrument(tracing::Span::current()));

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
                        SyncCommand::Shutdown { reply } => {
                            self.tasks.abort_all();
                            self.tasks.shutdown().await;
                            let _ = reply.send(());
                            return;
                        }
                    }
                }

                joined = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    remove_finished(&mut self.in_flight, joined);
                }
            }
        }

        self.tasks.abort_all();
        self.tasks.shutdown().await;
    }

    fn request_attempt(&mut self, key: SyncKey) {
        if topic_in_flight(&self.in_flight, key.0) {
            return;
        }

        let initiator = self.initiator.clone();

        let handle = self.tasks.spawn(async move {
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
        });
        self.in_flight.push((handle.id(), key));

        tracing::debug!(
            topic_id = %short_topic_id(&key.0),
            peer = %key.1,
            "scheduled sync attempt"
        );
    }
}

fn topic_in_flight(in_flight: &[(TaskId, SyncKey)], topic_id: TopicId) -> bool {
    in_flight.iter().any(|(_, (topic, _))| *topic == topic_id)
}

fn remove_finished(
    in_flight: &mut Vec<(TaskId, SyncKey)>,
    joined: Option<Result<(TaskId, ()), JoinError>>,
) {
    let id = match joined {
        Some(Ok((id, ()))) => id,
        Some(Err(error)) => error.id(),
        None => return,
    };
    in_flight.retain(|(task_id, _)| *task_id != id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_key(topic_seed: u8, peer_seed: u8) -> SyncKey {
        let key = iroh::SecretKey::from_bytes(&[peer_seed; 32]);
        (
            TopicId::from_bytes([topic_seed; 32]),
            EndpointId::from(key.public()),
        )
    }

    fn task_id() -> TaskId {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { tokio::spawn(async {}).id() })
    }

    #[test]
    fn same_topic_is_busy_while_in_flight() {
        let first = sync_key(2, 1);
        let in_flight = vec![(task_id(), first)];

        assert!(topic_in_flight(&in_flight, sync_key(2, 3).0));
    }

    #[test]
    fn other_topic_is_not_busy() {
        let in_flight = vec![(task_id(), sync_key(2, 1))];

        assert!(!topic_in_flight(&in_flight, sync_key(3, 1).0));
    }

    #[test]
    fn finished_task_frees_its_topic() {
        let id = task_id();
        let mut in_flight = vec![(id, sync_key(2, 1))];

        remove_finished(&mut in_flight, Some(Ok((id, ()))));

        assert!(!topic_in_flight(&in_flight, sync_key(2, 1).0));
    }

    #[test]
    fn finishing_one_task_keeps_other_topics_busy() {
        let done = task_id();
        let running = task_id();
        let mut in_flight = vec![(done, sync_key(2, 1)), (running, sync_key(3, 1))];

        remove_finished(&mut in_flight, Some(Ok((done, ()))));

        assert!(!topic_in_flight(&in_flight, sync_key(2, 1).0));
        assert!(topic_in_flight(&in_flight, sync_key(3, 1).0));
    }
}
