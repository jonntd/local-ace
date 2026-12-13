use super::set_server_log_dir;
use crate::conn_pool::{
    ReadPool, WriteContext, WriteQueue, READ_POOL_SIZE, REFRESH_OUTBOX_BUDGET,
    REFRESH_OUTBOX_TIME_BUDGET, STARTUP_OUTBOX_BUDGET, STARTUP_OUTBOX_TIME_BUDGET,
};
use ace_core::config::{ensure_git_info_exclude, load_config, resolve_index_paths, AceConfig};
use ace_engine::embed::client::EmbeddingClient;
use ace_engine::storage::ann_tier_b::{TierBPartitionedIndex, VectorIndex, STORAGE_TIER_META_KEY};
use ace_engine::storage::sqlite::SqliteStore;
use ace_engine::sync::watcher::{spawn_background_watcher, DirtyTracker, WatcherHandle};
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Cache of *formatted* search replies, keyed by everything that shapes the output.
///
/// An agent routinely repeats a query: a retry after a truncated reply, a follow-up that only
/// changes `detail`, or two tools in one turn asking the same thing. The whole pipeline --
/// FTS, fusion, packing -- costs 8-18 ms on a large repository, and its answer only changes
/// when the index does. `revision` is the index generation: any reconcile that adds or
/// deletes a file bumps it, which drops the cache.
///
/// Bounded by entry count rather than bytes: a `peek` reply is ~2 KB and a `full` one ~16 KB,
/// so 32 entries stay in the low hundreds of KB.
pub(super) struct SearchCache {
    revision: u64,
    /// `0` disables the cache, which is how `bench` measures a genuinely cold query.
    capacity: usize,
    tick: u64,
    entries: HashMap<SearchKey, (String, u64)>,
}

/// Identity of a formatted search reply.
///
/// A struct rather than a joined string, because the joined form was ambiguous: with
/// `format!("{}|{}|{}|{}|{}", query, mode, prefix, detail, max_tokens)`, the call
/// `query="a", mode="b|hybrid", prefix=Some("c")` and the call `query="a|b", mode="hybrid",
/// prefix=Some("c")` both rendered as `a|b|hybrid|c|peek|600`. The second caller therefore
/// received the first one's reply, `@note: unknown mode "b|hybrid"` banner and all. Queries and
/// regexes contain `|` as a matter of course, so this was reachable without any contrivance.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct SearchKey {
    pub(super) query: String,
    /// The mode the caller *asked for*, before normalisation -- see the call site.
    pub(super) mode: String,
    pub(super) path_prefix: Option<String>,
    pub(super) detail: String,
    pub(super) max_tokens: usize,
}

impl SearchCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            revision: u64::MAX,
            capacity,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    pub(super) fn get(&mut self, revision: u64, key: &SearchKey) -> Option<String> {
        if self.capacity == 0 {
            return None;
        }
        if revision != self.revision {
            self.entries.clear();
            self.revision = revision;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    pub(super) fn insert(&mut self, revision: u64, key: SearchKey, text: String) {
        if self.capacity == 0 {
            return;
        }
        if revision != self.revision {
            self.entries.clear();
            self.revision = revision;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = (text, tick);
            return;
        }
        if self.entries.len() >= self.capacity {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, stamp))| *stamp)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (text, tick));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Cached weighted file graph for `ace_related_files`, invalidated on index revision change.
pub(super) struct RelatedGraphCache {
    pub(super) revision: u64,
    pub(super) edges: Vec<(String, String, f64)>,
}

