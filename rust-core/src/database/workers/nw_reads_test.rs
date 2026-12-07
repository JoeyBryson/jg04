//! test file for database network reads
//! All tests passing proves:
//! 1) Network chat/member reads correctly fail when a chat row exists without valid members.
//! 2) Network chat reads correctly fail on malformed stored rows (for example invalid endpoint
//!    byte lengths), preventing silent decode corruption.
//! 3) Empty network reads are stable: no chats and no messages return empty vectors.
//! 4) Network chat list ordering is deterministic by topic id.
//! 5) Per-chat and global message reads use the deterministic canonical ledger order.
//! 6) Network message reads contain only messages accepted from joined chat members.
//! 7) End-to-end write->read paths for chats/members/messages are consistent for valid rows.
//! 8) Reader-side validation catches malformed persisted data early instead of returning partially
//!    decoded network types.

use anyhow::Result;
use iroh_gossip::proto::TopicId;
use rusqlite::params;

use super::test_utils::*;
use crate::network::NwChatMemberStatus;

#[test]
fn chat_reads_reject_missing_and_malformed_rows() -> Result<()> {
    let connection = connection();
    let topic_id = TopicId::from_bytes([9; 32]);

    connection.execute(
        "INSERT INTO chats (topic_id, chat_name) VALUES (?1, ?2)",
        (topic_id.as_bytes(), "Empty"),
    )?;

    let reader = reader_from(connection);

    assert!(reader.get_nw_chat(&topic_id).is_err());
    assert!(reader.get_nw_chat_members(&topic_id).is_err());

    let writer = new_writer();
    let malformed_endpoint = vec![1u8, 2, 3];
    let malformed_topic = TopicId::from_bytes([10; 32]);

    writer.conn.execute(
        "INSERT INTO contacts (endpoint_id, contact_name)
         VALUES (?1, ?2)",
        (&malformed_endpoint, "Malformed"),
    )?;

    writer.conn.execute(
        "INSERT INTO chats (topic_id, chat_name)
         VALUES (?1, ?2)",
        (malformed_topic.as_bytes(), "Malformed"),
    )?;

    writer.conn.execute(
        "INSERT INTO chat_members (topic_id, endpoint_id, status)
         VALUES (?1, ?2, ?3)",
        (malformed_topic.as_bytes(), &malformed_endpoint, 0),
    )?;

    let reader = reader_from(writer.conn);

    assert!(reader.get_nw_chats().is_err());

    Ok(())
}

#[test]
fn empty_nw_reads_return_expected_results() -> Result<()> {
    let reader = reader_from(connection());
    let empty_topic = TopicId::from_bytes([44; 32]);

    assert!(reader.get_nw_chats()?.is_empty());
    assert!(reader.get_nw_messages()?.is_empty());
    let empty_head = reader.get_nw_chat_ledger_head(&empty_topic)?;
    assert_eq!(empty_head.message_count, 0);
    let mut expected_genesis = blake3::Hasher::new();
    expected_genesis.update(b"jg04-ledger-genesis-v1");
    expected_genesis.update(empty_topic.as_bytes());
    assert_eq!(
        empty_head.head_hash,
        *expected_genesis.finalize().as_bytes()
    );

    Ok(())
}

#[test]
fn network_chat_reads_are_deterministically_ordered() -> Result<()> {
    let mut writer = new_writer();
    let alice = contact(1, "Alice");

    writer.add_nw_contact(alice.clone())?;

    writer.add_nw_chat(chat(
        20,
        vec![member(alice.clone(), NwChatMemberStatus::Joined)],
    ))?;

    writer.add_nw_chat(chat(19, vec![member(alice, NwChatMemberStatus::Joined)]))?;

    let reader = reader_from(writer.conn);
    let chats = reader.get_nw_chats()?;

    assert_eq!(chats[0].topic_id, TopicId::from_bytes([19; 32]));
    assert_eq!(chats[1].topic_id, TopicId::from_bytes([20; 32]));

    Ok(())
}

