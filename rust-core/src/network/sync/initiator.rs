use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointId};
use iroh_gossip::proto::TopicId;

use super::{
    LedgerSummary, MAX_MESSAGE_BYTES, SESSION_TIMEOUT, SYNC_BATCH_SIZE, SyncAction, SyncRequest,
    SyncResponse, common_prefix,
};
use crate::network::messaging::verify_message;
use crate::network::persistence::SyncStore;
use crate::network::{SYNC_ALPN, short_topic_id};

/// Opens sync sessions to peers.
#[derive(Clone, Debug)]
pub(in crate::network) struct SyncInitiator {
    endpoint: Endpoint,
    store: SyncStore,
}

impl SyncInitiator {
    pub(in crate::network) fn new(endpoint: Endpoint, store: SyncStore) -> Self {
        Self { endpoint, store }
    }

    /// Exchanges missing messages with `peer` once and verifies that the heads converge.
    pub(in crate::network) async fn sync_with_peer(
        &self,
        peer: EndpointId,
        topic_id: TopicId,
    ) -> Result<()> {
        tracing::debug!(topic_id = %short_topic_id(&topic_id), %peer, "starting sync");

        ensure!(
            self.store.is_joined_member(topic_id, &peer).await,
            "sync peer is not a joined chat member"
        );

        tokio::time::timeout(SESSION_TIMEOUT, async {
            let connection = self.endpoint.connect(peer, SYNC_ALPN).await?;

            let result = async {
                // Fetch the local and remote ledger summaries.
                let local = self.store.ledger_summary(topic_id).await?;
                let remote = self.fetch_remote_summary(&connection, topic_id).await?;
                // If the heads are already equal, no further sync is needed.
                if local.head == remote.head {
                    return Ok(());
                }
                // Determine the starting sequence for syncing based on the common prefix.
                let start_seq = common_prefix(&local, &remote).map_or(0, |seq| seq + 1);

                // Send our missing messages to the peer.
                self.upload_from(&connection, topic_id, start_seq).await?;
                // Fetch the missing messages from the peer.
                self.download_from(&connection, topic_id, start_seq).await?;

                // Verify that the heads have converged after syncing.
                let local = self.store.ledger_summary(topic_id).await?;
                let remote = self.fetch_remote_summary(&connection, topic_id).await?;
                if local.head == remote.head {
                    Ok(())
                } else {
                    bail!("sync did not converge")
                }
            }
            .await;

            connection.close(0u32.into(), b"sync finished");
            result
        })
        .await
        .context("sync session timed out")?
    }

    async fn fetch_remote_summary(
        &self,
        connection: &Connection,
        topic_id: TopicId,
    ) -> Result<LedgerSummary> {
        match Self::send_action(connection, topic_id, SyncAction::Head).await? {
            SyncResponse::Head(summary) => Ok(summary),
            _ => bail!("unexpected sync response to Head"),
        }
    }

    /// Sends our ledger from `start_seq` onward in batches.
    async fn upload_from(
        &self,
        connection: &Connection,
        topic_id: TopicId,
        start_seq: u64,
    ) -> Result<()> {
        let mut next = start_seq;
        loop {
            let messages = self
                .store
                .messages_from(topic_id, next, SYNC_BATCH_SIZE)
                .await?;
            let sent = messages.len() as u64;
            if sent == 0 {
                return Ok(());
            }
            let SyncResponse::Accepted =
                Self::send_action(connection, topic_id, SyncAction::Push(messages)).await?
            else {
                bail!("unexpected sync response to Push")
            };
            if sent < SYNC_BATCH_SIZE {
                return Ok(());
            }
            next += sent;
        }
    }

    /// Stores the peer's ledger from `start_seq` onward, fetched in batches.
    async fn download_from(
        &self,
        connection: &Connection,
        topic_id: TopicId,
        start_seq: u64,
    ) -> Result<()> {
        let mut next = start_seq;
        loop {
            let SyncResponse::Messages(messages) =
                Self::send_action(connection, topic_id, SyncAction::Pull { start_seq: next })
                    .await?
            else {
                bail!("unexpected sync response to Pull")
            };
            messages
                .iter()
                .try_for_each(|message| verify_message(message, topic_id))
                .context("sync peer sent an invalid signed message")?;

            let received = messages.len() as u64;
            if received > 0 {
                self.store.add_messages(topic_id, messages).await?;
            }
            if received < SYNC_BATCH_SIZE {
                return Ok(());
            }
            next += received;
        }
    }

    /// Sends one request on a fresh stream and returns the peer's response.
    async fn send_action(
        connection: &Connection,
        topic_id: TopicId,
        action: SyncAction,
    ) -> Result<SyncResponse> {
        let (mut send, mut recv) = connection.open_bi().await?;

        let request = SyncRequest { topic_id, action };
        send.write_all(&postcard::to_stdvec(&request)?).await?;
        send.finish()?;

        let response = postcard::from_bytes(&recv.read_to_end(MAX_MESSAGE_BYTES).await?)?;
        ensure!(
            !matches!(response, SyncResponse::Rejected),
            "sync peer rejected the request"
        );
        Ok(response)
    }
}
