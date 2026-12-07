# JG04 Architecture Reference

## Overview

JG04 is a pre-release decentralized group-chat application built from three principal layers:

```text
Compose Multiplatform application
    |
    | UniFFI-generated Kotlin bindings
    v
Kotlin Multiplatform core library (Gobley)
    |
    | Rust FFI and embedded native library
    v
Rust core (rust_api)
    |-- SQLite: profile, contacts, chats, members, messages
    |-- Iroh: endpoint, routing, authenticated peer connections
    |-- Iroh Gossip: live chat transport
    |-- Control protocol: chat invitations
    `-- Sync protocol: ledger reconciliation
```

Targets:

- Android: arm64-v8a.
- Desktop: Linux x86-64 JVM application.
- iOS source and shell exist, but Kotlin Multiplatform iOS targets are currently disabled.

There is currently no stable database migration or cross-version wire compatibility contract.

## Repository tree

```text
.
|-- composeApp/
|   |-- src/commonMain/kotlin/com/example/jg04/
|   |   |-- state/        AppCore, FFI event bridge, ViewModels
|   |   |-- ui/           Compose screens, navigation, theme, icons
|   |   `-- testing/      Temporary sampling/test utilities
|   |-- src/androidMain/  Android Application and Activity
|   |-- src/jvmMain/      Desktop entry point
|   `-- src/iosMain/      Currently disabled KMP iOS source
|-- core-lib/             Gobley/UniFFI Gradle binding module
|-- rust-core/
|   |-- src/
|   |   |-- database/
|   |   |   |-- mod.rs
|   |   |   |-- client.rs       DbClient API and generated request dispatch
|   |   |   |-- macros.rs       Request/client/worker generation macros
|   |   |   |-- manager.rs      Database connections and worker threads
|   |   |   |-- sample_data_insertions.rs
|   |   |   |-- sql/schema.sql
|   |   |   `-- workers/
|   |   |       |-- mod.rs
|   |   |       |-- ui_reads.rs       UI-facing read queries
|   |   |       |-- nw_reads.rs       Network-domain and ledger reads
|   |   |       |-- writes.rs         Atomic writes and ledger updates
|   |   |       `-- *_test.rs
|   |   |-- network/
|   |   |   |-- mod.rs               Protocol constants and public exports
|   |   |   |-- model.rs             Core network domain types
|   |   |   |-- api/
|   |   |   |   |-- core.rs          Synchronous NwCore facade/runtime
|   |   |   |   `-- ffi.rs           UniFFI-facing adapter
|   |   |   |-- application/service.rs
|   |   |   |-- chat/
|   |   |   |   |-- session.rs       Gossip subscription and receive loop
|   |   |   |   `-- sessions.rs      Chat-session actor
|   |   |   |-- control/
|   |   |   |   |-- protocol.rs      Incoming invite handler
|   |   |   |   |-- invite_delivery.rs
|   |   |   |   `-- messages.rs
|   |   |   |-- messaging/
|   |   |   |   |-- signed.rs        Message signing/verification
|   |   |   |   |-- payload.rs       Gossip payload envelope
|   |   |   |   |-- head_hint.rs     Signed post-commit head hints
|   |   |   |   `-- events.rs
|   |   |   |-- persistence/
|   |   |   |   |-- sessions.rs      Chat/session database stores
|   |   |   |   |-- invites.rs       Pending invite store
|   |   |   |   `-- sync.rs          Sync authorization/ledger store
|   |   |   `-- sync/
|   |   |       |-- model.rs         Wire types and prefix sampling
|   |   |       |-- protocol.rs      Incoming sync responder
|   |   |       |-- initiator.rs     Outgoing reconciliation
|   |   |       `-- scheduler.rs     Per-topic sync actor
|   |   |-- ui/           UI-facing FFI records
|   |   |-- notifications UI event callbacks over UniFFI
|   |   `-- lib.rs        Crate exports and scaffolding
|   |-- tests/            Multi-node networking and ledger integration tests
|   `-- Cargo.toml        rust_api package
|-- iosApp/               Native iOS shell
|-- gradle/               Version catalog and wrapper
`-- root *.md             Design, audit, synchronization, and implementation reports
```

## Startup and ownership

The Android `App` application object initializes a database path and calls `AppCore.initialize`.
On desktop, the JVM entry point provides the platform database path and starts the Compose UI.

`AppCore` owns:

- One `DbManager`.
- One optional `NwCoreInterface` after a profile exists.
- Native-to-UI event listener registration.
- Platform network-change forwarding.

`DbManager::spawn` creates or updates the schema and starts one reader worker and one writer worker,
each with a dedicated SQLite connection. All normal database operations pass through `DbClient`
channels. The writer connection serializes mutations.

`NwCore::spawn` creates a retained Tokio runtime and `NwService`. `NwService` binds one Iroh endpoint
and one router with:

- `jg04/ctrl/0`: chat invitation protocol.
- `jg04/sync/1`: ledger synchronization protocol.
- `iroh_gossip::ALPN`: chat gossip.

Shutdown is propagated through the sync scheduler, chat-session actor, invitation actor, and router.

## Rust network model

Key types in `rust-core/src/network/model.rs`:

```text
NwProfile       SecretKey + local NwContact
NwContact       Display name + EndpointId
NwChat          Optional name + TopicId + Vec<NwChatMember>
NwChatMember    Contact + Pending/Joined status
NwMessage       Topic, author, content, sent_at, message_id, signature
NwLedgerHead    Message count + final chain hash
NwChainSample   Sequence + chain hash
NwSequencedMessage
                Sequence + NwMessage