#[test]
fn network_chat_messages_use_canonical_timestamp_order() -> Result<()> {
    let mut writer = new_writer();
    let profile = profile();
    let alice = contact(1, "Alice");

    writer.set_nw_profile(profile.clone())?;
    writer.add_nw_contact(profile.contact.clone())?;
    writer.add_nw_contact(alice.clone())?;

    let chat = chat(
        13,
        vec![
            member(profile.contact.clone(), NwChatMemberStatus::Joined),
            member(alice.clone(), NwChatMemberStatus::Joined),
        ],
    );

    writer.add_nw_chat(chat.clone())?;

    writer.add_nw_message(message(chat.topic_id, alice.endpoint_id, "later", 20))?;

    writer.add_nw_message(message(chat.topic_id, alice.endpoint_id, "earlier", 10))?;

    let reader = reader_from(writer.conn);
    let messages = reader.get_nw_chat_messages(&chat.topic_id)?;

    assert_eq!(messages[0].content, "earlier");
    assert_eq!(messages[1].content, "later");

    let head = reader.get_nw_chat_ledger_head(&chat.topic_id)?;
    assert_eq!(head.message_count, 2);
    assert_eq!(
        head.head_hash,
        reader.get_nw_chat_chain_samples(&chat.topic_id, &[1])?[0].chain_hash
    );
    assert_eq!(
        reader
            .get_nw_chat_chain_samples(&chat.topic_id, &[1, 0, 99, 1])?
            .iter()
            .map(|sample| sample.seq)
            .collect::<Vec<_>>(),
        vec![1, 0]
    );
    let range = reader.get_nw_chat_message_range(&chat.topic_id, &0, &1)?;
    assert_eq!(range.len(), 1);
    assert_eq!(range[0].seq, 0);
    assert_eq!(range[0].message, messages[0]);
    assert!(
        reader
            .get_nw_chat_message_range(&chat.topic_id, &0, &257)
            .is_err()
    );
    assert!(
        reader
            .get_nw_chat_message_range(&chat.topic_id, &u64::MAX, &1)
            .is_err()
    );

    Ok(())
}

#[test]
fn network_message_order_uses_message_id_as_final_tie_breaker() -> Result<()> {
    let mut writer = new_writer();
    let profile = profile();
    let alice = contact(1, "Alice");
    writer.set_nw_profile(profile.clone())?;
    writer.add_nw_contact(profile.contact.clone())?;
    writer.add_nw_contact(alice.clone())?;

    let chat = chat(
        33,
        vec![
            member(profile.contact, NwChatMemberStatus::Joined),
            member(alice.clone(), NwChatMemberStatus::Joined),
        ],
    );
    writer.add_nw_chat(chat.clone())?;

    let mut first = message(chat.topic_id, alice.endpoint_id, "first", 42);
    let mut second = message(chat.topic_id, alice.endpoint_id, "second", 42);
    if first.message_id > second.message_id {
        std::mem::swap(&mut first, &mut second);
    }

    writer.add_nw_message(second.clone())?;
    writer.add_nw_message(first.clone())?;

    let reader = reader_from(writer.conn);
    let stored = reader.get_nw_chat_messages(&chat.topic_id)?;
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].message_id, first.message_id);
    assert_eq!(stored[0].content, first.content);
    assert_eq!(stored[1].message_id, second.message_id);
    assert_eq!(stored[1].content, second.content);

    Ok(())
}

#[test]
fn network_message_reads_exclude_nonmember_senders() -> Result<()> {
    let mut writer = new_writer();
    let profile = profile();
    let alice = contact(1, "Alice");
    let unknown = contact(99, "Unknown");

    writer.set_nw_profile(profile.clone())?;
    writer.add_nw_contact(profile.contact.clone())?;
    writer.add_nw_contact(alice.clone())?;

    let chat = chat(
        15,
        vec![
            member(profile.contact.clone(), NwChatMemberStatus::Joined),
            member(alice, NwChatMemberStatus::Joined),
        ],
    );

    writer.add_nw_chat(chat.clone())?;

    writer.add_nw_message(message(
        chat.topic_id,
        profile.contact.endpoint_id,
        "mine",
        1,
    ))?;

    assert!(
        writer
            .add_nw_message(message(chat.topic_id, unknown.endpoint_id, "unknown", 2))
            .is_err()
    );

    let reader = reader_from(writer.conn);
    let messages = reader.get_nw_messages()?;

    assert_eq!(messages.len(), 1);

    assert!(
        messages
            .iter()
            .any(|message| message.author == profile.contact.endpoint_id)
    );

    Ok(())
}

#[test]
fn missing_network_chat_rows_return_errors() -> Result<()> {
    let reader = reader_from(connection());
    let missing_topic = TopicId::from_bytes([42; 32]);

    assert!(reader.get_nw_chat(&missing_topic).is_err());
    assert!(reader.get_nw_chat_members(&missing_topic).is_err());

    Ok(())
}

