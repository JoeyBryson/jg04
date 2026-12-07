//! database writes
//! For database design read ../sql/schema.sql
//! Quick function summary (inputs -> output):
//! - `set_nw_profile(profile: NwProfile) -> Result<()>`
//! - `add_nw_message(message: NwMessage) -> Result<()>`
//! - `add_nw_contact(contact: NwContact) -> Result<()>`
//! - `add_ui_contact(contact: UiContact) -> Result<()>`
//! - `add_nw_chat(chat: NwChat) -> Result<()>`
//! - `update_contact_name(endpoint_id: EndpointId, name: String) -> Result<()>`
//! - `update_chat_members(topic_id: TopicId, members: Vec<NwChatMember>) -> Result<()>`
//! - `mark_nw_chat_member_joined(topic_id: TopicId, endpoint_id: EndpointId) -> Result<()>`
//! - `add_chat_ui(contacts: Vec<UiContact>, name: Option<String>) -> Result<String>`
//! - `reset_database() -> Result<()>`

use super::DbWriter;
use crate::network::MAX_CHAT_MESSAGE_CONTENT_BYTES;
use crate::network::{NwChat, NwChatMember, NwChatMemberStatus, NwContact, NwMessage, NwProfile};
use crate::ui::UiContact;
use anyhow::{Context, Result, anyhow, bail};
use iroh::EndpointId;
use iroh_gossip::proto::TopicId;
use rusqlite::{OptionalExtension, TransactionBehavior};
use std::collections::HashSet;

struct LedgerRow {
    id: i64,
    message_id: [u8; 32],
    seq: Option<i64>,
    chain_hash: Option<Vec<u8>>,
}

fn ledger_genesis(topic_id: &TopicId) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jg04-ledger-genesis-v1");
    hasher.update(topic_id.as_bytes());
    *hasher.finalize().as_bytes()
}

fn ledger_entry_hash(previous_hash: &[u8; 32], message_id: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jg04-ledger-entry-v1");
    hasher.update(previous_hash);
    hasher.update(message_id);
    *hasher.finalize().as_bytes()
}

impl DbWriter {
    pub fn set_nw_profile(&self, profile: NwProfile) -> Result<()> {
        let endpoint_bytes = profile.contact.endpoint_id.as_bytes();
        let secret_bytes = profile.secret_key.to_bytes();
        let profile_name = profile.contact.name.clone();

        let inserted = self.conn.execute(
            "
            INSERT INTO user_profile (id, endpoint_id, secret_key, contact_name)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(id) DO NOTHING
            ",
            (1, endpoint_bytes, secret_bytes, profile_name.clone()),
        )?;

        if inserted == 0 {
            bail!("network profile is already set")
        }

        let contact_inserted = self.conn.execute(
            "INSERT INTO contacts (endpoint_id, contact_name)
             VALUES (?1, ?2)
             ON CONFLICT(endpoint_id) DO NOTHING",
            (endpoint_bytes, profile_name.clone()),
        )?;

        if contact_inserted == 1 {
            return Ok(());
        }

        let existing_contact_name = self.conn.query_row(
            "SELECT contact_name
             FROM contacts
             WHERE endpoint_id = ?1",
            [profile.contact.endpoint_id.as_slice()],
            |row| row.get::<_, String>(0),
        )?;

        if existing_contact_name == profile_name {
            return Ok(());
        }

        bail!("conflicting contact already exists for profile endpoint")
    }

