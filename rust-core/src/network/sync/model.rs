use std::time::Duration;

use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

use crate::network::{NwChainSample, NwLedgerHead, NwMessage};

/// Messages per upload or download; 32 maximum-size messages stay well under `MAX_MESSAGE_BYTES`.
pub(super) const SYNC_BATCH_SIZE: u64 = 32;
pub(super) const MAX_MESSAGE_BYTES: usize = 256 * 1024;
pub(super) const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Every request names its chat, so the responder authorizes each one independently.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SyncRequest {
    pub topic_id: TopicId,
    pub action: SyncAction,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum SyncAction {
    /// Ask for the responder's ledger head and chain samples.
    Head,
    /// Offer messages for the responder to store.
    Push(Vec<NwMessage>),
    /// Ask for up to `SYNC_BATCH_SIZE` messages starting at a ledger sequence.
    Pull { start_seq: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum SyncResponse {
    Head(LedgerSummary),
    Messages(Vec<NwMessage>),
    Accepted,
    Rejected,
}

/// A ledger head plus chain hashes at exponentially spaced sequences.
#[derive(Debug, Serialize, Deserialize)]
pub(in crate::network) struct LedgerSummary {
    pub(in crate::network) head: NwLedgerHead,
    pub(in crate::network) samples: Vec<NwChainSample>,
}

/// Latest sequence where both ledgers have the same chain hash, i.e. an identical prefix.
pub(super) fn common_prefix(local: &LedgerSummary, remote: &LedgerSummary) -> Option<u64> {
    local
        .samples
        .iter()
        .filter(|sample| remote.samples.contains(sample))
        .map(|sample| sample.seq)
        .max()
}

/// Sequences 0, 1, 3, 7, ... and the last one; fixed positions let two peers compare samples.
pub(in crate::network) fn sample_sequences(message_count: u64) -> Vec<u64> {
    let Some(last) = message_count.checked_sub(1) else {
        return Vec::new();
    };
    let mut seqs = vec![0];
    let mut seq = 1;
    while seq < last {
        seqs.push(seq);
        seq = seq * 2 + 1;
    }
    if last > 0 {
        seqs.push(last);
    }
    seqs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(samples: &[(u64, u8)]) -> LedgerSummary {
        LedgerSummary {
            head: NwLedgerHead {
                message_count: 0,
                head_hash: [0; 32],
            },
            samples: samples
                .iter()
                .map(|&(seq, byte)| NwChainSample {
                    seq,
                    chain_hash: [byte; 32],
                })
                .collect(),
        }
    }

    #[test]
    fn samples_include_zero_powers_and_tail() {
        assert_eq!(sample_sequences(0), Vec::<u64>::new());
        assert_eq!(sample_sequences(1), vec![0]);
        assert_eq!(sample_sequences(2), vec![0, 1]);
        assert_eq!(sample_sequences(8), vec![0, 1, 3, 7]);
        assert_eq!(sample_sequences(10), vec![0, 1, 3, 7, 9]);
    }

    #[test]
    fn common_prefix_is_the_latest_matching_sample() {
        let local = summary(&[(0, 1), (1, 2), (3, 3), (7, 4)]);
        let remote = summary(&[(0, 1), (1, 2), (3, 9), (7, 10)]);
        assert_eq!(common_prefix(&local, &remote), Some(1));
    }

    #[test]
    fn no_matching_samples_means_no_common_prefix() {
        let local = summary(&[(0, 1), (3, 3)]);
        let remote = summary(&[(0, 9), (3, 10)]);
        assert_eq!(common_prefix(&local, &remote), None);
    }
}
