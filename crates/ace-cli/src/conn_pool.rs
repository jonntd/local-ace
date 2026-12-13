//! PRD §4.1 connection model: a dedicated writer thread fed through a
//! `tokio::sync::mpsc` queue, plus a pool of read-only connections.
//!
//! The stdio loop is single-threaded today, so neither piece buys latency on its
//! own -- what they buy is the contract: every write of the session goes through
//! one connection on one thread (no two handles in this process can interleave
//! write transactions), and read-side tool calls draw from a pool that PRD §4.1
//! sizes at 2-4 connections. The watcher's background reconcile rides the same
//! queue (`ReconcileRunner` below), so the contract covers it too.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ace_core::config::AceConfig;
use ace_engine::embed::client::EmbeddingClient;
use ace_engine::storage::ann_tier_b::{open_vector_index, TierState};
use ace_engine::storage::simd::MemoryVectorStore;
use ace_engine::storage::sqlite::SqliteStore;
use ace_engine::sync::reconcile::{reconcile_workspace, ReconcileReport};
use ace_engine::sync::watcher::ReconcileRunner;
use anyhow::{anyhow, Result};

/// PRD §4.1 sizes the read pool at 2-4; three sits in the middle of the range
/// and leaves two slots free for future concurrent readers.
pub const READ_POOL_SIZE: usize = 3;

/// Round-robin pool of read-only connections.
///
/// `get` hands out `&SqliteStore` rather than a guard: the dispatch loop is
/// sequential, so sharing is not observed today, and a plain reference keeps the
/// borrow checker out of every call site. Making this usable from several
/// threads at once requires handing out owned connections (rusqlite's
/// `Connection` is `Send` but not `Sync`); that is a separate change with its
/// own concurrency tests, not a reason to pessimise the current path.
pub struct ReadPool {
    stores: Vec<SqliteStore>,
    next: AtomicUsize,
}

impl ReadPool {
    pub fn open(db_path: &Path, size: usize) -> Result<Self> {
        let size = size.clamp(2, 4);
        let mut stores = Vec::with_capacity(size);
        for _ in 0..size {
            stores.push(SqliteStore::open_readonly(db_path)?);
        }
        Ok(Self {
            stores,
            next: AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.stores.len()
    }

    pub fn get(&self) -> &SqliteStore {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.stores.len();
        &self.stores[idx]
    }
}

/// What the writer thread needs that the session also keeps.
pub struct WriteContext {
    pub workspace_root: PathBuf,
    pub cfg: AceConfig,
    pub tier_b_path: PathBuf,
    pub rt: Arc<tokio::runtime::Runtime>,
    pub embed_client: Option<Arc<EmbeddingClient>>,
}

enum WriteCommand {
    Reconcile {
        reply: std::sync::mpsc::Sender<Result<ReconcileReport>>,
    },
    DrainOutbox {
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
                        WriteCommand::DrainOutbox { reply } => {
                            let result = match ctx.embed_client.as_ref() {
                                Some(client) => drain_outbox(
                                    &mut store,
                                    client,
                                    &ctx.cfg,
                                    &ctx.rt,
                                    usize::MAX,
                                ),
                                None => Ok(0),
                            };
                            let _ = reply.send(result);
                        }
                        WriteCommand::OpenVectorIndex { mem_store, reply } => {
                            let state =
                                open_vector_index(&store, mem_store, &ctx.cfg, &ctx.tier_b_path);
                            let _ = reply.send(state);
                        }
                        WriteCommand::SetMeta { key, value, reply } => {
                            let _ = reply.send(store.set_meta(&key, &value).map_err(anyhow::Error::from));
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

    pub fn drain_outbox(&self) -> Result<usize> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(WriteCommand::DrainOutbox { reply })
            .map_err(|_| anyhow!("the writer thread is gone; restart `local-ace serve`"))?;
        rx.recv()
            .map_err(|_| anyhow!("the writer thread dropped the outbox reply"))?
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
                index: ace_engine::storage::ann_tier_b::VectorIndex::TierA(
                    MemoryVectorStore::new(0),
                ),
                rebuild_rx: None,
                degraded_reason: Some(
                    "writer thread is gone; semantic index unavailable until restart".to_string(),
                ),
            };
        }
        rx.recv().unwrap_or_else(|_| TierState {
            index: ace_engine::storage::ann_tier_b::VectorIndex::TierA(
                MemoryVectorStore::new(0),
            ),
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

/// Embed everything the outbox still holds, clearing each entry as its vector lands.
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
) -> Result<usize> {
    store.prune_outbox()?;
    let mut total = 0usize;
    loop {
        let batch = store.take_outbox_batch(512)?;
        if batch.is_empty() {
            break;
        }
        let items: Vec<(Vec<u8>, String)> = batch
            .into_iter()
            .map(|(_, hash, content)| (hash, content))
            .collect();
        let mut written = 0usize;
        rt.block_on(client.embed_chunks_streaming(&items, &mut |part| {
            written += store.insert_embeddings_batch(&cfg.embedding.model, &part)?;
            Ok(())
        }))?;
        total += written;
        let cleared = store.clear_embedded_outbox(&cfg.embedding.model)?;
        // Nothing could be cleared: the queue would be handed back unchanged on the next
        // iteration, so stop rather than spin.
        if cleared == 0 || total >= max_chunks {
            break;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (SqliteStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ace_conn_pool_{}_{}",
            name,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.db");
        let store = SqliteStore::open(&path).unwrap();
        (store, path)
    }

    /// PRD §4.1 sizes the pool at 2-4 connections and hands them out round-robin.
    #[test]
    fn test_the_read_pool_clamps_its_size_and_cycles_through_connections() {
        let (store, path) = temp_db("read_pool");
        drop(store);
        let pool = ReadPool::open(&path, 1).unwrap();
        assert_eq!(pool.len(), 2, "a requested size below the range clamps up");
        let start = pool.next.load(Ordering::Relaxed);
        let _ = pool.get();
        let _ = pool.get();
        assert_eq!(
            pool.next.load(Ordering::Relaxed) - start,
            2,
            "each get must advance the rotation"
        );

        let big = ReadPool::open(&path, 9).unwrap();
        assert_eq!(big.len(), 4, "a requested size above the range clamps down");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The queue's whole point is that writes still happen -- and report back --
    /// after the connection moved to the worker thread.
    #[test]
    fn test_the_writer_queue_round_trips_a_meta_write() {
        let (store, path) = temp_db("write_queue");
        let ctx = WriteContext {
            workspace_root: path.parent().unwrap().to_path_buf(),
            cfg: AceConfig::default(),
            tier_b_path: path.parent().unwrap().join("ann_tier_b.bin"),
            rt: Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap(),
            ),
            embed_client: None,
        };
        let queue = WriteQueue::spawn(store, ctx).unwrap();
        queue.set_meta("probe", "written-through-the-queue").unwrap();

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
}