    pub fn add_nw_message(&mut self, message: NwMessage) -> Result<()> {
        if message.content.len() > MAX_CHAT_MESSAGE_CONTENT_BYTES {
            bail!("chat message content exceeds the maximum size")
        }
        let message_id = message.message_id;

        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to start message transaction")?;

        let already_exists = transaction
            .query_row(
                "SELECT 1 FROM messages WHERE topic_id = ?1 AND message_id = ?2",
                (message.topic_id.as_bytes(), &message_id[..]),
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if already_exists {
            transaction
                .commit()
                .context("failed to finish duplicate message transaction")?;
            return Ok(());
        }

        let is_joined_member: bool = transaction.query_row(
            "SELECT EXISTS (
                 SELECT 1
                 FROM chat_members cm
                 JOIN contacts c ON c.endpoint_id = cm.endpoint_id
                 WHERE cm.topic_id = ?1
                   AND cm.endpoint_id = ?2
                   AND cm.status = ?3
             )",
            (
                message.topic_id.as_bytes(),
                message.author.as_bytes(),
                NwChatMemberStatus::Joined,
            ),
            |row| row.get(0),
        )?;
        if !is_joined_member {
            bail!("message author is not a joined member of the chat")
        }

        transaction
            .execute(
                "INSERT INTO messages (
                     topic_id, endpoint_id, content, sent_at, message_id, signature
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    message.topic_id.as_bytes(),
                    message.author.as_bytes(),
                    &message.content,
                    message.sent_at,
                    &message_id[..],
                    &message.signature.to_bytes(),
                ),
            )
            .context("failed to insert message")?;

