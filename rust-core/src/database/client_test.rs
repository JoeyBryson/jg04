//! test file for database client API
//! All tests passing proves:
//! 1) `DbManager::spawn` + `spawn_client_raw` produce a working client/worker setup on a real DB
//!    file path.
//! 2) UI contact reads through `DbClient` match direct worker reads on the same database.
//! 3) Sync network chat reads through `DbClient` match direct worker reads exactly.
//! 4) Async per-chat message reads through `DbClient` match direct worker reads exactly.
//! 5) The client request/response path preserves data fidelity (no translation mismatch) across
//!    the tested UI and network read methods.
//! 6) Sync `DbClient` read methods correctly reject misuse inside an async runtime and return a
//!    clear runtime-context error.
//! 7) Sync `DbClient` write methods correctly reject misuse inside an async runtime and return a
//!    clear runtime-context error.
//! 8) Mixed-mode API boundaries (sync vs async client methods) are enforced by the client guards,
//!    not left to undefined behavior.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use iroh::{EndpointId, SecretKey};
use iroh_gossip::TopicId;
use tokio::sync::mpsc as tokio_mpsc;

use super::manager::{DbManager, DbMode};
use super::workers::DbReader;
use crate::network::{NwChat, NwChatMember, NwChatMemberStatus, NwContact, NwMessage, NwProfile};
use crate::ui::UiContact;

fn temp_db_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before UNIX_EPOCH")
        .as_nanos();

    std::env::temp_dir().join(format!(
        "rust_api_dbclient_test_{}_{}.db",
        std::process::id(),
        nanos
    ))
}

fn new_direct_reader(db_path: &Path) -> Result<DbReader> {
    let (_, rx) = tokio_mpsc::channel(1);
    let conn = DbManager::start_conn(db_path, DbMode::ReadOnly)?;

    Ok(DbReader::new(rx, conn))
}

fn profile() -> NwProfile {
    let secret_key = SecretKey::from_bytes(&[42; 32]);

    NwProfile {
        contact: NwContact {
            name: "Me".to_string(),
            endpoint_id: EndpointId::from(secret_key.public()),
        },
        secret_key,
    }
}

fn contact(seed: u8, name: &str) -> NwContact {
    NwContact {
        name: name.to_string(),
        endpoint_id: EndpointId::from(SecretKey::from_bytes(&[seed; 32]).public()),
    }
}

#[test]
fn dbclient_get_ui_contacts_matches_direct_reader() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();

    let alice = contact(1, "Alice");
    let bob = contact(2, "Bob");

    client.add_ui_contact(UiContact {
        name: alice.name.clone(),
        endpoint_id: hex::encode(alice.endpoint_id.as_bytes()),
    })?;

    client.add_ui_contact(UiContact {
        name: bob.name.clone(),
        endpoint_id: hex::encode(bob.endpoint_id.as_bytes()),
    })?;

    let via_client = client.get_ui_contacts()?;

    let direct_reader = new_direct_reader(&db_path)?;
    let via_worker = direct_reader.get_ui_contacts()?;

    assert_eq!(via_client, via_worker);

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[test]
fn dbclient_get_nw_chats_sync_matches_direct_reader() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();

    let profile = profile();
    let alice = contact(11, "Alice");
    let bob = contact(12, "Bob");

    client.set_profile(profile.clone())?;
    client.add_nw_contact_sync(alice.clone())?;
    client.add_nw_contact_sync(bob.clone())?;

    let inserted_chat = NwChat {
        name: Some("Test chat".to_string()),
        members: vec![
            NwChatMember {
                contact: profile.contact,
                status: NwChatMemberStatus::Joined,
            },
            NwChatMember {
                contact: alice,
                status: NwChatMemberStatus::Joined,
            },
            NwChatMember {
                contact: bob,
                status: NwChatMemberStatus::Pending,
            },
        ],
        topic_id: TopicId::from_bytes([7; 32]),
    };

    client.add_nw_chat_sync(inserted_chat.clone())?;

    let via_client = client.get_nw_chats_sync()?;

    let direct_reader = new_direct_reader(&db_path)?;
    let via_worker = direct_reader.get_nw_chats()?;

    assert_eq!(via_client, via_worker);

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[test]
fn database_connections_enable_foreign_key_enforcement() -> Result<()> {
    let db_path = temp_db_path();
    let _manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;

    let writer = DbManager::start_conn(&db_path, DbMode::ReadWrite)?;
    let writer_foreign_keys: i32 = writer.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    assert_eq!(writer_foreign_keys, 1);

    let topic_id = TopicId::from_bytes([31; 32]);
    writer.execute(
        "INSERT INTO contacts (endpoint_id, contact_name) VALUES (?1, ?2)",
        (&[42u8; 32][..], "Message author"),
    )?;
    writer.execute(
        "INSERT INTO chats (topic_id, chat_name) VALUES (?1, ?2)",
        (topic_id.as_bytes(), "Cascade test"),
    )?;
    writer.execute(
        "INSERT INTO messages (topic_id, endpoint_id, content, sent_at, message_id, signature)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            topic_id.as_bytes(),
            &[42u8; 32][..],
            "test",
            1i64,
            &[1u8; 32][..],
            &[2u8; 64][..],
        ),
    )?;
    writer.execute(
        "DELETE FROM chats WHERE topic_id = ?1",
        [topic_id.as_bytes()],
    )?;

    let remaining_messages: i64 =
        writer.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
    assert_eq!(remaining_messages, 0);

    let reader = DbManager::start_conn(&db_path, DbMode::ReadOnly)?;
    let reader_foreign_keys: i32 = reader.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    assert_eq!(reader_foreign_keys, 1);

    drop(reader);
    drop(writer);
    drop(_manager);
    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[test]
