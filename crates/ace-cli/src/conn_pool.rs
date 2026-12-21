//! PRD §4.1 connection model: a dedicated writer thread fed through a
//! `tokio::sync::mpsc` queue, plus a pool of read-only connections.
//!
//! The stdio loop is single-threaded today, so neither piece buys latency on its
//! own -- what they buy is the contract: every write of the session goes through
//! one connection on one thread (no two handles in this process can interleave
//! write transactions), and read-side tool calls draw from a pool that PRD §4.1
//! sizes at 2-4 connections. The watcher's background reconcile rides the same
//! queue (`ReconcileRunner` below), so the contract covers it too.

use std::collections::VecDeque;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ace_core::config::AceConfig;
use ace_engine::embed::client::EmbeddingClient;
use ace_engine::git::scanner::{scan_git_history, GitScanReport};
use ace_engine::storage::ann_tier_b::{open_vector_index, TierState};
use ace_engine::storage::simd::MemoryVectorStore;
use ace_engine::storage::sqlite::SqliteStore;
use ace_engine::sync::reconcile::{reconcile_workspace, ReconcileReport};
use ace_engine::sync::watcher::ReconcileRunner;
use anyhow::{anyhow, Result};

/// PRD §4.1 sizes the read pool at 2-4. Two is the floor that still gives a
/// spare reader; with per-reader caches at 2 MiB, a third connection measured
/// ~2 MB of steady RSS on the small-repo SLO corpus, and §1 caps that scale at
/// 35 MB. The dispatch loop is sequential today, so the floor loses nothing.
pub const READ_POOL_SIZE: usize = 2;

/// Page-cache ceiling per read connection (KiB). PRD §1 caps steady RSS at
/// 35 MB for a small repo; three readers at the single-connection 16 MiB
/// default already allow 48 MiB before the writer's own cache, and the
/// measured V1 serve RSS was 44 MB; 4 MiB per reader still measured 36-40 MB,
/// so 2 MiB per reader keeps the three-reader cache budget at 6 MiB, inside
/// the SLO without approaching the 40 ms P95 bound (measured).
const READER_CACHE_KIB: i32 = 2000;

struct ReadPoolInner {
    pool: Mutex<VecDeque<SqliteStore>>,
    available: Condvar,
}

/// RAII guard for a checked-out read-only SQLite connection.
///
/// Returns the connection to the back of the FIFO pool on drop so callers
/// rotate evenly across all connections while allowing true concurrent reads
/// from multiple threads without cloning `SqliteStore` or increasing RSS.
pub struct ReadGuard {
    inner: Arc<ReadPoolInner>,
    store: Option<SqliteStore>,
}

impl Deref for ReadGuard {
    type Target = SqliteStore;

    fn deref(&self) -> &Self::Target {
        match self.store.as_ref() {
            Some(store) => store,
            None => unreachable!("ReadGuard store is only taken in Drop"),
        }
    }
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            let mut queue = self.inner.pool.lock().unwrap_or_else(|p| p.into_inner());
            queue.push_back(store);
            self.inner.available.notify_one();
        }
    }
}

/// Concurrent checkout pool of read-only connections (`Send + Sync + Clone`).
///
/// `rusqlite::Connection` is `Send` but not `Sync`, so each thread checks out
/// an owned `SqliteStore` wrapped in a [`ReadGuard`] and returns it on drop.
/// Using a FIFO `VecDeque` preserves round-robin rotation across the 2-4
/// connections specified by PRD §4.1.
#[derive(Clone)]
pub struct ReadPool {
    inner: Arc<ReadPoolInner>,
}

impl ReadPool {
    pub fn open(db_path: &Path, size: usize) -> Result<Self> {
        let size = size.clamp(2, 4);
        let mut stores = VecDeque::with_capacity(size);
        for _ in 0..size {
            stores.push_back(SqliteStore::open_readonly_with_cache(
                db_path,
                READER_CACHE_KIB,
            )?);
        }
        Ok(Self {
            inner: Arc::new(ReadPoolInner {
                pool: Mutex::new(stores),
                available: Condvar::new(),
            }),
        })
    }

