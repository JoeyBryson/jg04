use anyhow::{Result, ensure};
use iroh::SecretKey;
use iroh_gossip::proto::TopicId;

use crate::network::{MAX_CHAT_MESSAGE_CONTENT_BYTES, NwMessage};

/// Unsigned application input for a new chat message.
#[derive(Debug, Clone)]
pub struct MessageDraft {
    pub content: String,
    pub sent_at: i64,
}

pub fn sign_message(
    secret_key: &SecretKey,
    topic_id: TopicId,
    draft: MessageDraft,
) -> Result<NwMessage> {
    ensure!(
        draft.content.len() <= MAX_CHAT_MESSAGE_CONTENT_BYTES,
        "chat message content exceeds the maximum size"
    );
    ensure!(draft.sent_at >= 0, "signed message timestamp is negative");

    let payload = postcard::to_stdvec(&(topic_id, draft.sent_at, &draft.content))?;
    let signature = secret_key.sign(&payload);
    let author = secret_key.public();
    let message_id = *blake3::hash(&postcard::to_stdvec(&(author, &payload))?).as_bytes();

    Ok(NwMessage {
        topic_id,
        author,
        content: draft.content,
        sent_at: draft.sent_at,
        message_id,
        signature,
    })
}

pub(in crate::network) fn verify_message(
    message: &NwMessage,
    expected_topic_id: TopicId,
) -> Result<()> {
    ensure!(
        message.topic_id == expected_topic_id,
        "signed message belongs to a different chat topic"
    );
    ensure!(
        message.content.len() <= MAX_CHAT_MESSAGE_CONTENT_BYTES,
        "chat message content exceeds the maximum size"
    );
    ensure!(message.sent_at >= 0, "signed message timestamp is negative");

    let payload = postcard::to_stdvec(&(message.topic_id, message.sent_at, &message.content))?;
    message.author.verify(&payload, &message.signature)?;

    let message_id = *blake3::hash(&postcard::to_stdvec(&(message.author, &payload))?).as_bytes();
    ensure!(
        message.message_id == message_id,
        "signed message ID does not match its author and payload"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> MessageDraft {
        MessageDraft {
            content: "hello".to_string(),
            sent_at: 42,
        }
    }

    fn topic(seed: u8) -> TopicId {
        TopicId::from_bytes([seed; 32])
    }

    fn verify(signed: &NwMessage, expected_topic: TopicId) {
        let encoded = postcard::to_stdvec(signed).unwrap();
        let decoded: NwMessage = postcard::from_bytes(&encoded).unwrap();
        verify_message(&decoded, expected_topic).unwrap();
    }

    #[test]
    fn signs_and_verifies_deterministically() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(3);
        let first = sign_message(&key, topic_id, draft()).unwrap();
        let second = sign_message(&key, topic_id, draft()).unwrap();

        verify(&first, topic_id);
        assert_eq!(first.author, key.public());
        assert_eq!(first, second);
    }

    #[test]
    fn rejects_replay_and_author_substitution() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let signed = sign_message(&key, topic(3), draft()).unwrap();

        assert!(verify_message(&signed, topic(4)).is_err());

        let mut forged = signed;
        forged.author = SecretKey::from_bytes(&[2; 32]).public();

        assert!(verify_message(&forged, topic(3)).is_err());
    }

    #[test]
    fn message_id_tracks_payload() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(3);
        let first = sign_message(&key, topic_id, draft()).unwrap();
        let second = sign_message(
            &key,
            topic_id,
            MessageDraft {
                content: "different".to_string(),
                sent_at: 42,
            },
        )
        .unwrap();

        assert_ne!(first.message_id, second.message_id);
    }

    #[test]
    fn enforces_message_field_limits_before_signing() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(3);
        let at_limit = MessageDraft {
            content: "a".repeat(MAX_CHAT_MESSAGE_CONTENT_BYTES),
            sent_at: 42,
        };

        let signed = sign_message(&key, topic_id, at_limit).unwrap();
        assert_eq!(signed.content.len(), MAX_CHAT_MESSAGE_CONTENT_BYTES);

        let over_limit = MessageDraft {
            content: "a".repeat(MAX_CHAT_MESSAGE_CONTENT_BYTES + 1),
            sent_at: 42,
        };
        assert!(sign_message(&key, topic_id, over_limit).is_err());

        let multibyte_over_limit = MessageDraft {
            content: "é".repeat(MAX_CHAT_MESSAGE_CONTENT_BYTES / 2 + 1),
            sent_at: 42,
        };
        assert!(sign_message(&key, topic_id, multibyte_over_limit).is_err());
        assert!(
            sign_message(
                &key,
                topic_id,
                MessageDraft {
                    content: "hello".to_owned(),
                    sent_at: -1,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn verifier_rejects_invalid_message_fields() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(3);
        let signed = sign_message(&key, topic_id, draft()).unwrap();

        let mut negative_timestamp = signed.clone();
        negative_timestamp.sent_at = -1;
        assert!(verify_message(&negative_timestamp, topic_id).is_err());

        let mut oversized_content = signed.clone();
        oversized_content.content = "a".repeat(MAX_CHAT_MESSAGE_CONTENT_BYTES + 1);
        assert!(verify_message(&oversized_content, topic_id).is_err());

        let mut wrong_topic = signed;
        wrong_topic.topic_id = topic(4);
        wrong_topic.content = "a".repeat(MAX_CHAT_MESSAGE_CONTENT_BYTES + 1);
        assert!(
            verify_message(&wrong_topic, topic(3))
                .unwrap_err()
                .to_string()
                .contains("different chat topic")
        );
    }
}