fn dbclient_get_nw_chat_messages_matches_direct_reader() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();

    let profile = profile();
    let alice = contact(21, "Alice");

    client.set_profile(profile.clone())?;
    let inserted_chat = NwChat {
        name: Some("Test chat".to_string()),
        members: vec![
            NwChatMember {
                contact: profile.contact.clone(),
                status: NwChatMemberStatus::Joined,
            },
            NwChatMember {
                contact: alice.clone(),
                status: NwChatMemberStatus::Joined,
            },
        ],
        topic_id: TopicId::from_bytes([9; 32]),
    };

    let runtime = tokio::runtime::Runtime::new()?;
    let via_client = runtime.block_on(async {
        client.add_nw_contact(alice.clone()).await?;
        client.add_nw_chat(inserted_chat.clone()).await?;

        client
            .add_nw_message(NwMessage {
                topic_id: inserted_chat.topic_id,
                author: alice.endpoint_id,
                content: "first".to_string(),
                sent_at: 1,
                message_id: [1; 32],
                signature: iroh::Signature::from_bytes(&[1; 64]),
            })
            .await?;

        client
            .add_nw_message(NwMessage {
                topic_id: inserted_chat.topic_id,
                author: profile.contact.endpoint_id,
                content: "second".to_string(),
                sent_at: 2,
                message_id: [2; 32],
                signature: iroh::Signature::from_bytes(&[2; 64]),
            })
            .await?;

        client.get_nw_chat_messages(inserted_chat.topic_id).await
    })?;

    let direct_reader = new_direct_reader(&db_path)?;
    let via_worker = direct_reader.get_nw_chat_messages(&inserted_chat.topic_id)?;

    assert_eq!(via_client, via_worker);

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[test]
fn concurrent_message_writes_leave_one_complete_canonical_ledger() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();
    let profile = profile();
    let alice = contact(22, "Alice");
    let topic_id = TopicId::from_bytes([22; 32]);
    let chat = NwChat {
        name: Some("Concurrent ledger".to_string()),
        members: vec![
            NwChatMember {
                contact: profile.contact.clone(),
                status: NwChatMemberStatus::Joined,
            },
            NwChatMember {
                contact: alice.clone(),
                status: NwChatMemberStatus::Joined,
            },
        ],
        topic_id,
    };
    client.set_profile(profile.clone())?;

    let runtime = tokio::runtime::Runtime::new()?;
    let (head, messages, final_sample) = runtime.block_on(async {
        client.add_nw_contact(alice.clone()).await?;
        client.add_nw_chat(chat).await?;

        let mut writes = tokio::task::JoinSet::new();
        for index in 0..24u8 {
            let client = client.clone();
            let message = NwMessage {
                topic_id,
                author: if index % 2 == 0 {
                    alice.endpoint_id
                } else {
                    profile.contact.endpoint_id
                },
                content: format!("concurrent {index}"),
                sent_at: i64::from(24 - index),
                message_id: [index + 1; 32],
                signature: iroh::Signature::from_bytes(&[index; 64]),
            };
            writes.spawn(async move { client.add_nw_message(message).await });
        }

        while let Some(result) = writes.join_next().await {
            result??;
        }

        let head = client.get_nw_chat_ledger_head(topic_id).await?;
        let messages = client.get_nw_chat_message_range(topic_id, 0, 24).await?;
        let final_sample = client
            .get_nw_chat_chain_samples(topic_id, vec![23])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing final chain sample"))?;
        anyhow::Ok((head, messages, final_sample))
    })?;

    assert_eq!(head.message_count, 24);
    assert_eq!(messages.len(), 24);
    for (expected_seq, sequenced_message) in messages.iter().enumerate() {
        assert_eq!(sequenced_message.seq, expected_seq as u64);
    }
    assert_eq!(head.head_hash, final_sample.chain_hash);

    drop(runtime);
    drop(manager);
    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[tokio::test]
async fn sync_read_methods_return_error_in_async_runtime() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();

    let error = client
        .get_nw_chats_sync()
        .expect_err("sync read should fail inside async runtime");

    assert!(
        error.to_string().contains("called from async runtime"),
        "unexpected error: {error}"
    );

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

#[tokio::test]
async fn sync_write_methods_return_error_in_async_runtime() -> Result<()> {
    let db_path = temp_db_path();
    let manager = DbManager::spawn(db_path.to_string_lossy().into_owned())?;
    let client = manager.spawn_client_raw();

    let error = client
        .add_nw_contact_sync(NwContact {
            name: "AsyncMisuse".to_string(),
            endpoint_id: EndpointId::from(SecretKey::from_bytes(&[31; 32]).public()),
        })
        .expect_err("sync write should fail inside async runtime");

    assert!(
        error.to_string().contains("called from async runtime"),
        "unexpected error: {error}"
    );

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}