        let ledger_rows = {
            let mut statement = transaction.prepare(
                "SELECT id, message_id, seq, chain_hash
                 FROM messages
                 WHERE topic_id = ?1
                 ORDER BY sent_at ASC, endpoint_id ASC, message_id ASC",
            )?;
            statement
                .query_map([message.topic_id.as_bytes()], |row| {
                    Ok(LedgerRow {
                        id: row.get(0)?,
                        message_id: row.get(1)?,
                        seq: row.get(2)?,
                        chain_hash: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let inserted_position = ledger_rows
            .iter()
            .position(|row| row.message_id == message_id)
            .context("inserted message missing from canonical ledger")?;

        // Existing rows use their old rank: rows after the new entry move back
        // by one position when checking whether the stored prefix is reusable.
        let first_invalid_old_row = ledger_rows.iter().enumerate().find_map(|(index, row)| {
            if index == inserted_position {
                return None;
            }

            let old_rank = if index < inserted_position {
                index
            } else {
                index - 1
            };
            let has_valid_hash =
                matches!(row.chain_hash.as_deref(), Some(hash) if hash.len() == 32);

            (row.seq != Some(old_rank as i64) || !has_valid_hash).then_some(index)
        });
        let rehash_start = first_invalid_old_row
            .map(|index| index.min(inserted_position))
            .unwrap_or(inserted_position);

        let mut previous_hash = if rehash_start == 0 {
            ledger_genesis(&message.topic_id)
        } else {
            ledger_rows[rehash_start - 1]
                .chain_hash
                .as_deref()
                .context("canonical ledger prefix has no chain hash")?
                .try_into()
                .context("canonical ledger prefix has a malformed chain hash")?
        };

        for (index, row) in ledger_rows.iter().enumerate().skip(rehash_start) {
            let seq = i64::try_from(index).context("chat ledger exceeds sequence range")?;
            let chain_hash = ledger_entry_hash(&previous_hash, &row.message_id);
            let updated = transaction
                .execute(
                    "UPDATE messages SET seq = ?1, chain_hash = ?2 WHERE id = ?3",
                    (seq, &chain_hash[..], row.id),
                )
                .context("failed to update canonical ledger suffix")?;
            if updated != 1 {
                bail!("message disappeared while updating canonical ledger")
            }
            previous_hash = chain_hash;
        }

        transaction
            .commit()
            .context("failed to commit message and ledger transaction")?;

        Ok(())
    }

    pub fn add_nw_message_batch(
        &mut self,
        topic_id: TopicId,
        messages: Vec<NwMessage>,
    ) -> Result<()> {
        if messages.iter().any(|message| message.topic_id != topic_id) {
            bail!("message batch contains a message for another chat")
        }
        for message in &messages {
            if message.content.len() > MAX_CHAT_MESSAGE_CONTENT_BYTES {
                bail!("chat message content exceeds the maximum size")
            }
        }

        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to start message batch transaction")?;
        let mut batch_ids = HashSet::new();
        let mut inserted_ids = HashSet::new();

        for message in messages {
            let message_id = message.message_id;
            if !batch_ids.insert(message_id) {
                continue;
            }

            let already_exists = transaction
                .query_row(
                    "SELECT 1 FROM messages WHERE topic_id = ?1 AND message_id = ?2",
                    (topic_id.as_bytes(), &message_id[..]),
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if already_exists {
                continue;
            }

            let is_joined_member: bool = transaction.query_row(
                "SELECT EXISTS (
                     SELECT 1
                     FROM chat_members cm
                     JOIN contacts c ON c.endpoint_id = cm.endpoint_id
                     WHERE cm.topic_id = ?1
                       AND cm.endpoint_id = ?2
                       AND cm.status = ?3
                 )",
                (
                    topic_id.as_bytes(),
                    message.author.as_bytes(),
                    NwChatMemberStatus::Joined,
                ),
                |row| row.get(0),
            )?;
            if !is_joined_member {
                bail!("message author is not a joined member of the chat")
            }

            transaction
                .execute(
                    "INSERT INTO messages (
                         topic_id, endpoint_id, content, sent_at, message_id, signature
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    (
                        topic_id.as_bytes(),
                        message.author.as_bytes(),
                        &message.content,
                        message.sent_at,
                        &message_id[..],
                        &message.signature.to_bytes(),
                    ),
                )
                .context("failed to insert message batch entry")?;
            inserted_ids.insert(message_id);
        }

        if inserted_ids.is_empty() {
            transaction
                .commit()
                .context("failed to commit duplicate message batch")?;
            return Ok(());
        }

        let ledger_rows = {
            let mut statement = transaction.prepare(
                "SELECT id, message_id, seq, chain_hash
                 FROM messages
                 WHERE topic_id = ?1
                 ORDER BY sent_at ASC, endpoint_id ASC, message_id ASC",
            )?;
            statement
                .query_map([topic_id.as_bytes()], |row| {
                    Ok(LedgerRow {
                        id: row.get(0)?,
                        message_id: row.get(1)?,
                        seq: row.get(2)?,
                        chain_hash: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let rehash_start = ledger_rows
            .iter()
            .position(|row| inserted_ids.contains(&row.message_id))
            .context("inserted batch messages missing from canonical ledger")?;
        let mut previous_hash = if rehash_start == 0 {
            ledger_genesis(&topic_id)
        } else {
            let previous = &ledger_rows[rehash_start - 1];
            if previous.seq != Some((rehash_start - 1) as i64) {
                bail!("canonical ledger prefix sequence is invalid")
            }
            previous
                .chain_hash
                .as_deref()
                .context("canonical ledger prefix has no chain hash")?
                .try_into()
                .context("canonical ledger prefix has a malformed chain hash")?
        };

        for (index, row) in ledger_rows.iter().enumerate().skip(rehash_start) {
            let seq = i64::try_from(index).context("chat ledger exceeds sequence range")?;
            let chain_hash = ledger_entry_hash(&previous_hash, &row.message_id);
            let updated = transaction
                .execute(
                    "UPDATE messages SET seq = ?1, chain_hash = ?2 WHERE id = ?3",
                    (seq, &chain_hash[..], row.id),
                )
                .context("failed to update canonical ledger suffix for batch")?;
            if updated != 1 {
                bail!("message disappeared while updating canonical ledger")
            }
            previous_hash = chain_hash;
        }

        transaction
            .commit()
            .context("failed to commit message batch and ledger")?;
        Ok(())
    }

    pub fn add_nw_contact(&self, contact: NwContact) -> Result<()> {
        let inserted = self.conn.execute(
            "INSERT INTO contacts (endpoint_id, contact_name)
             VALUES (?1, ?2)
             ON CONFLICT(endpoint_id) DO NOTHING",
            (contact.endpoint_id.as_slice(), contact.name.clone()),
        )?;

        if inserted == 1 {
            return Ok(());
        }

        let existing_name = self.conn.query_row(
            "SELECT contact_name
             FROM contacts
             WHERE endpoint_id = ?1",
            [contact.endpoint_id.as_slice()],
            |row| row.get::<_, String>(0),
        )?;

        if existing_name == contact.name {
            return Ok(());
        }

        bail!("conflicting contact already exists")
    }

    pub fn add_ui_contact(&self, contact: UiContact) -> Result<()> {
        let endpoint_id: EndpointId = contact.endpoint_id.parse()?;
        self.conn.execute(
            "INSERT INTO contacts (endpoint_id, contact_name)
             VALUES (?1, ?2)",
            (endpoint_id.as_slice(), contact.name),
        )?;

        Ok(())
    }

    pub fn add_nw_chat(&mut self, chat: NwChat) -> Result<()> {
        let transaction = self
            .conn
            .transaction()
            .context("failed to start transaction")?;

        let inserted_chat = transaction
            .execute(
                "INSERT INTO chats (topic_id, chat_name)
                 VALUES (?1, ?2)
                 ON CONFLICT(topic_id) DO NOTHING",
                (chat.topic_id.as_bytes(), chat.name.clone()),
            )
            .context("failed to insert chat")?;

        if inserted_chat == 0 {
            let existing_name = transaction
                .query_row(
                    "SELECT chat_name
                     FROM chats
                     WHERE topic_id = ?1",
                    [chat.topic_id.as_bytes()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .ok_or_else(|| anyhow!("chat exists but could not be loaded"))?;

            let existing_members = transaction
                .prepare(
                    "SELECT endpoint_id, status
                     FROM chat_members
                     WHERE topic_id = ?1
                     ORDER BY endpoint_id",
                )?
                .query_map([chat.topic_id.as_bytes()], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, NwChatMemberStatus>(1)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut requested_members = chat
                .members
                .iter()
                .map(|member| {
                    (
                        member.contact.endpoint_id.as_bytes().to_vec(),
                        member.status,
                    )
                })
                .collect::<Vec<_>>();

            requested_members.sort_unstable_by(|left, right| left.0.cmp(&right.0));

            if existing_name == chat.name && existing_members == requested_members {
                transaction.commit()?;
                return Ok(());
            }

            return Err(anyhow!("conflicting chat already exists"));
        }

        for member in chat.members {
            transaction
                .execute(
                    "INSERT INTO chat_members (topic_id, endpoint_id, status)
                     VALUES (?1, ?2, ?3)",
                    (
                        chat.topic_id.as_bytes(),
                        member.contact.endpoint_id.as_bytes(),
                        member.status,
                    ),
                )
                .context("failed to insert chat member")?;
        }

        transaction
            .commit()
            .context("failed to commit chat transaction")?;

        Ok(())
    }

    pub fn update_contact_name(&mut self, endpoint_id: EndpointId, name: String) -> Result<()> {
        let transaction = self
            .conn
            .transaction()
            .context("failed to start transaction")?;

        let updated = transaction
            .execute(
                "UPDATE contacts
                 SET contact_name = ?1
                 WHERE endpoint_id = ?2",
                (name.clone(), endpoint_id.as_bytes()),
            )
            .context("failed to update contact name")?;

        if updated == 0 {
            bail!("contact does not exist")
        }

        transaction
            .execute(
                "UPDATE user_profile
                 SET contact_name = ?1
                 WHERE endpoint_id = ?2",
                (name, endpoint_id.as_bytes()),
            )
            .context("failed to update profile name")?;

        transaction
            .commit()
            .context("failed to commit contact name update")?;

        Ok(())
    }

    pub fn update_chat_members(
        &mut self,
        topic_id: TopicId,
        members: Vec<NwChatMember>,
    ) -> Result<()> {
        if members.is_empty() {
            bail!("chat members cannot be empty")
        }

        let transaction = self
            .conn
            .transaction()
            .context("failed to start transaction")?;

        let exists = transaction
            .query_row(
                "SELECT 1
                 FROM chats
                 WHERE topic_id = ?1",
                [topic_id.as_bytes()],
                |_row| Ok(()),
            )
            .optional()?;

        if exists.is_none() {
            bail!("chat does not exist")
        }

        transaction
            .execute(
                "DELETE FROM chat_members
                 WHERE topic_id = ?1",
                [topic_id.as_bytes()],
            )
            .context("failed to clear chat members")?;

        for member in members {
            transaction
                .execute(
                    "INSERT INTO chat_members (topic_id, endpoint_id, status)
                     VALUES (?1, ?2, ?3)",
                    (
                        topic_id.as_bytes(),
                        member.contact.endpoint_id.as_bytes(),
                        member.status as i32,
                    ),
                )
                .context("failed to insert updated chat member")?;
        }

        transaction
            .commit()
            .context("failed to commit chat member update")?;

        Ok(())
    }

    pub fn mark_nw_chat_member_joined(
        &self,
        topic_id: TopicId,
        endpoint_id: EndpointId,
    ) -> Result<()> {
        let status = self
            .conn
            .query_row(
                "SELECT status
                 FROM chat_members
                 WHERE topic_id = ?1 AND endpoint_id = ?2",
                (topic_id.as_bytes(), endpoint_id.as_bytes()),
                |row| row.get::<_, NwChatMemberStatus>(0),
            )
            .optional()?
            .ok_or_else(|| anyhow!("chat member does not exist"))?;

        if status != NwChatMemberStatus::Joined {
            self.conn.execute(
                "UPDATE chat_members
                 SET status = ?1
                 WHERE topic_id = ?2 AND endpoint_id = ?3",
                (
                    NwChatMemberStatus::Joined,
                    topic_id.as_bytes(),
                    endpoint_id.as_bytes(),
                ),
            )?;
        }

        Ok(())
    }

    pub fn add_chat_ui(
        &mut self,
        contacts: Vec<UiContact>,
        name: Option<String>,
    ) -> Result<String> {
        let my_profile = self.conn.query_row(
            "SELECT endpoint_id, contact_name
                 FROM user_profile
                 WHERE id = 1",
            [],
            |row| Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, String>(1)?)),
        )?;

        let mut members = Vec::with_capacity(contacts.len() + 1);

        members.push(NwChatMember {
            contact: NwContact {
                name: my_profile.1,
                endpoint_id: EndpointId::from_bytes(&my_profile.0)
                    .context("failed to convert profile endpoint ID")?,
            },
            status: NwChatMemberStatus::Joined,
        });

        members.extend(
            contacts
                .into_iter()
                .map(|contact| -> Result<NwChatMember> {
                    Ok(NwChatMember {
                        contact: NwContact {
                            name: contact.name,
                            endpoint_id: contact
                                .endpoint_id
                                .parse()
                                .context("failed to convert UiContact to NwContact")?,
                        },
                        status: NwChatMemberStatus::Pending,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        );

        let topic_id = TopicId::from_bytes(rand::random());

        self.add_nw_chat(NwChat {
            name,
            members,
            topic_id,
        })
        .context("failed to add NwChat")?;

        Ok(topic_id.to_string())
    }

    pub fn reset_database(&mut self) -> Result<()> {
        let transaction = self.conn.transaction()?;

        transaction.execute_batch(
            "
            DELETE FROM user_profile;
            DELETE FROM contacts;
            ",
        )?;

        transaction.commit()?;

        Ok(())
    }
}