```

The local profile endpoint is stored in `user_profile` and also in `contacts`. Chat membership always
includes the local contact. Internal Rust code uses binary IDs; the UI boundary uses hex strings.

## Chat creation and invitation flow

```text
UI selection of UiContact values
  -> NwCoreInterface::create_chat
  -> NwService::create_chat
  -> ChatSessionsHandle::request_create_chat
  -> actor appends local Joined member
  -> chat is persisted
  -> gossip ChatSession is subscribed
  -> ChatInvitesHandle delivers pending members
  -> recipient ControlProtocol persists chat and starts session
  -> ChatInviteAccepted response
  -> sender changes member Pending -> Joined
```

Invitation delivery is an actor scheduled every five seconds. It derives pending work from chats whose
remote members are not joined. A delivery attempt uses a one-stream postcard request over the control
ALPN with a five-second timeout. Successful acknowledgment changes the persisted member status.

Incoming invitation handling is in `network/control/protocol.rs`. It currently accepts the supplied
chat, starts a session, and sends `ChatInviteAccepted` after `ChatSessionsHandle` reports the session
has been added.

## Live message path

`ChatSession` is one active gossip subscription per topic. Sending a message:

1. `NwService` creates `MessageDraft` with Unix-millisecond `sent_at`.
2. `sign_message` validates content size and timestamp.
3. The signed payload binds `topic_id`, `sent_at`, and `content`.
4. `author` is the signing endpoint and `message_id` is BLAKE3 over the author plus payload.
5. `SessionStore` writes the message and derives the updated ledger in one transaction.
6. A head hint is signed after the persisted ledger head is known.
7. `GossipPayload::Chat { message, head_hint }` is serialized with postcard and broadcast.

Receiving a gossip payload verifies:

- Message signature, expected topic, content limit, timestamp, and deterministic ID.
- Head-hint signature and topic.
- That message and head hint have the same author.
- Current joined membership at the database write boundary.

The embedded author remains the identity through relayed delivery; `delivered_from` is not used as
message authorship. Duplicate `(topic_id, message_id)` rows are no-ops.

## Database and canonical ledger

`rust-core/src/database/sql/schema.sql` contains:

```text
user_profile(id=1, endpoint_id, secret_key, contact_name)
contacts(endpoint_id PK, contact_name)
chats(topic_id PK, chat_name)
chat_members(topic_id, endpoint_id, status)
messages(id, topic_id, endpoint_id, content, sent_at,
         message_id, signature, seq, chain_hash)
