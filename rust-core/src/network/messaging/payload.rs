use anyhow::{Result, ensure};
use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

use super::head_hint::{SignedHeadHint, verify_head_hint};
use super::signed::verify_message;
use crate::network::NwMessage;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::network) enum GossipPayload {
    Chat {
        message: NwMessage,
        head_hint: SignedHeadHint,
    },
    HeadHint(SignedHeadHint),
}

pub(in crate::network) fn verify_gossip_payload(
    payload: &GossipPayload,
    expected_topic_id: TopicId,
) -> Result<()> {
    match payload {
        GossipPayload::Chat { message, head_hint } => {
            verify_message(message, expected_topic_id)?;
            verify_head_hint(head_hint, expected_topic_id)?;
            ensure!(
                message.author == head_hint.author,
                "chat message and head hint have different authors"
            );
        }
        GossipPayload::HeadHint(head_hint) => {
            verify_head_hint(head_hint, expected_topic_id)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::network::NwLedgerHead;
    use crate::network::messaging::head_hint::sign_head_hint;
    use crate::network::messaging::signed::{MessageDraft, sign_message};

    fn topic(seed: u8) -> TopicId {
        TopicId::from_bytes([seed; 32])
    }

    fn head() -> NwLedgerHead {
        NwLedgerHead {
            message_count: 7,
            head_hash: [3; 32],
        }
    }

    #[test]
    fn round_trips_and_verifies_both_payload_variants() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(2);
        let message = sign_message(
            &key,
            topic_id,
            MessageDraft {
                content: "hello".to_owned(),
                sent_at: 42,
            },
        )
        .unwrap();
        let head_hint = sign_head_hint(&key, topic_id, head()).unwrap();

        for payload in [
            GossipPayload::Chat {
                message,
                head_hint: head_hint.clone(),
            },
            GossipPayload::HeadHint(head_hint),
        ] {
            let encoded = postcard::to_stdvec(&payload).unwrap();
            let decoded: GossipPayload = postcard::from_bytes(&encoded).unwrap();

            verify_gossip_payload(&decoded, topic_id).unwrap();
        }
    }

    #[test]
    fn rejects_chat_payload_with_different_authors() {
        let message_key = SecretKey::from_bytes(&[1; 32]);
        let hint_key = SecretKey::from_bytes(&[2; 32]);
        let topic_id = topic(3);
        let payload = GossipPayload::Chat {
            message: sign_message(
                &message_key,
                topic_id,
                MessageDraft {
                    content: "hello".to_owned(),
                    sent_at: 42,
                },
            )
            .unwrap(),
            head_hint: sign_head_hint(&hint_key, topic_id, head()).unwrap(),
        };

        assert!(
            verify_gossip_payload(&payload, topic_id)
                .unwrap_err()
                .to_string()
                .contains("different authors")
        );
    }

    #[test]
    fn rejects_chat_payload_with_different_topics() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let expected_topic = topic(3);
        let payload = GossipPayload::Chat {
            message: sign_message(
                &key,
                expected_topic,
                MessageDraft {
                    content: "hello".to_owned(),
                    sent_at: 42,
                },
            )
            .unwrap(),
            head_hint: sign_head_hint(&key, topic(4), head()).unwrap(),
        };

        assert!(verify_gossip_payload(&payload, expected_topic).is_err());
    }

    #[test]
    fn rejects_invalid_standalone_head_hint() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let mut head_hint = sign_head_hint(&key, topic(3), head()).unwrap();
        head_hint.head.message_count += 1;

        assert!(verify_gossip_payload(&GossipPayload::HeadHint(head_hint), topic(3)).is_err());
    }
}
