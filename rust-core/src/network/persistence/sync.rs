use anyhow::Result;
use iroh::EndpointId;
use iroh_gossip::proto::TopicId;

use crate::database::client::DbClient;
use crate::network::sync::{LedgerSummary, sample_sequences};
use crate::network::{NwChainSample, NwChat, NwChatMemberStatus, NwLedgerHead, NwMessage};

#[derive(Clone, Debug)]
pub(in crate::network) struct SyncStore {
    db: DbClient,
}

impl SyncStore {
    pub(in crate::network) fn new(db: DbClient) -> Self {
        Self { db }
    }

    /// Unknown chats count as "not a member" so callers can't distinguish them.
    pub(in crate::network) async fn is_joined_member(
        &self,
        topic_id: TopicId,
        member: &EndpointId,
    ) -> bool {
        self.db
            .get_nw_chat(topic_id)
            .await
            .is_ok_and(|chat| has_joined(&chat, member))
    }

    pub(in crate::network) async fn ledger_head(&self, topic_id: TopicId) -> Result<NwLedgerHead> {
        Ok(self.db.get_nw_chat_ledger_head(topic_id).await?)
    }

    pub(in crate::network) async fn ledger_summary(
        &self,
        topic_id: TopicId,
    ) -> Result<LedgerSummary> {
        let head = self.ledger_head(topic_id).await?;
        let samples = self
            .chain_samples(topic_id, sample_sequences(head.message_count))
            .await?;
        Ok(LedgerSummary { head, samples })
    }

    pub(in crate::network) async fn chain_samples(
        &self,
        topic_id: TopicId,
        seqs: Vec<u64>,
    ) -> Result<Vec<NwChainSample>> {
        Ok(self.db.get_nw_chat_chain_samples(topic_id, seqs).await?)
    }

    /// Up to `limit` messages in ledger order, starting at `start_seq`.
    pub(in crate::network) async fn messages_from(
        &self,
        topic_id: TopicId,
        start_seq: u64,
        limit: u64,
    ) -> Result<Vec<NwMessage>> {
        let batch = self
            .db
            .get_nw_chat_message_range(topic_id, start_seq, limit)
            .await?;
        Ok(batch.into_iter().map(|entry| entry.message).collect())
    }

    /// Stores verified messages atomically, ignoring ones already present.
    pub(in crate::network) async fn add_messages(
        &self,
        topic_id: TopicId,
        messages: Vec<NwMessage>,
    ) -> Result<()> {
        self.db.add_nw_message_batch(topic_id, messages).await?;
        Ok(())
    }
}

fn has_joined(chat: &NwChat, member: &EndpointId) -> bool {
    chat.members.iter().any(|candidate| {
        candidate.contact.endpoint_id == *member && candidate.status == NwChatMemberStatus::Joined
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{NwChatMember, NwContact};
    use iroh::SecretKey;

    fn contact(seed: u8) -> NwContact {
        let secret_key = SecretKey::from_bytes(&[seed; 32]);
        NwContact {
            name: format!("member-{seed}"),
            endpoint_id: EndpointId::from(secret_key.public()),
        }
    }

    #[test]
    fn only_joined_members_of_the_chat_count() {
        let joined = contact(1);
        let pending = contact(2);
        let outsider = contact(3);
        let chat = NwChat {
            name: Some("sync auth".into()),
            topic_id: TopicId::from_bytes([4; 32]),
            members: vec![
                NwChatMember {
                    contact: joined.clone(),
                    status: NwChatMemberStatus::Joined,
                },
                NwChatMember {
                    contact: pending.clone(),
                    status: NwChatMemberStatus::Pending,
                },
            ],
        };

        assert!(has_joined(&chat, &joined.endpoint_id));
        assert!(!has_joined(&chat, &pending.endpoint_id));
        assert!(!has_joined(&chat, &outsider.endpoint_id));
    }
}