    #[cfg(test)]
    pub fn idle_len(&self) -> usize {
        self.inner
            .pool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    pub fn get(&self) -> ReadGuard {
        let mut queue = self.inner.pool.lock().unwrap_or_else(|p| p.into_inner());
        let store = loop {
            if let Some(store) = queue.pop_front() {
                break store;
            }
            queue = self
                .inner
                .available
                .wait(queue)
                .unwrap_or_else(|p| p.into_inner());
        };
        ReadGuard {
            inner: Arc::clone(&self.inner),
            store: Some(store),
        }
    }

    /// Non-blocking checkout for opportunistic parallel readers (such as the
    /// `sym` channel running alongside `lex`). Returns `None` when all pool
    /// connections are already checked out so callers never deadlock waiting on
    /// a second handle from the same pool.
    pub fn try_get(&self) -> Option<ReadGuard> {
        let mut queue = self.inner.pool.lock().unwrap_or_else(|p| p.into_inner());
        queue.pop_front().map(|store| ReadGuard {
            inner: Arc::clone(&self.inner),
            store: Some(store),
        })
    }
}

/// Bounded outbox drain budgets (chunk cap + wall-clock cap) so remote-embedding
/// backlogs never stall MCP startup or block the single-writer thread indefinitely.
/// Remaining entries stay in `outbox_events` (surfaced by `ace_workspace_status`
/// and triggering Tier A degradation past `outbox_degrade_threshold`).
pub const STARTUP_OUTBOX_BUDGET: usize = 128;
pub const STARTUP_OUTBOX_TIME_BUDGET: Duration = Duration::from_secs(1);
pub const REFRESH_OUTBOX_BUDGET: usize = 64;
pub const REFRESH_OUTBOX_TIME_BUDGET: Duration = Duration::from_millis(250);
const OUTBOX_SUB_BATCH: usize = 32;

/// What the writer thread needs that the session also keeps.
///
/// Deliberately does NOT carry the main thread's `tokio::runtime::Runtime`:
/// `mcp_server` builds a `current_thread` runtime for query embeddings, and
/// sharing a `current_thread` runtime across threads risks `block_on`
/// contention if both threads ever drive async I/O concurrently. The writer
/// thread owns its own runtime instead.
pub struct WriteContext {
    pub workspace_root: PathBuf,
    pub cfg: AceConfig,
    pub tier_b_path: PathBuf,
    pub embed_client: Option<Arc<EmbeddingClient>>,
}

enum WriteCommand {
    Reconcile {
        reply: std::sync::mpsc::Sender<Result<ReconcileReport>>,
    },
    ScanGitHistory {
        reply: std::sync::mpsc::Sender<Result<GitScanReport>>,
    },
    DrainOutbox {
        max_chunks: usize,
        max_duration: Duration,
        reply: Option<std::sync::mpsc::Sender<Result<usize>>>,
    },
    ClearOutbox {
        reply: std::sync::mpsc::Sender<Result<usize>>,
    },
    OpenVectorIndex {
        mem_store: MemoryVectorStore,
        reply: std::sync::mpsc::Sender<TierState>,
    },
    SetMeta {
        key: String,
        value: String,
        reply: std::sync::mpsc::Sender<Result<()>>,
    },
}

/// Handle to the dedicated writer thread.
///
/// Dropping the last handle closes the queue; the worker exits after its
/// current command, which also drops the write connection (checkpointing the
/// WAL the same way a direct close would). Clones share the same worker -- the
/// watcher holds one so its background reconcile goes through the same single
/// writer.
#[derive(Clone)]
pub struct WriteQueue {
    tx: tokio::sync::mpsc::Sender<WriteCommand>,
}

impl WriteQueue {
    /// Move `store` onto its dedicated thread. After this call the connection
    /// lives only there -- every write must go through the queue.
    pub fn spawn(store: SqliteStore, ctx: WriteContext) -> Result<Self> {
        let writer_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| anyhow!("could not build the writer async runtime: {e}"))?;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<WriteCommand>(32);
        std::thread::Builder::new()
            .name("local-ace-writer".to_string())
            .spawn(move || {
                let mut store = store;
                // `blocking_recv` is the sync-thread counterpart of `recv`; the PRD
                // names the tokio mpsc queue, not an async writer.
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        WriteCommand::Reconcile { reply } => {
                            let report =
                                reconcile_workspace(&mut store, &ctx.workspace_root, &ctx.cfg);
                            let _ = reply.send(report.map_err(anyhow::Error::from));
                        }
                        WriteCommand::ScanGitHistory { reply } => {
                            let report =
                                scan_git_history(&mut store, &ctx.workspace_root, &ctx.cfg.git);
                            let _ = reply.send(report.map_err(anyhow::Error::from));
                        }
                        WriteCommand::DrainOutbox {
                            max_chunks,
                            max_duration,
                            reply,
                        } => {
                            let result = match ctx.embed_client.as_ref() {
                                Some(client) => drain_outbox(
                                    &mut store,
                                    client,
                                    &ctx.cfg,
                                    &writer_rt,
                                    max_chunks,
                                    max_duration,
                                ),
                                None => Ok(0),
                            };
                            match reply {
                                Some(tx) => {
                                    let _ = tx.send(result);
                                }
                                None => {
                                    if let Err(e) = result {
                                        eprintln!(
                                            "[ERR_OUTBOX] background outbox drain failed: {:#}",
                                            e
                                        );
                                    }
                                }
                            }
                        }
                        WriteCommand::ClearOutbox { reply } => {
                            let _ = reply.send(store.clear_outbox().map_err(anyhow::Error::from));
                        }
                        WriteCommand::OpenVectorIndex { mem_store, reply } => {
                            let state =
                                open_vector_index(&store, mem_store, &ctx.cfg, &ctx.tier_b_path);
                            let _ = reply.send(state);
                        }
                        WriteCommand::SetMeta { key, value, reply } => {
                            let _ = reply
                                .send(store.set_meta(&key, &value).map_err(anyhow::Error::from));
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("could not spawn the writer thread: {e}"))?;
        Ok(Self { tx })
    }

    pub fn reconcile(&self) -> Result<ReconcileReport> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::Reconcile { reply })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the reconcile reply"))?
    }