```

Foreign-key behavior:

- Chat members reference chats and contacts.
- Messages reference chats and contacts.
- Deleting a chat cascades to members and messages.
- A trigger deletes chats associated with a deleted member.
- Historical message authorship restricts contact deletion if messages still reference that author.

Every chat has one canonical ledger ordered by:

```text
sent_at ASC, endpoint_id bytes ASC, message_id bytes ASC
```

The empty-chain genesis and entry hash are domain separated:

```text
genesis = BLAKE3("jg04-ledger-genesis-v1" || topic_id)
entry   = BLAKE3("jg04-ledger-entry-v1" || previous_hash || message_id)
```

The writer inserts a message, computes its canonical position, reuses the valid prefix, and rewrites
the affected suffix within one immediate SQLite transaction. Batch insertion performs the same work
for synchronization input with one deduplicated transaction. `seq` and `chain_hash` are derived state.

## Synchronization

The sync protocol uses `jg04/sync/1`, postcard serialization, 256 KiB read limits, and a 30-second
session timeout. Each stream carries one request and response:

```text
SyncAction::Head             -> responder ledger summary
SyncAction::Push(messages)   -> responder verifies and stores batch
SyncAction::Pull(start_seq)  -> responder returns up to 32 messages
```

Reconciliation:

1. Both ledger heads and exponentially spaced samples are compared.
2. Samples use sequences `0, 1, 3, 7, ...` plus the tail.
3. The latest matching sample selects the exchange start.
4. The initiator uploads its suffix, then downloads the peer suffix in batches.
5. Heads are fetched again; a non-matching final head fails the attempt.

Every request is authorized against the authenticated `connection.remote_id()` and persisted
`Joined` membership. Unknown chats and unauthorized members receive the same rejection response.

## Automatic sync scheduling

`ChatSession` forwards two trigger sources to `SyncHandle`:

- `GossipEvent::NeighborUp(peer)`.
- A verified head-hint mismatch with a signed author that is also a current direct neighbor.

For `NeighborUp`, the lower `EndpointId` initiates. `SyncHandle` owns an actor with one active sync per
topic; concurrent requests for that topic are coalesced. The scheduler starts attempts as spawned tasks,
logs completion, and clears the active marker for later triggers. A trigger is not a completion receipt.

The gossip bootstrap list contains joined, remote members, is shuffled, and is capped at five peers.
Stored membership remains the authoritative authorization list; bootstrap candidates are connectivity
hints only.

## FFI and Kotlin state

UniFFI records in `rust-core/src/ui/mod.rs` are:

```text
UiProfile, UiContact, UiChatHeader, UiChatData, UiMessage, UiSender
```

`DbClient` exposes synchronous UniFFI reads/writes for Kotlin and async methods for Rust networking.
Sync Rust database methods reject use from inside an active async runtime.

Successful database writes emit `UiEvent` callbacks:

```text
ChatHeadersChanged
ContactsChanged
ChatDataChanged { topic_id }
```

`UiEventListenerImpl` forwards these into shared invalidation flows consumed by `HomePageVM`,
`ChatPageVM`, `NewChatPageVM`, and `ProfileVM`. Screens observe `StateFlow` state and render through
Navigation 3 routes defined in `composeApp/.../ui/Navigation.kt`.

## Build integration

`core-lib/build.gradle.kts` uses Gobley Cargo and UniFFI plugins. It builds the Rust crate from
`rust-core/`, embeds the Linux x86-64 JVM native library, builds Android arm64, and publishes:

```text
com.jg04:core-lib
com.jg04:core-lib-jvm
```

`composeApp` consumes these publications from Maven Local; it is not configured as a direct Gradle
project dependency on `core-lib`.

Primary commands:

```bash
cargo test --manifest-path rust-core/Cargo.toml --all-targets
./gradlew :core-lib:publishToMavenLocal
./gradlew :composeApp:jvmTest
./gradlew :composeApp:assembleDebug
```

`rust-core/tests/` covers multi-node chat exchange, `NeighborUp` behavior, manual and automatic sync,
authorization, offline catch-up, multi-batch divergence, and relay. The ledger scale benchmark is
ignored during normal tests and runs explicitly with `--ignored --nocapture`.

## Current scope

Implemented: persistent local profile, contacts, invitations with retry, joined membership, signed
gossip, canonical signed-message ledger, automatic direct-neighbor sync triggers, head hints, and
manual/automatic ledger reconciliation.

The root architecture reports record product and protocol decisions in greater detail. They are
historical documents and may describe intermediate states; the concrete current behavior is defined by
`rust-core/src/` and the integration tests.