#[test]
fn message_table_rejects_unknown_author_endpoints() -> Result<()> {
    let mut writer = new_writer();
    let alice = contact(1, "Alice");

    writer.add_nw_contact(alice.clone())?;

    let chat = chat(24, vec![member(alice.clone(), NwChatMemberStatus::Joined)]);

    writer.add_nw_chat(chat.clone())?;

    assert!(writer
        .conn
        .execute(
            "INSERT INTO messages (topic_id, endpoint_id, content, sent_at, message_id, signature)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                chat.topic_id.as_bytes(),
                &[3u8; 32][..],
                "unknown author",
                1,
                &[1u8; 32][..],
                &[2u8; 64][..],
            ),
        )
        .is_err());

    let reader = reader_from(writer.conn);
    assert!(reader.get_nw_chat_messages(&chat.topic_id)?.is_empty());
    assert!(reader.get_nw_messages()?.is_empty());

    Ok(())
}

#[test]
fn message_table_enforces_signed_and_ledger_metadata_constraints() -> Result<()> {
    let mut writer = new_writer();
    let alice = contact(1, "Alice");
    writer.add_nw_contact(alice.clone())?;
    let chat = chat(25, vec![member(alice.clone(), NwChatMemberStatus::Joined)]);
    writer.add_nw_chat(chat.clone())?;

    let insert =
        |message_id: &[u8], signature: &[u8], seq: Option<i64>, chain_hash: Option<&[u8]>| {
            writer.conn.execute(
                "INSERT INTO messages (
                 topic_id, endpoint_id, content, sent_at, message_id, signature,
                 seq, chain_hash
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    chat.topic_id.as_bytes(),
                    alice.endpoint_id.as_bytes(),
                    "test",
                    1i64,
                    message_id,
                    signature,
                    seq,
                    chain_hash,
                ],
            )
        };

    let valid_message_id = [1u8; 32];
    let valid_signature = [2u8; 64];
    let valid_hash = [3u8; 32];
    let short_message_id = [1u8; 31];
    let short_signature = [2u8; 63];
    let short_hash = [3u8; 31];

    assert!(insert(&short_message_id, &valid_signature, None, None).is_err());
    assert!(insert(&valid_message_id, &short_signature, None, None).is_err());
    assert!(insert(&valid_message_id, &valid_signature, Some(0), None).is_err());
    assert!(insert(&valid_message_id, &valid_signature, None, Some(&valid_hash)).is_err());
    assert!(
        insert(
            &valid_message_id,
            &valid_signature,
            Some(-1),
            Some(&valid_hash)
        )
        .is_err()
    );
    assert!(
        insert(
            &valid_message_id,
            &valid_signature,
            Some(0),
            Some(&short_hash)
        )
        .is_err()
    );

    assert_eq!(
        insert(
            &valid_message_id,
            &valid_signature,
            Some(0),
            Some(&valid_hash)
        )?,
        1
    );

    Ok(())
}

#[test]
fn contact_deletion_is_restricted_by_historical_message_authorship() -> Result<()> {
    let mut writer = new_writer();
    let alice = contact(1, "Alice");
    let bob = contact(2, "Bob");
    writer.add_nw_contact(alice.clone())?;
    writer.add_nw_contact(bob.clone())?;

    let chat = chat(
        26,
        vec![
            member(alice.clone(), NwChatMemberStatus::Joined),
            member(bob.clone(), NwChatMemberStatus::Joined),
        ],
    );
    writer.add_nw_chat(chat.clone())?;
    writer.add_nw_message(message(chat.topic_id, alice.endpoint_id, "historical", 1))?;

    // Removing Alice from current membership must not erase her signed history.
    writer.update_chat_members(chat.topic_id, vec![member(bob, NwChatMemberStatus::Joined)])?;

    assert!(
        writer
            .conn
            .execute(
                "DELETE FROM contacts WHERE endpoint_id = ?1",
                [alice.endpoint_id.as_bytes()],
            )
            .is_err()
    );

    let contact_count: i64 = writer.conn.query_row(
        "SELECT COUNT(*) FROM contacts WHERE endpoint_id = ?1",
        [alice.endpoint_id.as_bytes()],
        |row| row.get(0),
    )?;
    let chat_count: i64 = writer.conn.query_row(
        "SELECT COUNT(*) FROM chats WHERE topic_id = ?1",
        [chat.topic_id.as_bytes()],
        |row| row.get(0),
    )?;
    let message_count: i64 = writer.conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE topic_id = ?1",
        [chat.topic_id.as_bytes()],
        |row| row.get(0),
    )?;

    assert_eq!(contact_count, 1);
    assert_eq!(chat_count, 1);
    assert_eq!(message_count, 1);

    Ok(())
}