    pub fn scan_git_history(&self) -> Result<GitScanReport> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::ScanGitHistory { reply })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the git scan reply"))?
    }

    pub fn drain_outbox(&self, max_chunks: usize, max_duration: Duration) -> Result<usize> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::DrainOutbox {
                max_chunks,
                max_duration,
                reply: Some(reply),
            })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the outbox reply"))?
    }

    /// Non-blocking fire-and-forget outbox drain for runtime refreshes so slow
    /// remote embedders never stall MCP stdio responses. Drops the request
    /// silently when the writer queue is already busy.
    pub fn trigger_drain_outbox(&self, max_chunks: usize, max_duration: Duration) {
        let _ = self.tx.try_send(WriteCommand::DrainOutbox {
            max_chunks,
            max_duration,
            reply: None,
        });
    }

    pub fn clear_outbox(&self) -> Result<usize> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::ClearOutbox { reply })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the clear_outbox reply"))?
    }

    pub fn open_vector_index(&self, mem_store: MemoryVectorStore) -> TierState {
        let (reply, rx) = std::sync::mpsc::channel();
        if self
            .tx
            .blocking_send(WriteCommand::OpenVectorIndex { mem_store, reply })
            .is_err()
        {
            // The worker died: degrade to Tier A rather than panic. The snapshot
            // is lost with the reply channel, so serve an empty Tier A index.
            return TierState {
                index: ace_engine::storage::ann_tier_b::VectorIndex::TierA(MemoryVectorStore::new(
                    0,
                )),
                rebuild_rx: None,
                degraded_reason: Some(
                    "writer thread is gone; semantic index unavailable until restart".to_string(),
                ),
            };
        }
        rx.recv().unwrap_or_else(|_| TierState {
            index: ace_engine::storage::ann_tier_b::VectorIndex::TierA(MemoryVectorStore::new(0)),
            rebuild_rx: None,
            degraded_reason: Some(
                "writer thread dropped the index reply; serving without vectors".to_string(),
            ),
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::SetMeta {
                key: key.to_string(),
                value: value.to_string(),
                reply,
            })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the meta reply"))?
    }
}

/// Let the watcher's background reindex ride the single-writer queue instead of
/// opening its own connection (PRD §4.1).
impl ReconcileRunner for WriteQueue {
    fn run(&self) -> Result<ReconcileReport, String> {
        self.reconcile().map_err(|e| format!("{:#}", e))
    }
}

