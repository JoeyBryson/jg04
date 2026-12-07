use anyhow::{Result, ensure};
use iroh::{EndpointId, SecretKey, Signature};
use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

use crate::network::NwLedgerHead;

const HEAD_HINT_DOMAIN: &str = "jg04/head-hint/1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::network) struct SignedHeadHint {
    pub author: EndpointId,
    pub topic_id: TopicId,
    pub head: NwLedgerHead,
    pub signature: Signature,
}

pub(in crate::network) fn sign_head_hint(
    secret_key: &SecretKey,
    topic_id: TopicId,
    head: NwLedgerHead,
) -> Result<SignedHeadHint> {
    let payload = signed_payload(topic_id, &head)?;
    let signature = secret_key.sign(&payload);

    Ok(SignedHeadHint {
        author: secret_key.public(),
        topic_id,
        head,
        signature,
    })
}

pub(in crate::network) fn verify_head_hint(
    hint: &SignedHeadHint,
    expected_topic_id: TopicId,
) -> Result<()> {
    ensure!(
        hint.topic_id == expected_topic_id,
        "head hint belongs to a different chat topic"
    );

    let payload = signed_payload(hint.topic_id, &hint.head)?;
    hint.author.verify(&payload, &hint.signature)?;

    Ok(())
}

fn signed_payload(topic_id: TopicId, head: &NwLedgerHead) -> Result<Vec<u8>> {
    Ok(postcard::to_stdvec(&(HEAD_HINT_DOMAIN, topic_id, head))?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn signs_and_verifies_head_hint() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let topic_id = topic(2);
        let signed = sign_head_hint(&key, topic_id, head()).unwrap();

        let encoded = postcard::to_stdvec(&signed).unwrap();
        let decoded: SignedHeadHint = postcard::from_bytes(&encoded).unwrap();

        verify_head_hint(&decoded, topic_id).unwrap();
        assert_eq!(decoded.author, key.public());
    }

    #[test]
    fn rejects_tampered_head_and_author_substitution() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let signed = sign_head_hint(&key, topic(2), head()).unwrap();

        let mut tampered = signed.clone();
        tampered.head.message_count += 1;
        assert!(verify_head_hint(&tampered, topic(2)).is_err());

        let mut substituted = signed;
        substituted.author = SecretKey::from_bytes(&[2; 32]).public();
        assert!(verify_head_hint(&substituted, topic(2)).is_err());
    }

    #[test]
    fn rejects_head_hint_replayed_in_another_topic() {
        let signed = sign_head_hint(&SecretKey::from_bytes(&[1; 32]), topic(2), head()).unwrap();

        assert!(
            verify_head_hint(&signed, topic(3))
                .unwrap_err()
                .to_string()
                .contains("different chat topic")
        );
    }
}
