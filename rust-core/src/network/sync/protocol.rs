use anyhow::{Result, ensure};
use iroh::EndpointId;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use tracing::Instrument;

use super::{
    MAX_MESSAGE_BYTES, SESSION_TIMEOUT, SYNC_BATCH_SIZE, SyncAction, SyncRequest, SyncResponse,
};
use crate::network::messaging::verify_message;
use crate::network::persistence::SyncStore;
use crate::network::short_topic_id;

#[derive(Clone, Debug)]
pub(in crate::network) struct SyncProtocol {
    pub(in crate::network) store: SyncStore,
    pub(in crate::network) span: tracing::Span,
}

impl ProtocolHandler for SyncProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.serve(connection)
            .instrument(self.span.clone())
            .await
            .map_err(|error| AcceptError::from_err(std::io::Error::other(error)))
    }
}

impl SyncProtocol {
    /// Answers one request per stream until the initiator closes the connection.
    async fn serve(&self, connection: Connection) -> Result<()> {
        let remote_id = connection.remote_id();

        tokio::time::timeout(SESSION_TIMEOUT, async {
            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                let request: SyncRequest =
                    postcard::from_bytes(&recv.read_to_end(MAX_MESSAGE_BYTES).await?)?;
                let response = self.respond(remote_id, request).await?;

                send.write_all(&postcard::to_stdvec(&response)?).await?;
                send.finish()?;
            }
            Ok(())
        })
        .await?
    }

    async fn respond(&self, remote_id: EndpointId, request: SyncRequest) -> Result<SyncResponse> {
        let SyncRequest { topic_id, action } = request;

        // Unknown chats and non-members get the same answer so topics can't be probed.
        if !self.store.is_joined_member(topic_id, &remote_id).await {
            tracing::debug!(topic_id = %short_topic_id(&topic_id), %remote_id, "rejected sync request");
            return Ok(SyncResponse::Rejected);
        }

        Ok(match action {
            SyncAction::Head => SyncResponse::Head(self.store.ledger_summary(topic_id).await?),
            SyncAction::Push(messages) => {
                ensure!(
                    messages.len() as u64 <= SYNC_BATCH_SIZE,
                    "sync push exceeds the batch size"
                );
                // The author's signature is checked here; the batch insert checks author membership.
                messages
                    .iter()
                    .try_for_each(|message| verify_message(message, topic_id))?;
                self.store.add_messages(topic_id, messages).await?;
                SyncResponse::Accepted
            }
            SyncAction::Pull { start_seq } => SyncResponse::Messages(
                self.store
                    .messages_from(topic_id, start_seq, SYNC_BATCH_SIZE)
                    .await?,
            ),
        })
    }
}
