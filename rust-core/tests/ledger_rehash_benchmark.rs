use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use iroh::{SecretKey, Signature};
use iroh_gossip::proto::TopicId;
use rust_api::database::client::DbClient;
use rust_api::network::{
    NwChat, NwChatMember, NwChatMemberStatus, NwContact, NwMessage, NwProfile,
};

#[allow(dead_code)]
mod common;
use common::spawn_test_db_manager;

// This is intentionally ignored: it is for architecture/capacity decisions, not every test run.
// Run with: cargo test --test ledger_rehash_benchmark -- --ignored --nocapture
// To smoke-test one size: JG04_LEDGER_BENCH_SIZES=500 cargo test --test ledger_rehash_benchmark -- --ignored --nocapture
const HISTORY_SIZES: [u64; 3] = [500, 10_000, 100_000];
const MUTATION_BATCH_SIZE: u64 = 32;

struct BenchmarkFixture {
    client: DbClient,
    topic_id: TopicId,
    author: NwContact,
    db_path: std::path::PathBuf,
}

#[test]
#[ignore = "large ledger benchmark; run manually with --ignored --nocapture"]
fn ledger_rehash_scale_benchmark() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let sizes = history_sizes()?;

    println!("ledger rehash benchmark");
    println!("  history sizes: {sizes:?}");
    println!("  mutation batch size: {MUTATION_BATCH_SIZE}");
    println!("  scenarios: seed, head insertion + concurrent read, append, tail read");
    println!("  timings are local debug-build measurements; no timing threshold is asserted");
    println!();

    for history_size in sizes {
        println!("\n=== {history_size} existing messages ===");
        run_case(&runtime, history_size)?;
    }

    println!("\nbenchmark complete: all ledger-count, range, and read-validity checks passed");
    Ok(())
}

fn run_case(runtime: &tokio::runtime::Runtime, history_size: u64) -> Result<()> {
    let (fixture, _manager, temp_dir) = BenchmarkFixture::spawn()?;
    let db_path = &fixture.db_path;

    runtime.block_on(async {
        let seed_messages =
            benchmark_messages(&fixture.topic_id, &fixture.author, history_size, 1, 1);
        let seed = measure_async(async {
            fixture
                .client
                .add_nw_message_batch(fixture.topic_id, seed_messages)
                .await
        })
        .await;
        seed.result?;
        println!("seed load: {}", timing_summary(seed.elapsed, history_size));

        let range_read = measure_async(async {
            fixture
                .client
                .get_nw_chat_message_range(fixture.topic_id, 0, 64)
                .await
        })
        .await;
        assert_eq!(range_read.result?.len(), 64);
        println!("initial range read (64): {:?}", range_read.elapsed);

        let wal_before_early = wal_bytes(db_path);
        let storage_before_early = database_bytes(db_path) + wal_before_early;
        let early_messages = benchmark_messages(
            &fixture.topic_id,
            &fixture.author,
            MUTATION_BATCH_SIZE,
            0,
            history_size + 1,
        );
        let early_write = async {
            let started = Instant::now();
            let result = fixture
                .client
                .add_nw_message_batch(fixture.topic_id, early_messages)
                .await;
            (result, started.elapsed())
        };
        let concurrent_read = async {
            let started = Instant::now();
            let result = fixture
                .client
                .get_nw_chat_message_range(fixture.topic_id, 0, 64)
                .await;
            (result, started.elapsed())
        };
        let ((early_result, early_elapsed), (read_result, read_elapsed)) =
            tokio::join!(early_write, concurrent_read);
        early_result?;
        assert!(!read_result?.is_empty());
        let wal_after_early = wal_bytes(db_path);
        let storage_after_early = database_bytes(db_path) + wal_after_early;
        println!("early batch insert (32, full suffix):");
        println!("  DbClient round trip: {early_elapsed:?}");
        println!("  concurrent range read: {read_elapsed:?}");
        println!(
            "  retained WAL bytes delta: {}",
            wal_after_early.saturating_sub(wal_before_early)
        );
        println!(
            "  database + WAL bytes delta: {}",
            storage_after_early.saturating_sub(storage_before_early)
        );

        let before_append = wal_bytes(db_path);
        let storage_before_append = database_bytes(db_path) + before_append;
        let append_messages = benchmark_messages(
            &fixture.topic_id,
            &fixture.author,
            MUTATION_BATCH_SIZE,
            i64::try_from(history_size + MUTATION_BATCH_SIZE + 1)?,
            history_size + MUTATION_BATCH_SIZE + 1,
        );
        let append = measure_async(async {
            fixture
                .client
                .add_nw_message_batch(fixture.topic_id, append_messages)
                .await
        })
        .await;
        append.result?;
        println!("append batch (32): {:?}", append.elapsed);
        println!(
            "  retained WAL bytes delta: {}",
            wal_bytes(db_path).saturating_sub(before_append)
        );
        println!(
            "  database + WAL bytes delta: {}",
            (database_bytes(db_path) + wal_bytes(db_path)).saturating_sub(storage_before_append)
        );

        let tail = measure_async(async {
            fixture
                .client
                .get_nw_chat_message_range(
                    fixture.topic_id,
                    history_size + MUTATION_BATCH_SIZE,
                    MUTATION_BATCH_SIZE,
                )
                .await
        })
        .await;
        assert_eq!(tail.result?.len(), MUTATION_BATCH_SIZE as usize);
        println!("tail range read (32): {:?}", tail.elapsed);

        let head = fixture
            .client
            .get_nw_chat_ledger_head(fixture.topic_id)
            .await?;
        assert_eq!(head.message_count, history_size + (2 * MUTATION_BATCH_SIZE));
        println!(
            "final ledger check: {} messages, head {}",
            head.message_count,
            hex::encode(&head.head_hash[..8])
        );
        println!(
            "case summary: seed={:?}, head_insert={:?}, append={:?}, concurrent_read={:?}",
            seed.elapsed, early_elapsed, append.elapsed, read_elapsed
        );

        Ok::<_, anyhow::Error>(())
    })?;

    drop(fixture);
    drop(_manager);
    drop(temp_dir);
    Ok(())
}

