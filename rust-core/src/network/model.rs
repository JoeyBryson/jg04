use iroh::EndpointId;
use iroh::SecretKey;
use iroh::Signature;
use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwMessage {
    pub topic_id: TopicId,
    pub author: EndpointId,
    pub content: String,
    pub sent_at: i64,
    pub message_id: [u8; 32],
    pub signature: Signature,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwLedgerHead {
    pub message_count: u64,
    pub head_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwChainSample {
    pub seq: u64,
    pub chain_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NwSequencedMessage {
    pub seq: u64,
    pub message: NwMessage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum NwChatMemberStatus {
    Pending = 0,
    Joined = 1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwChatMember {
    pub contact: NwContact,
    pub status: NwChatMemberStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwChat {
    pub name: Option<String>,
    pub members: Vec<NwChatMember>,
    pub topic_id: TopicId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NwContact {
    pub name: String,
    pub endpoint_id: EndpointId,
}

#[derive(Debug, Clone)]
pub struct NwProfile {
    pub secret_key: SecretKey,
    pub contact: NwContact,
}