pub(super) struct WorkspaceSession {
    pub(super) workspace_root: PathBuf,
    pub(super) cfg: AceConfig,
    /// PRD §4.1: the write connection lives on its own thread; all writes --
    /// tool calls and the watcher's background reindex alike -- go through this
    /// queue.
    pub(super) writer: WriteQueue,
    /// PRD §4.1: 2-4 read-only connections, handed out round-robin.
    pub(super) read_pool: ReadPool,
    pub(super) dirty: DirtyTracker,
    pub(super) synced_revision: u64,
    _watcher: WatcherHandle,
    pub(super) embed_client: Option<Arc<EmbeddingClient>>,
    pub(super) vec_index: Option<VectorIndex>,
    /// PRD 4.14: while a degraded Tier B rebuild runs in the background, this yields the
    /// finished index so the session can swap it in on the next tool call.
    pub(super) tier_b_rebuild: Option<std::sync::mpsc::Receiver<TierBPartitionedIndex>>,
    /// Why the session currently serves a degraded tier; surfaced by `ace_workspace_status`.
    pub(super) degraded_reason: Option<String>,
    pub(super) related_graph_cache: Option<RelatedGraphCache>,
    pub(super) search_cache: SearchCache,
    pub(super) startup_error: Option<String>,
}

impl WorkspaceSession {
    pub(super) fn open(
        workspace_root: PathBuf,
        _rt: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Self> {
        let cfg = load_config(&workspace_root);
        if cfg.workspace.auto_git_exclude {
            ensure_git_info_exclude(&workspace_root);
        }
        let (db_path, tier_b_path) = resolve_index_paths(&workspace_root, &cfg);
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
            // Panics from here on land in `<index dir>/server.log`; installed by
            // `run_stdio_server` before the first session opens.
            set_server_log_dir(Some(parent.to_path_buf()));
        }

        let store = SqliteStore::open(&db_path)?;
        let dirty = DirtyTracker::new();
        let embed_client: Option<Arc<EmbeddingClient>> =
            EmbeddingClient::new(cfg.embedding.clone())
                .ok()
                .filter(|c| c.is_enabled())
                .map(Arc::new);

        let read_pool = ReadPool::open(&db_path, READ_POOL_SIZE)?;
        // Move the write connection onto its dedicated writer thread before
        // registering the watcher so every startup and runtime write goes
        // through the single writer queue (PRD §4.1).
        let writer = WriteQueue::spawn(
            store,
            WriteContext {
                workspace_root: workspace_root.clone(),
                cfg: cfg.clone(),
                tier_b_path: tier_b_path.clone(),
                embed_client: embed_client.clone(),
            },
        )?;
        // Register the filesystem watcher *before* the startup reconcile so
        // any edit landing during the initial walk is buffered in `dirty` and
        // picked up by the watcher -- eliminating the redundant second walk.
        let watcher = spawn_background_watcher(
            workspace_root.clone(),
            cfg.clone(),
            dirty.clone(),
            Arc::new(writer.clone()),
        );

        let startup_error: Option<String> = match writer.reconcile() {
            Ok(rep) => {
                if rep.added_or_updated > 0 || rep.deleted > 0 {
                    dirty.bump_revision();
                }
                None
            }
            Err(e) => {
                let msg = format!(
                    "[ERR_STARTUP_RECONCILE] workspace reconciliation failed: {:#}",
                    e
                );
                eprintln!("{}", msg);
                Some(msg)
            }
        };
        if startup_error.is_none() {
            // No HEAD comparison here: `scan_git_history` owns that decision so `serve` and
            // `index` cannot drift apart. A skipped scan opens no write transaction, so this
            // costs one repo open per start and leaves the index untouched.
            match writer.scan_git_history() {
                Ok(rep) if !rep.skipped => {
                    // `scan_git_history` records `git_head` itself, inside the transaction
                    // that wrote the decisions and co-change pairs. Writing it here as well
                    // would let a partially-applied scan look complete.
                    eprintln!(
                        "git history: {} commits, {} decisions, {} co-change pairs",
                        rep.commits_scanned, rep.decisions_recorded, rep.cochange_pairs
                    );
                }
                Ok(_) => {}
                Err(e) => eprintln!("[ERR_GIT_SCAN] git history scan failed: {:#}", e),
            }
        }

        if embed_client.is_some() {
            match writer.drain_outbox(STARTUP_OUTBOX_BUDGET, STARTUP_OUTBOX_TIME_BUDGET) {
                Ok(0) => {}
                Ok(n) => eprintln!("outbox: embedded {} queued chunk(s)", n),
                Err(e) => eprintln!("[ERR_OUTBOX] outbox drain failed: {:#}", e),
            }
        } else if let Ok(n) = writer.clear_outbox() {
            // Nothing can drain the queue without a client, so rows queued by an earlier
            // enabled run would otherwise be reported as pending forever by
            // `ace_workspace_status`. Vectors are untouched; they live in `embedding_cache`.
            if n > 0 {
                eprintln!(
                    "outbox: dropped {} row(s) queued while a provider was enabled",
                    n
                );
            }
        }

        // PRD 4.14/4.15: a corrupt Tier B file or a backlogged outbox degrades to Tier A
        // service instead of blocking the first `tools/call` on a k-means rebuild. The
        // rebuild itself runs on a background thread and is polled on every tool call.
        let mut degraded_reason: Option<String> = None;
        let mut tier_b_rebuild: Option<std::sync::mpsc::Receiver<TierBPartitionedIndex>> = None;
        let vec_index: Option<VectorIndex> = if embed_client.is_some() {
            if let Ok(mem_store) = read_pool.get().load_vector_store(&cfg.embedding.model) {
                if mem_store.is_empty() {
                    None
                } else {
                    let state = writer.open_vector_index(mem_store);
                    degraded_reason = state.degraded_reason;
                    tier_b_rebuild = state.rebuild_rx;
                    Some(state.index)
                }
            } else {
                None
            }
        } else {
            None
        };
        let synced_revision = dirty.revision();
        let search_cache = SearchCache::new(cfg.retrieval.search_cache_entries);
        Ok(Self {
            workspace_root,
            cfg,
            writer,
            read_pool,
            dirty,
            synced_revision,
            _watcher: watcher,
            embed_client,
            vec_index,
            tier_b_rebuild,
            degraded_reason,
            related_graph_cache: None,
            search_cache,
            startup_error,
        })
    }
}