/// Embed up to `max_chunks` queued outbox entries, clearing each as its vector lands.
///
/// This is the "self-heal" half of the outbox pattern: entries are written when a chunk is
/// created and removed only once the vector exists, so an interrupted run is completed by
/// the next one instead of being silently skipped. Runs on the writer thread; the startup
/// call in `WorkspaceSession::open` uses it before the store is handed over.
pub fn drain_outbox(
    store: &mut SqliteStore,
    client: &Arc<EmbeddingClient>,
    cfg: &AceConfig,
    rt: &tokio::runtime::Runtime,
    max_chunks: usize,
    max_duration: Duration,
) -> Result<usize> {
    drain_outbox_with(
        store,
        &cfg.embedding.model,
        max_chunks,
        max_duration,
        |items, on_batch| rt.block_on(client.embed_chunks_streaming(items, on_batch)),
    )
}

#[allow(clippy::type_complexity)]
fn drain_outbox_with<F>(
    store: &mut SqliteStore,
    model: &str,
    max_chunks: usize,
    max_duration: Duration,
    mut embed_batch: F,
) -> Result<usize>
where
    F: FnMut(
        &[(Vec<u8>, String)],
        &mut dyn FnMut(Vec<(Vec<u8>, Vec<f32>)>) -> ace_core::error::AceResult<()>,
    ) -> ace_core::error::AceResult<usize>,
{
    store.prune_outbox()?;
    if max_chunks == 0 {
        return Ok(0);
    }
    // Reconcile queues every chunk of a changed file, including unchanged chunks whose
    // vector is already in `embedding_cache`. Clear those rows before taking work so a
    // cached hash is never sent to the provider (and billed) again.
    store.clear_embedded_outbox(model)?;
    let started = Instant::now();
    let mut total = 0usize;
    loop {
        let remaining = max_chunks.saturating_sub(total);
        if remaining == 0 || (total > 0 && started.elapsed() >= max_duration) {
            break;
        }
        let batch = store.take_outbox_batch(remaining.min(OUTBOX_SUB_BATCH))?;
        if batch.is_empty() {
            break;
        }
        let items: Vec<(Vec<u8>, String)> = batch
            .into_iter()
            .map(|(_, hash, content)| (hash, content))
            .collect();
        let mut written = 0usize;
        embed_batch(&items, &mut |part| {
            written += store.insert_embeddings_batch(model, &part)?;
            Ok(())
        })?;
        total += written;
        let cleared = store.clear_embedded_outbox(model)?;
        // Nothing could be cleared: the queue would be handed back unchanged on the next
        // iteration, so stop rather than spin.
        if cleared == 0 || total >= max_chunks || started.elapsed() >= max_duration {
            break;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (SqliteStore, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("ace_conn_pool_{}_{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.db");
        let store = SqliteStore::open(&path).unwrap();
        (store, path)
    }

    /// PRD §4.1 sizes the pool at 2-4 connections and hands them out via RAII guards.
    #[test]
    fn test_the_read_pool_clamps_its_size_and_cycles_through_connections() {
        let (store, path) = temp_db("read_pool");
        drop(store);
        let pool = ReadPool::open(&path, 1).unwrap();
        assert_eq!(
            pool.idle_len(),
            2,
            "a requested size below the range clamps up"
        );
        assert_eq!(pool.idle_len(), 2);
        {
            let g1 = pool.get();
            assert_eq!(pool.idle_len(), 1);
            let g2 = pool.get();
            assert_eq!(pool.idle_len(), 0);
            let _ = g1.is_empty();
            let _ = g2.is_empty();
        }
        assert_eq!(pool.idle_len(), 2, "guards must return connections on drop");

        let big = ReadPool::open(&path, 9).unwrap();
        assert_eq!(
            big.idle_len(),
            4,
            "a requested size above the range clamps down"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// N10: multiple threads can check out read connections concurrently and
    /// return them cleanly without deadlock or connection leaks.
    #[test]
    fn test_the_read_pool_serves_concurrent_threads_and_returns_connections() {
        let (store, path) = temp_db("read_pool_concurrent");
        store.set_meta("probe", "ok").unwrap();
        drop(store);

        let pool = ReadPool::open(&path, 2).unwrap();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = pool.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    let guard = p.get();
                    assert_eq!(guard.get_meta("probe").unwrap().as_deref(), Some("ok"));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            pool.idle_len(),
            2,
            "all connections must be returned to the pool"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The queue's whole point is that writes still happen -- and report back --
    /// after the connection moved to the worker thread, using the worker's own
    /// runtime without borrowing the caller's `current_thread` runtime.
    #[test]
    fn test_the_writer_queue_round_trips_a_meta_write() {
        let (store, path) = temp_db("write_queue");
        let ctx = WriteContext {
            workspace_root: path.parent().unwrap().to_path_buf(),
            cfg: AceConfig::default(),
            tier_b_path: path.parent().unwrap().join("ann_tier_b.bin"),
            embed_client: None,
        };
        let queue = WriteQueue::spawn(store, ctx).unwrap();
        queue
            .set_meta("probe", "written-through-the-queue")
            .unwrap();
        assert_eq!(
            queue
                .drain_outbox(REFRESH_OUTBOX_BUDGET, REFRESH_OUTBOX_TIME_BUDGET)
                .unwrap(),
            0,
            "drain_outbox with no embed client must return 0 cleanly"
        );

        let reader = SqliteStore::open_readonly(&path).unwrap();
        assert_eq!(
            reader.get_meta("probe").unwrap().as_deref(),
            Some("written-through-the-queue"),
            "the write must be visible on a fresh read connection"
        );
        drop(queue);
        // Dropping the queue must stop the worker instead of leaking it: the
        // write connection it owned had to be released for this to succeed.
        let reopened = SqliteStore::open(&path).unwrap();
        drop(reopened);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A zero budget must short-circuit before taking or embedding any batch,
    /// pinning the budget guard that prevents unbounded stalls.
    #[test]
    fn test_drain_outbox_with_zero_budget_stops_immediately() {
        let (mut store, path) = temp_db("zero_budget");
        let cfg = AceConfig::default();
        let client = Arc::new(EmbeddingClient::new(cfg.embedding.clone()).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let drained = drain_outbox(
            &mut store,
            &client,
            &cfg,
            &rt,
            0,
            STARTUP_OUTBOX_TIME_BUDGET,
        )
        .unwrap();
        assert_eq!(drained, 0);
        drop(store);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// An outbox row whose chunk already has a cached vector must not be sent to the
    /// provider again. Reconcile re-queues every chunk of a changed file, so an edit to one
    /// function used to re-embed (and re-bill) every unchanged sibling chunk in that file.
    #[test]
    fn test_drain_skips_outbox_rows_whose_vector_is_already_cached() {
        let dir =
            std::env::temp_dir().join(format!("ace_conn_pool_drain_cached_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn a() -> usize { 1 }\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn b() -> usize { 2 }\n").unwrap();
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        let mut cfg = AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        cfg.embedding.model = "test-model".to_string();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let unembedded = store.get_unembedded_chunks("test-model").unwrap();
        assert!(
            unembedded.len() >= 2,
            "the fixture must queue at least two chunks"
        );
        // Give the first queued chunk its vector, leaving its outbox row behind as a crash
        // between the cache write and the queue clear would.
        let cached_hash = unembedded[0].0.clone();
        store
            .insert_embeddings_batch("test-model", &[(cached_hash.clone(), vec![1.0, 0.0])])
            .unwrap();

        let mut sent_hashes: Vec<Vec<u8>> = Vec::new();
        let drained = drain_outbox_with(
            &mut store,
            "test-model",
            64,
            Duration::from_secs(1),
            |items, on_batch| {
                sent_hashes.extend(items.iter().map(|(h, _)| h.clone()));
                let vecs: Vec<(Vec<u8>, Vec<f32>)> = items
                    .iter()
                    .map(|(h, _)| (h.clone(), vec![1.0, 0.0]))
                    .collect();
                let n = vecs.len();
                on_batch(vecs)?;
                Ok(n)
            },
        )
        .unwrap();

        assert!(
            !sent_hashes.contains(&cached_hash),
            "a chunk whose vector is already cached must not be sent to the provider"
        );
        assert!(drained >= 1, "the other queued chunks still need embedding");
        assert_eq!(store.outbox_pending_count().unwrap(), 0);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N2: a slow embedder facing 500 queued outbox entries must yield once its
    /// time/chunk budget is spent rather than stalling startup or stdio, and
    /// subsequent incremental passes must drain the full backlog cleanly.
    #[test]
    fn test_slow_embedder_with_500_outbox_entries_respects_budget_and_drains_incrementally() {
        let dir =
            std::env::temp_dir().join(format!("ace_conn_pool_outbox500_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for i in 0..500 {
            std::fs::write(
                dir.join(format!("src/f_{i:03}.rs")),
                format!("pub fn func_{i:03}() -> usize {{ {i} }}\n"),
            )
            .unwrap();
        }
        let db_path = dir.join(".local-ace").join("index.db");
        let mut store = SqliteStore::open(&db_path).unwrap();
        let mut cfg = AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        cfg.embedding.model = "test-model".to_string();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let initial_pending = store.outbox_pending_count().unwrap();
        assert!(
            initial_pending >= 500,
            "expected at least 500 queued outbox rows, got {initial_pending}"
        );

        // First pass: slow embedder (15 ms/sub-batch) with a 20 ms budget must stop early.
        let t0 = Instant::now();
        let first_drained = drain_outbox_with(
            &mut store,
            &cfg.embedding.model,
            initial_pending,
            Duration::from_millis(20),
            |items, on_batch| {
                std::thread::sleep(Duration::from_millis(15));
                let vecs: Vec<(Vec<u8>, Vec<f32>)> = items
                    .iter()
                    .map(|(h, _)| (h.clone(), vec![1.0, 0.0, 0.0, 0.0]))
                    .collect();
                let n = vecs.len();
                on_batch(vecs)?;
                Ok(n)
            },
        )
        .unwrap();
        let elapsed = t0.elapsed();
        let after_first = store.outbox_pending_count().unwrap();
        assert!(
            first_drained > 0 && first_drained < initial_pending,
            "first budgeted pass should drain a partial batch, drained={first_drained}/{initial_pending}"
        );
        assert!(
            after_first > 0,
            "remaining outbox rows must stay queued for background passes"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "budgeted drain must not stall on all 500 entries, took {elapsed:?}"
        );

        // Subsequent incremental passes drain the rest to zero.
        let mut total_drained = first_drained;
        for _ in 0..32 {
            if store.outbox_pending_count().unwrap() == 0 {
                break;
            }
            total_drained += drain_outbox_with(
                &mut store,
                &cfg.embedding.model,
                REFRESH_OUTBOX_BUDGET,
                Duration::from_secs(1),
                |items, on_batch| {
                    let vecs: Vec<(Vec<u8>, Vec<f32>)> = items
                        .iter()
                        .map(|(h, _)| (h.clone(), vec![1.0, 0.0, 0.0, 0.0]))
                        .collect();
                    let n = vecs.len();
                    on_batch(vecs)?;
                    Ok(n)
                },
            )
            .unwrap();
        }
        assert_eq!(store.outbox_pending_count().unwrap(), 0);
        assert_eq!(total_drained, initial_pending);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N2: the main thread's `current_thread` runtime (used for query embeddings)
    /// and the writer thread's isolated runtime must run concurrently without
    /// `block_on` contention, deadlock, or panic.
    #[test]
    fn test_main_thread_current_thread_runtime_runs_concurrently_with_writer_queue() {
        let (store, path) = temp_db("concurrent_rt");
        let ctx = WriteContext {
            workspace_root: path.parent().unwrap().to_path_buf(),
            cfg: AceConfig::default(),
            tier_b_path: path.parent().unwrap().join("ann_tier_b.bin"),
            embed_client: None,
        };
        let queue = WriteQueue::spawn(store, ctx).unwrap();
        let main_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let q_bg = queue.clone();
        let bg = std::thread::spawn(move || {
            for i in 0..10 {
                q_bg.trigger_drain_outbox(REFRESH_OUTBOX_BUDGET, REFRESH_OUTBOX_TIME_BUDGET);
                q_bg.set_meta("concurrent_probe", &i.to_string()).unwrap();
            }
        });

        main_rt.block_on(async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        bg.join().unwrap();

        let reader = SqliteStore::open_readonly(&path).unwrap();
        assert_eq!(
            reader.get_meta("concurrent_probe").unwrap().as_deref(),
            Some("9")
        );
        drop(queue);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