impl BenchmarkFixture {
    fn spawn() -> Result<(
        Self,
        rust_api::database::manager::DbManager,
        tempfile::TempDir,
    )> {
        let (manager, temp_dir) = spawn_test_db_manager()?;
        let client = manager.spawn_client_raw();
        let secret_key = SecretKey::from_bytes(&[41; 32]);
        let author = NwContact {
            name: "benchmark-author".to_owned(),
            endpoint_id: secret_key.public(),
        };
        client.set_profile(NwProfile {
            secret_key,
            contact: author.clone(),
        })?;

        let topic_id = TopicId::from_bytes([42; 32]);
        client.add_nw_chat_sync(NwChat {
            name: Some("ledger benchmark".to_owned()),
            topic_id,
            members: vec![NwChatMember {
                contact: author.clone(),
                status: NwChatMemberStatus::Joined,
            }],
        })?;

        let db_path = temp_dir.path().join("app.db");
        Ok((
            Self {
                client,
                topic_id,
                author,
                db_path,
            },
            manager,
            temp_dir,
        ))
    }
}

fn benchmark_messages(
    topic_id: &TopicId,
    author: &NwContact,
    count: u64,
    sent_at_start: i64,
    id_start: u64,
) -> Vec<NwMessage> {
    (0..count)
        .map(|index| {
            let id_index = id_start + index;
            let id_bytes = *blake3::hash(&id_index.to_le_bytes()).as_bytes();

            NwMessage {
                topic_id: *topic_id,
                author: author.endpoint_id,
                content: format!("benchmark-{id_index}"),
                sent_at: sent_at_start.saturating_add(index as i64),
                message_id: id_bytes,
                signature: Signature::from_bytes(&[0; 64]),
            }
        })
        .collect()
}

fn history_sizes() -> Result<Vec<u64>> {
    let Some(configured) = std::env::var_os("JG04_LEDGER_BENCH_SIZES") else {
        return Ok(HISTORY_SIZES.to_vec());
    };

    configured
        .to_string_lossy()
        .split(',')
        .map(|value| {
            value
                .trim()
                .parse::<u64>()
                .map_err(|_| anyhow::anyhow!("invalid ledger benchmark size: {value}"))
        })
        .collect()
}

struct Measurement<T> {
    result: T,
    elapsed: Duration,
}

async fn measure_async<T, F>(future: F) -> Measurement<T>
where
    F: std::future::Future<Output = T>,
{
    let started = Instant::now();
    Measurement {
        result: future.await,
        elapsed: started.elapsed(),
    }
}

fn timing_summary(elapsed: Duration, operations: u64) -> String {
    let per_operation = elapsed.as_secs_f64() * 1_000_000.0 / operations as f64;
    format!("{elapsed:?} ({per_operation:.2} us/message)")
}

fn wal_bytes(db_path: &Path) -> u64 {
    let mut wal_path = db_path.as_os_str().to_owned();
    wal_path.push("-wal");
    fs::metadata(wal_path).map_or(0, |metadata| metadata.len())
}

fn database_bytes(db_path: &Path) -> u64 {
    fs::metadata(db_path).map_or(0, |metadata| metadata.len())
}