impl WorkspaceSession {
    /// Refresh derived in-memory structures (related graph cache, outbox vectors, vector index)
    /// when the background watcher has committed a newer index revision. Returns `true` if a
    /// refresh actually ran.
    pub(super) fn sync_if_revision_changed(&mut self) -> bool {
        let cur_rev = self.dirty.revision();
        if cur_rev == self.synced_revision {
            return false;
        }
        self.synced_revision = cur_rev;
        self.refresh_derived_state();
        true
    }

    pub(super) fn refresh_derived_state(&mut self) {
        self.related_graph_cache = None;
        if self.embed_client.is_some() {
            // Non-blocking trigger: keep stdio responsive even with a slow remote embedder.
            self.writer
                .trigger_drain_outbox(REFRESH_OUTBOX_BUDGET, REFRESH_OUTBOX_TIME_BUDGET);
            if let Ok(mem_store) = self
                .read_pool
                .get()
                .load_vector_store(&self.cfg.embedding.model)
            {
                if mem_store.is_empty() {
                    self.vec_index = None;
                    self.tier_b_rebuild = None;
                    self.degraded_reason = None;
                } else {
                    let state = self.writer.open_vector_index(mem_store);
                    // Any in-flight rebuild was built from an older snapshot; dropping its
                    // receiver abandons it (the thread sends into a closed channel). A
                    // fresh one was spawned above if the tier is still degraded.
                    self.vec_index = Some(state.index);
                    self.tier_b_rebuild = state.rebuild_rx;
                    self.degraded_reason = state.degraded_reason;
                }
            }
        }
    }

    /// PRD 4.14: swap in the background-rebuilt Tier B index as soon as it lands. Called on
    /// every dispatch so the swap happens without waiting for a revision bump.
    pub(super) fn poll_tier_b_rebuild(&mut self) {
        let Some(rx) = self.tier_b_rebuild.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(idx) => {
                self.tier_b_rebuild = None;
                self.degraded_reason = None;
                if let Err(e) = self.writer.set_meta(STORAGE_TIER_META_KEY, "tier_b") {
                    eprintln!("[ERR_TIER] could not record the recovered tier: {e:#}");
                }
                self.vec_index = Some(VectorIndex::TierB(idx));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                // The thread died without delivering (spawn failed or panicked mid-build):
                // stay degraded and let the next revision refresh retry.
                self.tier_b_rebuild = None;
            }
        }
    }
}
