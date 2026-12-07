use iroh_gossip::proto::TopicId;
use thiserror::Error;
mod api;
mod application;
mod chat;
mod control;
mod messaging;
mod model;
mod persistence;
mod status;
mod sync;

pub use api::{NwCore, NwCoreInterface};
pub use messaging::NwEvent;
pub(crate) use messaging::{MessageDraft, sign_message};
pub use model::{
    NwChainSample, NwChat, NwChatMember, NwChatMemberStatus, NwContact, NwLedgerHead, NwMessage,
    NwProfile, NwSequencedMessage,
};
pub use status::NetworkStatusListener;

pub(super) const CONTROL_ALPN: &[u8] = b"jg04/ctrl/0";
pub(super) const SYNC_ALPN: &[u8] = b"jg04/sync/1";
pub(super) const GOSSIP_MAX_MESSAGE_SIZE: usize = 5120;
pub(super) const MAX_GOSSIP_PAYLOAD_BYTES: usize = 4800;
const GOSSIP_PAYLOAD_OVERHEAD_RESERVE_BYTES: usize = 512;
pub(crate) const MAX_CHAT_MESSAGE_CONTENT_BYTES: usize =
    MAX_GOSSIP_PAYLOAD_BYTES - GOSSIP_PAYLOAD_OVERHEAD_RESERVE_BYTES;

pub(super) fn short_topic_id(topic_id: &TopicId) -> String {
    let id = topic_id.to_string();
    id[..10].to_owned()
}

pub(super) fn short_endpoint_id(endpoint_id: &impl std::fmt::Display) -> String {
    let id = endpoint_id.to_string();
    id[..10].to_owned()
}

#[derive(Error, Debug, PartialEq)]
pub enum SetupError {
    #[error("profile has not been set up")]
    ProfileNotSet,
    #[error("profile has already been set")]
    ProfileAlreadySet,
}
