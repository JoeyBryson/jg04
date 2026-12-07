use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use iroh::SecretKey;
use iroh_gossip::proto::TopicId;
use rust_api::network::{NwChat, NwChatMember, NwChatMemberStatus, NwContact};
use rust_api::testing_utilities::signed_message_for_test;
use rust_api::ui::UiSender;

mod common;
use common::{TestNetwork, TestNode};

fn contact(secret_key: &SecretKey, name: &str) -> NwContact {
    NwContact {
        name: name.to_owned(),
        endpoint_id: secret_key.public(),
    }
}

fn parse_topic_id(chat_id: &str) -> Result<TopicId> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(chat_id, &mut bytes)?;
    Ok(TopicId::from_bytes(bytes))
}

fn wait_until(
    description: &str,
    timeout: Duration,
    mut predicate: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for {description}")
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn chat_is_joined(node: &TestNode, topic_id: TopicId, member_count: usize) -> Result<bool> {
    let chats = node.db_client.get_nw_chats_sync()?;
    Ok(chats
        .iter()
        .find(|chat| chat.topic_id == topic_id)
        .is_some_and(|chat| {
            chat.members.len() == member_count
                && chat
                    .members
                    .iter()
                    .all(|member| member.status == NwChatMemberStatus::Joined)
        }))
}

#[test]
fn offline_member_catches_up_automatically_after_joining() -> Result<()> {
    let network = TestNetwork::spawn()?;
    let alice_key = SecretKey::from_bytes(&[131; 32]);
    let bob_key = SecretKey::from_bytes(&[132; 32]);
    let alice_contact = contact(&alice_key, "Alice");
    let bob_contact = contact(&bob_key, "Bob");

    // Alice starts alone, but already knows Bob's contact so she can create an
    // invitation for his identity. No protocol messages or database rows are
    // constructed directly by the test.
    let alice =
        network.spawn_node_with_key("Alice", alice_key.clone(), vec![bob_contact.clone()])?;
    let chat_id = alice.nw_core.create_chat(
        vec![NwChatMember {
            contact: bob_contact.clone(),
            status: NwChatMemberStatus::Pending,
        }],
        Some("offline catch-up".to_owned()),
    )?;
    let topic_id = parse_topic_id(&chat_id)?;

    wait_until(
        "Alice's gossip session status",
        Duration::from_secs(5),
        || Ok(alice.nw_core.network_status().gossip_session_count == 1),
    )?;

    // This is an ordinary public send. Alice persists and broadcasts it while
    // Bob's endpoint and chat session do not exist, so gossip cannot deliver it.
    alice
        .nw_core
        .send_message("sent while Bob was offline".to_owned(), topic_id)?;
    assert_eq!(
        alice.db_client.get_ui_chat_messages(chat_id.clone())?.len(),
        1
    );

    // Bob starts afterward with Alice already in his contact list. Alice's
    // existing invite retry loop eventually delivers the chat invitation;
    // acceptance makes Bob Joined on his own database and Alice marks him
    // Joined only after receiving the acceptance acknowledgement.
    let bob = network.spawn_node_with_key("Bob", bob_key, vec![alice_contact.clone()])?;
    assert_eq!(bob.nw_core.network_status().gossip_session_count, 0);

    wait_until(
        "Bob's invitation acceptance",
        Duration::from_secs(25),
        || Ok(chat_is_joined(&alice, topic_id, 2)? && chat_is_joined(&bob, topic_id, 2)?),
    )?;
    wait_until(
        "Bob's gossip session status",
        Duration::from_secs(5),
        || Ok(bob.nw_core.network_status().gossip_session_count == 1),
    )?;
    assert_eq!(alice.nw_core.network_status().gossip_session_count, 1);

    // NeighborUp is the automatic sync trigger. No NwCore sync call is made.
    wait_until(
        "Bob's automatic synchronization",
        Duration::from_secs(25),
        || Ok(bob.db_client.get_ui_chat_messages(chat_id.clone())?.len() == 1),
    )?;

    let alice_messages = alice.db_client.get_ui_chat_messages(chat_id.clone())?;
    let bob_messages = bob.db_client.get_ui_chat_messages(chat_id.clone())?;
    let (alice_head, bob_head) = network.runtime().block_on(async {
        anyhow::Ok((
            alice.db_client.get_nw_chat_ledger_head(topic_id).await?,
            bob.db_client.get_nw_chat_ledger_head(topic_id).await?,
        ))
    })?;

    assert_eq!(
        bob_messages
            .iter()
            .map(|message| (&message.content, message.sent_at))
            .collect::<Vec<_>>(),
        alice_messages
            .iter()
            .map(|message| (&message.content, message.sent_at))
            .collect::<Vec<_>>()
    );
    assert_eq!(bob_messages.len(), 1);
    assert_eq!(bob_messages[0].content, "sent while Bob was offline");
    assert_eq!(alice_head.message_count, 1);
    assert_eq!(alice_head, bob_head);

    Ok(())
}

#[test]
fn head_hint_resynchronizes_continuously_connected_peers() -> Result<()> {
    let network = TestNetwork::spawn()?;
    let alice_key = SecretKey::from_bytes(&[141; 32]);
    let bob_key = SecretKey::from_bytes(&[142; 32]);
    let alice_contact = contact(&alice_key, "Alice");
    let bob_contact = contact(&bob_key, "Bob");

    let alice =
        network.spawn_node_with_key("Alice", alice_key.clone(), vec![bob_contact.clone()])?;
    let chat_id = alice.nw_core.create_chat(
        vec![NwChatMember {
            contact: bob_contact,
            status: NwChatMemberStatus::Pending,
        }],
        Some("continuous head hint sync".to_owned()),
    )?;
    let topic_id = parse_topic_id(&chat_id)?;
    let bob = network.spawn_node_with_key("Bob", bob_key, vec![alice_contact])?;

    wait_until(
        "continuous peers to join the chat",
        Duration::from_secs(25),
        || Ok(chat_is_joined(&alice, topic_id, 2)? && chat_is_joined(&bob, topic_id, 2)?),
    )?;

    alice
        .nw_core
        .send_message("gossip barrier".to_owned(), topic_id)?;
    wait_until(
        "both peers to receive the gossip barrier",
        Duration::from_secs(15),
        || {
            Ok(alice
                .db_client
                .get_ui_chat_messages(chat_id.clone())?
                .iter()
                .any(|message| message.content == "gossip barrier")
                && bob
                    .db_client
                    .get_ui_chat_messages(chat_id.clone())?
                    .iter()
                    .any(|message| message.content == "gossip barrier"))
        },
    )?;

    let database_only_message = signed_message_for_test(
        &alice_key,
        topic_id,
        "Alice ledger-only message".to_owned(),
        500,
    )?;
    network
        .runtime()
        .block_on(alice.db_client.add_nw_message(database_only_message))?;
    assert_eq!(
        alice.db_client.get_ui_chat_messages(chat_id.clone())?.len(),
        2
    );
    assert_eq!(
        bob.db_client.get_ui_chat_messages(chat_id.clone())?.len(),
        1
    );

    bob.nw_core
        .send_message("Bob head-hint trigger".to_owned(), topic_id)?;

    let (alice_head, bob_head) = wait_for_matching_heads(&network, &alice, &bob, topic_id, 3)?;
    assert_eq!(alice_head, bob_head);

    let bob_messages = bob.db_client.get_ui_chat_messages(chat_id)?;
    assert!(bob_messages.iter().any(|message| {
        message.content == "Alice ledger-only message"
            && matches!(
                &message.sender,
                UiSender::Other(contact) if contact.name == "Alice"
            )
    }));

    Ok(())
}

#[test]
fn divergent_ledgers_sync_multiple_batches_and_relay_third_party_messages() -> Result<()> {
    const MESSAGES_PER_SIDE: usize = 35;

    let network = TestNetwork::spawn()?;
    let alice_key = SecretKey::from_bytes(&[151; 32]);
    let bob_key = SecretKey::from_bytes(&[152; 32]);
    let carol_key = SecretKey::from_bytes(&[153; 32]);
    let alice_contact = contact(&alice_key, "Alice");
    let bob_contact = contact(&bob_key, "Bob");
    let carol_contact = contact(&carol_key, "Carol");

    let alice = network.spawn_node_with_key(
        "Alice",
        alice_key.clone(),
        vec![bob_contact.clone(), carol_contact.clone()],
    )?;
    let chat_id = alice.nw_core.create_chat(
        vec![
            NwChatMember {
                contact: bob_contact.clone(),
                status: NwChatMemberStatus::Pending,
            },
            NwChatMember {
                contact: carol_contact.clone(),
                status: NwChatMemberStatus::Pending,
            },
        ],
        Some("divergent ledgers".to_owned()),
    )?;
    let topic_id = parse_topic_id(&chat_id)?;

    let bob = network.spawn_node_with_key(
        "Bob",
        bob_key.clone(),
        vec![alice_contact.clone(), carol_contact.clone()],
    )?;
    let carol = network.spawn_node_with_key(
        "Carol",
        carol_key.clone(),
        vec![alice_contact, bob_contact.clone()],
    )?;
    wait_until(
        "all three invitation acceptances",
        Duration::from_secs(25),
        || {
            Ok(chat_is_joined(&alice, topic_id, 3)?
                && chat_is_joined(&bob, topic_id, 3)?
                && chat_is_joined(&carol, topic_id, 3)?)
        },
    )?;

    let alice_messages = (0..MESSAGES_PER_SIDE)
        .map(|index| {
            signed_message_for_test(
                &alice_key,
                topic_id,
                format!("alice-{index}"),
                (index * 2) as u64,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let bob_messages = (0..MESSAGES_PER_SIDE)
        .map(|index| {
            signed_message_for_test(
                &bob_key,
                topic_id,
                format!("bob-{index}"),
                (index * 2 + 1) as u64,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let relayed_message = signed_message_for_test(
        &carol_key,
        topic_id,
        "carol-authored-and-relayed-by-alice".to_owned(),
        1_000,
    )?;

    network.runtime().block_on(async {
        alice
            .db_client
            .add_nw_message_batch(
                topic_id,
                alice_messages
                    .into_iter()
                    .chain([relayed_message])
                    .collect(),
            )
            .await?;
        bob.db_client
            .add_nw_message_batch(topic_id, bob_messages)
            .await?;
        Ok::<_, anyhow::Error>(())
    })?;

    alice
        .nw_core
        .sync_with_peer(topic_id, bob_contact.endpoint_id)?;

    let (alice_head, bob_head) = wait_for_matching_heads_with_retry(
        &network,
        &alice,
        &bob,
        topic_id,
        bob_contact.endpoint_id,
        MESSAGES_PER_SIDE * 2 + 1,
    )?;
    assert_eq!(alice_head, bob_head);
    assert_eq!(alice_head.message_count, (MESSAGES_PER_SIDE * 2 + 1) as u64);

    let alice_messages = alice.db_client.get_ui_chat_messages(chat_id.clone())?;
    let bob_messages = bob.db_client.get_ui_chat_messages(chat_id.clone())?;
    assert_eq!(
        bob_messages
            .iter()
            .map(|message| (&message.content, message.sent_at))
            .collect::<Vec<_>>(),
        alice_messages
            .iter()
            .map(|message| (&message.content, message.sent_at))
            .collect::<Vec<_>>()
    );
    assert!(bob_messages.iter().any(|message| {
        message.content == "carol-authored-and-relayed-by-alice"
            && matches!(
                &message.sender,
                UiSender::Other(contact) if contact.name == "Carol"
            )
    }));

    alice
        .nw_core
        .sync_with_peer(topic_id, bob_contact.endpoint_id)?;

    alice
        .nw_core
        .sync_with_peer(topic_id, carol_contact.endpoint_id)?;
    let (alice_head, carol_head) = wait_for_matching_heads_with_retry(
        &network,
        &alice,
        &carol,
        topic_id,
        carol_contact.endpoint_id,
        MESSAGES_PER_SIDE * 2 + 1,
    )?;
    assert_eq!(alice_head, carol_head);
    assert_eq!(
        carol.db_client.get_ui_chat_messages(chat_id)?.len(),
        MESSAGES_PER_SIDE * 2 + 1
    );

    Ok(())
}

#[test]
fn sync_rejects_pending_and_non_member_peers() -> Result<()> {
    let network = TestNetwork::spawn()?;
    let alice_key = SecretKey::from_bytes(&[133; 32]);
    let bob_contact = contact(&SecretKey::from_bytes(&[134; 32]), "Bob");

    let alice =
        network.spawn_node_with_key("Alice", alice_key.clone(), vec![bob_contact.clone()])?;
    let chat_id = alice.nw_core.create_chat(
        vec![NwChatMember {
            contact: bob_contact.clone(),
            status: NwChatMemberStatus::Pending,
        }],
        Some("members only".to_owned()),
    )?;
    let topic_id = parse_topic_id(&chat_id)?;

    alice
        .nw_core
        .sync_with_peer(topic_id, bob_contact.endpoint_id)?;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        network
            .runtime()
            .block_on(alice.db_client.get_nw_chat_ledger_head(topic_id))?
            .message_count,
        0
    );

    // Carol is neither a contact nor a member, and Bob has not joined yet.
    let carol = network.spawn_node("Carol")?;
    let carol_profile = carol.db_client.get_nw_profile_sync()?;
    let alice_contact = NwContact {
        name: "Alice".to_owned(),
        endpoint_id: alice_key.public(),
    };
    network.runtime().block_on(async {
        carol
            .db_client
            .add_nw_contact(alice_contact.clone())
            .await?;
        carol
            .db_client
            .add_nw_chat(NwChat {
                name: Some("members only".to_owned()),
                topic_id,
                members: vec![
                    NwChatMember {
                        contact: alice_contact,
                        status: NwChatMemberStatus::Joined,
                    },
                    NwChatMember {
                        contact: carol_profile.contact,
                        status: NwChatMemberStatus::Joined,
                    },
                ],
            })
            .await?;
        Ok::<_, anyhow::Error>(())
    })?;

    carol.nw_core.sync_with_peer(topic_id, alice_key.public())?;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        network
            .runtime()
            .block_on(carol.db_client.get_nw_chat_ledger_head(topic_id))?
            .message_count,
        0
    );

    Ok(())
}

fn wait_for_matching_heads(
    network: &TestNetwork,
    first: &TestNode,
    second: &TestNode,
    topic_id: TopicId,
    expected_count: usize,
) -> Result<(
    rust_api::network::NwLedgerHead,
    rust_api::network::NwLedgerHead,
)> {
    let mut heads = None;
    wait_until(
        "matching synchronization heads",
        Duration::from_secs(25),
        || {
            let current = network.runtime().block_on(async {
                anyhow::Ok((
                    first.db_client.get_nw_chat_ledger_head(topic_id).await?,
                    second.db_client.get_nw_chat_ledger_head(topic_id).await?,
                ))
            })?;
            let matched =
                current.0 == current.1 && current.0.message_count == expected_count as u64;
            heads = matched.then_some(current);
            Ok(matched)
        },
    )?;
    Ok(heads.expect("matching heads were observed"))
}

fn wait_for_matching_heads_with_retry(
    network: &TestNetwork,
    source: &TestNode,
    target: &TestNode,
    topic_id: TopicId,
    peer: iroh::EndpointId,
    expected_count: usize,
) -> Result<(
    rust_api::network::NwLedgerHead,
    rust_api::network::NwLedgerHead,
)> {
    let mut heads = None;
    wait_until(
        "matching synchronization heads after a later trigger",
        Duration::from_secs(25),
        || {
            let current = network.runtime().block_on(async {
                anyhow::Ok((
                    source.db_client.get_nw_chat_ledger_head(topic_id).await?,
                    target.db_client.get_nw_chat_ledger_head(topic_id).await?,
                ))
            })?;
            if current.0 == current.1 && current.0.message_count == expected_count as u64 {
                heads = Some(current);
                return Ok(true);
            }

            source.nw_core.sync_with_peer(topic_id, peer)?;
            Ok(false)
        },
    )?;
    Ok(heads.expect("matching heads were observed"))
}
