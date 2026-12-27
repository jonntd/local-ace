use crate::parse::ast::{extract_symbols_and_calls, AstExtractResult};
use crate::parse::chunker::{
    chunk_source_with_symbols, detect_language, is_generated_file, ExtractedChunk, SymbolSpan,
};
use crate::parse::resolver::resolve_edges_in_tx_scoped;
use crate::storage::sqlite::SqliteStore;
use ace_core::config::AceConfig;
use ace_core::error::{AceError, AceResult};
use ignore::WalkBuilder;
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Default)]
pub struct ReconcileReport {
    pub added_or_updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub total_chunks: usize,
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Length of the longest line, counted in characters.
///
/// Counts UTF-8 leading bytes only, so a line of CJK text is measured the way a user would
/// count it rather than at three bytes per character. Minified JavaScript and single-line
/// JSON are the targets: one "line" of 400 KB is not a chunk, it is a denial of service.
fn longest_line_chars(bytes: &[u8]) -> usize {
    let mut max = 0usize;
    let mut cur = 0usize;
    for &b in bytes {
        if b == b'\n' {
            max = max.max(cur);
            cur = 0;
        } else if (b & 0xC0) != 0x80 {
            cur += 1;
        }
    }
    max.max(cur)
}

pub fn reconcile_workspace(
    store: &mut SqliteStore,
    workspace_root: &Path,
    cfg: &AceConfig,
) -> AceResult<ReconcileReport> {
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let mut existing: HashMap<String, (i64, i64, Vec<u8>)> = HashMap::new();
    {
        let mut stmt = store
            .conn()
            .prepare("SELECT rel_path, size_bytes, mtime_ns, content_hash FROM files")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for r in rows {
            let r = r.map_err(|e| AceError::Storage(e.to_string()))?;
            existing.insert(r.0, (r.1, r.2, r.3));
        }
    }

    // A change to `workspace.max_file_bytes` must re-evaluate every file the *old* limit
    // exempted, in both directions: raising it re-admits `skipped_large` rows, lowering it
    // demotes indexed files. Without this the setting only applied to files that happened
    // to change afterwards, so tightening it never shrank an existing index. The affected
    // rows stay in `existing` on purpose -- removing them would also drop them from the
    // `vanished` set and leak the row of a file deleted in the same run.
    let mut reevaluate: HashSet<String> = HashSet::new();
    let current_limit = cfg.workspace.max_file_bytes;
    let recorded_limit: Option<u64> = store
        .get_meta("workspace_max_file_bytes")?
        .and_then(|v| v.parse::<u64>().ok());
    if recorded_limit != Some(current_limit) {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT rel_path FROM files
                  WHERE status = 'skipped_large' OR size_bytes > ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(
                params![i64::try_from(current_limit).unwrap_or(i64::MAX)],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for r in rows {
            reevaluate.insert(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
    }

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut report = ReconcileReport::default();

    // `extra_ignore_globs` is a user-facing promise: a project that lists `**/fixtures/**`
    // expects those files to stay out of the index. It used to be parsed and dropped, so
    // the setting looked applied and did nothing.
    let mut builder = WalkBuilder::new(workspace_root);
    builder.hidden(false);
    // PRD 5.1 level 1: `.aceignore` carries project-specific exclusions the same way
    // `.gitignore` carries ignore rules. Missing files are silently accepted, so there is no
    // setup ceremony for repositories that do not use it.
    builder.add_ignore(workspace_root.join(".aceignore"));
    if !cfg.workspace.extra_ignore_globs.is_empty() {
        let mut overrides = ignore::overrides::OverrideBuilder::new(workspace_root);
        for glob in &cfg.workspace.extra_ignore_globs {
            // A leading `!` makes this an exclusion. A bare glob would *whitelist* the path
            // and hide everything else, which is the opposite of what the user asked for.
            overrides
                .add(&format!("!{}", glob.trim_start_matches('!')))
                .map_err(|e| {
                    AceError::Internal(format!(
                        "invalid extra_ignore_globs entry {:?}: {}",
                        glob, e
                    ))
                })?;
        }
        let built = overrides
            .build()
            .map_err(|e| AceError::Internal(format!("invalid extra_ignore_globs: {}", e)))?;
        builder.overrides(built);
    }

    // Two phases, because they have different bottlenecks. Reading, hashing, parsing and
    // chunking are CPU work that scales with cores; the writes all have to go through one
    // connection inside one transaction. Interleaving them -- as this used to -- made
    // `reconcile_threads` a setting with nothing behind it.
    //
    // The walk itself stays serial: it is one `stat` per file, and collecting the candidate
    // list first is what lets the expensive half run in parallel without touching the
    // database.
    let mut candidates: Vec<Candidate> = Vec::new();
    for entry in builder.build() {
        // An unreadable directory is a walk error, not evidence that its files were deleted.
        // Dropping the error and treating the paths as vanished used to wipe whole subtrees
        // from the index on a transient permission or I/O failure.
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // `ignore::Error`'s Display already carries the path for WithPath/Loop
                // variants, so there is no need to re-derive it from the enum here.
                return Err(AceError::Internal(format!(
                    "workspace walk failed: {e}; refusing to treat unscannable paths as deletions"
                )));
            }
        };
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let rel = match path.strip_prefix(workspace_root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        // Ignored directories are matched against the repository-relative path. Testing the
        // components of the absolute path instead made the filter depend on where the
        // checkout happens to live: a repo at `~/code/target/myrepo` or `.../vendor/myrepo`
        // matched the `target` / `vendor` component *above* the workspace root, so every
        // file was dropped from the walk, and the next reconcile read the empty `seen_paths`
        // as a mass deletion and wiped the index.
        if is_ignored_rel_path(&rel) {
            continue;
        }
        // PRD 5.1 level 2: lock files, bundler output and map files are completely ignored.
        // They would otherwise be admitted as "ready" -- `Cargo.lock` at 100 KB is every line
        // of every dependency, and a `.map` file is the *original source twice over*.
        if is_ignored_artifact(&rel) {
            continue;
        }
        seen_paths.insert(rel.clone());

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len() as i64;
        let mtime = file_mtime_ns(&meta);

        // Timestamp and size agree, so the file is not even opened. This is what makes a
        // no-op reconcile cost one stat per file instead of a read per file. Two caveats
        // keep the shortcut honest. A whole-second mtime is not a fingerprint: filesystems
        // that store only seconds (FAT, some network mounts) can keep the exact timestamp
        // across a rewrite, so only sub-second timestamps may skip the read. And a file
        // flagged for limit re-evaluation must be re-read no matter what the stat says --
        // its row still reflects the old `max_file_bytes` decision.
        if !reevaluate.contains(&rel) {
            if let Some((old_size, old_mtime, _)) = existing.get(&rel) {
                if *old_size == size
                    && *old_mtime == mtime
                    && mtime > 0
                    && mtime % 1_000_000_000 != 0
                {
                    report.unchanged += 1;
                    continue;
                }
            }
        }

        candidates.push(Candidate {
            rel,
            path: path.to_path_buf(),
            size,
            mtime,
        });
    }

    // Every path the index knows about but the walk did not see. Decided out here, before any
    // write, because "nothing changed" is the run that must not write at all.
    let vanished: Vec<String> = existing
        .keys()
        .filter(|rel| !seen_paths.contains(*rel))
        .cloned()
        .collect();

    // A tree whose every file matched on size and mtime, with nothing deleted, has nothing to
    // record: no file row, no symbol, no edge, no outbox entry. This used to open a write
    // transaction unconditionally -- if only to prune outbox orphans -- and build the edge
    // scope temp tables, on every `serve` start. Measured on a 555-file tree, that costs
    // 1.3 ms per no-op run (3.75 ms -> 2.43 ms p50, release build) and it is pure overhead:
    // a `DELETE` that matches zero rows dirties no page, so the file was left byte-identical
    // either way. Relying on that is exactly the fragile part -- one future statement that
    // touches a page turns every start into a write -- so the skip is made explicit instead.
    //
    // The per-file `stat` above still happens; it is the only way to know a file's contents
    // did not move, and it costs no writes.
    //
    // The caller sees the same `ReconcileReport` either way: `added_or_updated`, `deleted` and
    // `total_chunks` are zero because nothing was written, and `unchanged` counts the files the
    // walk cleared.
    if candidates.is_empty() && vanished.is_empty() {
        return Ok(report);
    }

    // A cold build has to resolve everything, so scoping would only add a filter over the whole
    // edge table. An incremental run must not, or every edit pays for the whole repository.
    let mut scope = ScopeBuilder::new(!store.is_empty()?);

    // Temporarily lift the connection page cache during a cold build (without touching
    // `SCHEMA_DDL` or steady-state `serve` RSS) only modestly: deferring FTS5 triggers and
    // secondary indexes already removes most of the old `pread` thrashing, and keeping the
    // boost at 32 MiB avoids blowing the 350 MB RSS budget on 300k+ chunk builds.
    let boost_cache = !scope.enabled && candidates.len() >= PARALLEL_MIN_FILES;
    if boost_cache {
        let _ = store.conn().execute_batch("PRAGMA cache_size = -32000;");
    }
    struct ColdCacheGuard<'a> {
        conn: &'a rusqlite::Connection,
        restore: bool,
    }
    impl Drop for ColdCacheGuard<'_> {
        fn drop(&mut self) {
            if self.restore {
                let _ = self.conn.execute_batch("PRAGMA cache_size = -16000;");
            }
        }
    }

    let reconcile_result: AceResult<ReconcileReport> = (|| {
        // Open the write transaction lazily so a run whose candidates all yield `Prepared::Nothing`
        // (for example, unignored binary files or unchanged files on a 1-second-mtime filesystem)
        // neither opens a SQLite write transaction nor creates temp tables (§8-10).
        // Wrapping `conn` in `Option` lets NLL prove the mutable borrow happens at most once
        // when lazily starting the write transaction inside the loop.
        let mut conn_slot = Some(store.conn_mut());
        let mut tx_opt: Option<rusqlite::Transaction<'_>> = None;

        let threads = reconcile_threads(cfg.sync.reconcile_threads);
        let mut limit_written = recorded_limit == Some(current_limit);

        let defer_cold_ddl =
            !scope.enabled && existing.is_empty() && candidates.len() >= PARALLEL_MIN_FILES;
        let mut deferred_indexes: Vec<(String, String)> = Vec::new();
        let mut deferred_triggers: Vec<(String, String)> = Vec::new();

        let mut handle_prepared = |item: Prepared| -> AceResult<()> {
            if matches!(item, Prepared::Nothing) {
                return Ok(());
            }
            let tx = match tx_opt.as_ref() {
                Some(t) => t,
                None => {
                    let conn = conn_slot
                        .take()
                        .ok_or_else(|| AceError::Storage("Reconcile connection moved".into()))?;
                    let t = conn
                        .transaction()
                        .map_err(|e| AceError::Storage(e.to_string()))?;
                    if !limit_written {
                        t.execute(
                            "INSERT INTO meta_state(key, value) VALUES ('workspace_max_file_bytes', ?1)
                             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                            params![current_limit.to_string()],
                        )
                        .map_err(|e| AceError::Storage(e.to_string()))?;
                        limit_written = true;
                    }
                    // On an empty cold build, maintaining secondary B-trees and firing the
                    // `chunks_ai` FTS5 trigger per row costs ~2.3x more than bulk-inserting and
                    // building them once. Capture the live DDL from `sqlite_master` inside this
                    // transaction so there is no hardcoded schema drift and any error rolls back
                    // atomically with every index and trigger intact.
                    if defer_cold_ddl {
                        capture_and_drop_cold_ddl(
                            &t,
                            &mut deferred_indexes,
                            &mut deferred_triggers,
                        )?;
                    }
                    tx_opt.insert(t)
                }
            };
            apply_prepared(tx, item, &mut report, now_ts, cfg, &mut scope, &existing)
        };

        // Below this size (or with one thread) spawning workers costs more than it saves.
        if candidates.len() < PARALLEL_MIN_FILES || threads <= 1 {
            for c in &candidates {
                handle_prepared(prepare_file(c, cfg, &existing))?;
            }
        } else {
            // Bounded sliding-window pipeline: workers continuously parse while the main thread
            // writes to SQLite, eliminating the old per-batch barrier where one large file or a
            // SQLite write phase left every other core idle. Indices are issued strictly in
            // `[next_write, next_write + window)` and drained in order, so row/id order stays
            // identical to serial execution, memory stays bounded to `window` files, and the
            // worker holding `next_write` can never block waiting for window space.
            struct PipelineState {
                next_issue: usize,
                next_write: usize,
                active_workers: usize,
                aborted: bool,
                ready: BTreeMap<usize, Prepared>,
            }
            struct WorkerGuard<'a> {
                pair: &'a (Mutex<PipelineState>, Condvar),
            }
            impl Drop for WorkerGuard<'_> {
                fn drop(&mut self) {
                    let (lock, cvar) = self.pair;
                    if let Ok(mut st) = lock.lock() {
                        st.active_workers = st.active_workers.saturating_sub(1);
                        cvar.notify_all();
                    }
                }
            }

            let total = candidates.len();
            let worker_count = threads.min(total);
            let window = (worker_count * 8).max(PREPARE_BATCH);
            let shared = (
                Mutex::new(PipelineState {
                    next_issue: 0,
                    next_write: 0,
                    active_workers: worker_count,
                    aborted: false,
                    ready: BTreeMap::new(),
                }),
                Condvar::new(),
            );
            let candidates_ref = &candidates;
            let existing_ref = &existing;

            let pipeline_res: AceResult<()> = std::thread::scope(|s| {
                for _ in 0..worker_count {
                    let shared_ref = &shared;
                    s.spawn(move || {
                        let _guard = WorkerGuard { pair: shared_ref };
                        let (lock, cvar) = shared_ref;
                        loop {
                            let idx = {
                                let mut st = match lock.lock() {
                                    Ok(g) => g,
                                    Err(_) => return,
                                };
                                loop {
                                    if st.aborted || st.next_issue >= total {
                                        return;
                                    }
                                    if st.next_issue < st.next_write + window {
                                        let idx = st.next_issue;
                                        st.next_issue += 1;
                                        break idx;
                                    }
                                    st = match cvar.wait(st) {
                                        Ok(g) => g,
                                        Err(_) => return,
                                    };
                                }
                            };
                            let item = prepare_file(&candidates_ref[idx], cfg, existing_ref);
                            let mut st = match lock.lock() {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                            if st.aborted {
                                return;
                            }
                            st.ready.insert(idx, item);
                            if idx == st.next_write {
                                cvar.notify_all();
                            }
                        }
                    });
                }

                let (lock, cvar) = &shared;
                let mut drained: Vec<Prepared> = Vec::with_capacity(16);
                loop {
                    drained.clear();
                    let done = {
                        let mut st = lock.lock().map_err(|_| {
                            AceError::Internal("reconcile pipeline lock poisoned".into())
                        })?;
                        while st.next_write < total
                            && !st.ready.contains_key(&st.next_write)
                            && st.active_workers > 0
                        {
                            st = cvar.wait(st).map_err(|_| {
                                AceError::Internal("reconcile pipeline lock poisoned".into())
                            })?;
                        }
                        if st.next_write >= total {
                            true
                        } else if !st.ready.contains_key(&st.next_write) {
                            st.aborted = true;
                            cvar.notify_all();
                            return Err(AceError::Internal(
                                "reconcile worker exited before finishing batch".into(),
                            ));
                        } else {
                            loop {
                                let key = st.next_write;
                                let Some(item) = st.ready.remove(&key) else {
                                    break;
                                };
                                st.next_write += 1;
                                drained.push(item);
                            }
                            cvar.notify_all();
                            false
                        }
                    };
                    if done {
                        break;
                    }
                    for item in drained.drain(..) {
                        if let Err(e) = handle_prepared(item) {
                            if let Ok(mut st) = lock.lock() {
                                st.aborted = true;
                                cvar.notify_all();
                            }
                            return Err(e);
                        }
                    }
                }
                Ok(())
            });
            pipeline_res?;
        }

        if !vanished.is_empty() && tx_opt.is_none() {
            let conn = conn_slot
                .take()
                .ok_or_else(|| AceError::Storage("Reconcile connection moved".into()))?;
            let t = conn
                .transaction()
                .map_err(|e| AceError::Storage(e.to_string()))?;
            if !limit_written {
                t.execute(
                    "INSERT INTO meta_state(key, value) VALUES ('workspace_max_file_bytes', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![current_limit.to_string()],
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            }
            tx_opt = Some(t);
        }

        let Some(tx) = tx_opt else {
            return Ok(report);
        };

        for old_rel in &vanished {
            delete_indexed_file(&tx, old_rel, &mut scope)?;
            report.deleted += 1;
        }

        // Materialise the scope as a temp table the resolver's SQL can join against. It is built
        // after every write so it reflects the final state of the tree, not the state mid-run.
        if scope.enabled && (report.added_or_updated > 0 || report.deleted > 0) {
            build_edge_scope(&tx, &scope)?;
        }

        if !deferred_indexes.is_empty() {
            // Recreate secondary indexes before the resolver runs (it queries `idx_symbols_name`,
            // `idx_imports_alias`, `idx_edges_src_file`, etc.). FTS5 rebuild and triggers run
            // after `resolve_edges` (which never touches `chunks_fts`) so the two working sets
            // do not overlap in memory.
            restore_cold_indexes(&tx, &deferred_indexes)?;
            if boost_cache {
                let _ = tx.execute_batch("PRAGMA cache_size = -16000; PRAGMA shrink_memory;");
            }
        }

        if report.added_or_updated > 0 || report.deleted > 0 {
            // Chunks belonging to deleted or re-chunked files leave orphaned queue entries behind.
            // Without this the outbox grows forever and `outbox_pending` stops meaning anything.
            // It lives inside this branch because that is the only way an orphan can appear: the
            // queue rows and the chunks they point at are written in this same transaction, so a
            // run that writes nothing cannot have produced one.
            tx.execute(
                "DELETE FROM outbox_events WHERE chunk_id NOT IN (SELECT id FROM chunks)",
                [],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;

            // Re-parsing or deleting a file drops its symbols, and the FK cascade nulls
            // `dst_symbol_id` / `dst_file_id` on every edge that pointed at them -- but it leaves
            // `confidence` behind. Those edges then look resolved (they sort above genuine L5
            // matches and inflate relatedness) while pointing at nothing. Reset them so the
            // cascade actually reads as "unresolved" and the resolver can re-target them.
            //
            // SCIP edges are exempt: their confidence is compiler-grade ground truth, and an
            // unresolved `dst_symbol_id` there means the symbol lookup failed at import time, not
            // that the edge is stale. Resetting them silently downgraded a 1.00 edge to a 0.40
            // guess on the next reconcile. File-level import edges are exempt for the same
            // reason from the other side: their confidence is not a binding guess at all, and
            // `sync_import_edges` owns their lifecycle (a stale one is deleted, not zeroed).
            //
            // Deliberately not scoped: the pass is a repair for rows in *any* state a past run
            // left behind, not just this run's cascades -- `test_ast_edges_are_still_reset_and_
            // reresolved` pins that. The cost is carried by the `idx_edges_stale_ast` partial
            // index (empty in steady state), so the sweep is a probe, not a scan; `INDEXED BY`
            // is load-bearing because the planner otherwise prefers `idx_edges_dst_sym`, whose
            // multi-million NULL run is exactly what made this UPDATE the dominant cost of a
            // single-file reconcile (measured ~0.4 s CPU warm / ~2.4 s cold at 3.9M edges
            // before the index; ~0 ms after).
            tx.execute(
                "UPDATE edges INDEXED BY idx_edges_stale_ast
                SET confidence = 0.0, dst_file_id = NULL
              WHERE dst_symbol_id IS NULL AND confidence > 0.0
                AND source NOT IN ('scip', 'import')",
                [],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            resolve_edges_in_tx_scoped(&tx, scope.enabled, &scope.files, Some(workspace_root))
                .map_err(|e| AceError::Storage(e.to_string()))?;
        }

        if !deferred_triggers.is_empty() {
            let _ = tx.execute_batch("PRAGMA shrink_memory;");
            restore_cold_fts_and_triggers(&tx, &deferred_triggers)?;
        }

        tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(report)
    })();
    let _guard = ColdCacheGuard {
        conn: store.conn(),
        restore: boost_cache,
    };
    reconcile_result
}

/// Capture explicit secondary indexes on the bulk-loaded tables and triggers on `chunks`,
/// then drop them for the duration of a cold-build transaction. Autoindexes (`sql IS NULL`,
/// e.g. `UNIQUE` constraints) stay active.
fn capture_and_drop_cold_ddl(
    tx: &rusqlite::Transaction<'_>,
    indexes: &mut Vec<(String, String)>,
    triggers: &mut Vec<(String, String)>,
) -> AceResult<()> {
    {
        let mut stmt = tx
            .prepare(
                "SELECT name, sql FROM sqlite_master
                  WHERE type = 'index' AND sql IS NOT NULL
                    AND tbl_name IN ('files', 'symbols', 'chunks', 'imports', 'edges', 'symbol_locals')",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for r in rows {
            indexes.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
    }
    {
        let mut stmt = tx
            .prepare(
                "SELECT name, sql FROM sqlite_master
                  WHERE type = 'trigger' AND sql IS NOT NULL AND tbl_name = 'chunks'",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for r in rows {
            triggers.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
    }
    for (name, _) in triggers.iter() {
        let escaped = name.replace('"', "\"\"");
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{escaped}\";"))
            .map_err(|e| AceError::Storage(e.to_string()))?;
    }
    for (name, _) in indexes.iter() {
        let escaped = name.replace('"', "\"\"");
        tx.execute_batch(&format!("DROP INDEX IF EXISTS \"{escaped}\";"))
            .map_err(|e| AceError::Storage(e.to_string()))?;
    }
    Ok(())
}

fn restore_cold_indexes(
    tx: &rusqlite::Transaction<'_>,
    indexes: &[(String, String)],
) -> AceResult<()> {
    for (_, sql) in indexes {
        tx.execute_batch(sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;
    }
    Ok(())
}

fn restore_cold_fts_and_triggers(
    tx: &rusqlite::Transaction<'_>,
    triggers: &[(String, String)],
) -> AceResult<()> {
    if !triggers.is_empty() {
        tx.execute_batch("INSERT INTO chunks_fts(chunks_fts) VALUES('rebuild');")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for (_, sql) in triggers {
            tx.execute_batch(sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
        }
    }
    Ok(())
}

/// The set of edges an incremental reconcile could possibly change.
///
/// Two disjoint reasons an edge's answer can differ after a run: the edge itself was rewritten
/// (its file changed), or a symbol/import with its callee's name appeared or disappeared
/// somewhere. Both are recorded while the files are written, then turned into the temp table
/// `_edge_scope` that every resolution level joins against.
struct ScopeBuilder {
    enabled: bool,
    files: Vec<i64>,
    names: HashSet<String>,
}

impl ScopeBuilder {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            files: Vec::new(),
            names: HashSet::new(),
        }
    }
}

fn build_edge_scope(tx: &rusqlite::Transaction<'_>, scope: &ScopeBuilder) -> AceResult<()> {
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _changed_files(file_id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE IF NOT EXISTS _touched_names(name TEXT PRIMARY KEY);
         CREATE TEMP TABLE IF NOT EXISTS _edge_scope(edge_id INTEGER PRIMARY KEY);
         DELETE FROM _changed_files;
         DELETE FROM _touched_names;
         DELETE FROM _edge_scope;",
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;

    {
        let mut files = tx
            .prepare("INSERT OR IGNORE INTO _changed_files(file_id) VALUES (?1)")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for id in &scope.files {
            files
                .execute(params![id])
                .map_err(|e| AceError::Storage(e.to_string()))?;
        }
        let mut names = tx
            .prepare("INSERT OR IGNORE INTO _touched_names(name) VALUES (?1)")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for name in &scope.names {
            names
                .execute(params![name])
                .map_err(|e| AceError::Storage(e.to_string()))?;
        }
    }

    // Alias closure. An edge through `use path::thing as stuff` stores the *alias* as its
    // dst_name_hint, so selecting scope edges by the touched callee name alone misses every
    // call site that reaches the callee through an alias -- after the defining file's
    // symbols are deleted and re-inserted, the FK cascade nulls those edges' dst_symbol_id
    // and they stay unresolved forever. L1 matches them via `i.local_alias = e.dst_name_hint`,
    // so the alias has to enter the scope too; iterating to a fixpoint covers re-export
    // chains (an alias re-imported under a second alias).
    loop {
        let added = tx
            .execute(
                "INSERT OR IGNORE INTO _touched_names(name)
                     SELECT DISTINCT i.local_alias FROM imports i
                      WHERE i.imported_name IN (SELECT name FROM _touched_names)",
                [],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        if added == 0 {
            break;
        }
    }

    tx.execute_batch(
        "INSERT OR IGNORE INTO _edge_scope(edge_id)
             SELECT id FROM edges WHERE src_file_id IN (SELECT file_id FROM _changed_files);
         INSERT OR IGNORE INTO _edge_scope(edge_id)
             SELECT id FROM edges
              WHERE dst_symbol_id IS NULL
                AND dst_name_hint IN (SELECT name FROM _touched_names);",
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    Ok(())
}

/// Directories whose contents never enter the index.
///
/// Shared with the watcher on purpose. The watcher used to test `!s.starts_with(".local-ace/")`,
/// which an event on the *directory itself* passes (`s == ".local-ace"`, no trailing slash) --
/// so writing the WAL, which updates that directory's mtime, looked like a source change and
/// kicked off another reconcile. Matching path components instead makes the directory and its
/// contents obey one rule.
pub fn is_ignored_dir_component(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".local-ace"
            | "target"
            | "node_modules"
            | "vendor"
            | "dist"
            | "build"
            | "__pycache__"
            | ".workbuddy-ai"
            | ".claude"
            | ".cursor"
            | ".codex"
            | ".venv"
            | "venv"
            | ".idea"
            | ".vscode"
            | ".next"
            | ".nuxt"
            | ".cache"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".gradle"
    )
}

/// `true` when any component of a repo-relative path names an ignored directory.
pub fn is_ignored_rel_path(rel: &str) -> bool {
    rel.split('/').any(is_ignored_dir_component)
}

/// PRD 5.1 level 2: artefacts that must not enter the index at all, not even as a
/// `skipped_large` row -- `Cargo.lock` is a dependency manifest and a `.map` file embeds the
/// original source next to the bundle, so chunking them inflates the index and pollutes the
/// ranking with text no human edits.
fn is_ignored_artifact(rel: &str) -> bool {
    let path = rel.to_ascii_lowercase();
    path.ends_with(".lock")
        || path == "package-lock.json"
        || path.ends_with("/package-lock.json")
        || path == "pnpm-lock.yaml"
        || path.ends_with("/pnpm-lock.yaml")
        || path.ends_with(".min.js")
        || path.ends_with(".min.mjs")
        || path.ends_with(".min.cjs")
        || path.ends_with(".map")
        || path.ends_with(".wasm")
}

/// A file the walk found that is not obviously unchanged.
struct Candidate {
    rel: String,
    path: std::path::PathBuf,
    size: i64,
    mtime: i64,
}

/// What the parallel phase decided about one candidate.
enum Prepared {
    /// Content hash matched the index; only the timestamp moved, so no row is rewritten.
    Touched { rel: String, size: i64, mtime: i64 },
    /// New or changed content, fully parsed and chunked, waiting for ids.
    Changed(Box<ChangedFile>),
    /// An indexed file became unreadable or binary. Its old rows must be purged instead of
    /// being left behind as searchable stale content.
    Purge(String),
    /// Unreadable or binary file that was never indexed, so there is nothing to purge.
    Nothing,
}

/// An unreadable/binary file is a deletion from the *index* only when it was indexed before.
/// The walk still saw the path, so the generic `vanished` pass cannot cover this case.
fn purge_if_indexed(rel: &str, existing: &HashMap<String, (i64, i64, Vec<u8>)>) -> Prepared {
    if existing.contains_key(rel) {
        Prepared::Purge(rel.to_string())
    } else {
        Prepared::Nothing
    }
}

/// Classify a file known to be over `max_file_bytes`: recorded as a `skipped_large` row
/// (present in the index, never chunked) without reading its content.
///
/// The fingerprint covers rel and size but deliberately not mtime. Oversized files are
/// build artifacts, rebuilt on every build; keying the row on its timestamp made every
/// rebuild a full row rewrite even when the artifact came out length-identical, and two
/// rebuilds in the same whole second could even collide into a false "unchanged". Size
/// alone identifies the version well enough for a row that carries no chunks, and a
/// matching fingerprint with a moved timestamp is a `Touched`, not a `Changed`.
fn oversized_prepared(
    rel: &str,
    size: i64,
    mtime: i64,
    existing: &HashMap<String, (i64, i64, Vec<u8>)>,
) -> Prepared {
    let mut h = blake3::Hasher::new();
    h.update(b"skipped_large\0");
    h.update(rel.as_bytes());
    h.update(&size.to_le_bytes());
    let hash = *h.finalize().as_bytes();
    if let Some((old_size, old_mtime, old_hash)) = existing.get(rel) {
        if *old_size == size && old_hash.as_slice() == hash {
            if *old_mtime == mtime {
                return Prepared::Nothing;
            }
            return Prepared::Touched {
                rel: rel.to_string(),
                size,
                mtime,
            };
        }
    }
    Prepared::Changed(Box::new(ChangedFile {
        rel: rel.to_string(),
        lang: detect_language(rel),
        size,
        mtime,
        hash,
        status: "skipped_large",
        ast: AstExtractResult::default(),
        parent_indices: Vec::new(),
        chunks: Vec::new(),
    }))
}

struct ChangedFile {
    rel: String,
    lang: &'static str,
    size: i64,
    mtime: i64,
    hash: [u8; 32],
    status: &'static str,
    ast: AstExtractResult,
    /// Precomputed parent symbol index for each entry in `ast.symbols` (computed once on the
    /// worker thread and shared between chunk scope breadcrumbs and `symbols.parent_symbol_id`).
    parent_indices: Vec<Option<usize>>,
    /// Each chunk paired with its owning symbol index and precomputed blake3 content hash.
    /// Hashing happens on the worker thread so the single SQLite writer thread stays light.
    chunks: Vec<(ExtractedChunk, Option<usize>, [u8; 32])>,
}

/// `workspace.reconcile_threads`, with `0` meaning "auto" as documented in the PRD: half the
/// cores, never fewer than two, never more than eight. An explicit value is honoured but
/// clamped, because a typo of `1000` should not try to spawn a thousand threads.
fn reconcile_threads(configured: usize) -> usize {
    if configured > 0 {
        return configured.min(MAX_RECONCILE_THREADS);
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (cores / 2).clamp(2, 8)
}

const MAX_RECONCILE_THREADS: usize = 64;
/// Files per parallel batch. Bounds peak memory: a batch is parsed and then written before
/// the next one is read, so the parsed representation of a 30k-file repo never exists at once.
const PREPARE_BATCH: usize = 64;
/// Below this many candidates the pool costs more to spawn than the work it saves.
const PARALLEL_MIN_FILES: usize = 32;

/// Read, hash, parse and chunk one file. Touches no database state, so it is safe to run on
/// any number of threads at once.
fn prepare_file(
    c: &Candidate,
    cfg: &AceConfig,
    existing: &HashMap<String, (i64, i64, Vec<u8>)>,
) -> Prepared {
    // Enforce `max_file_bytes` *before* reading. It used to be checked only after
    // `std::fs::read` had already pulled the whole file into memory, which made the setting
    // inert: a 2 GB file was read, hashed, then discarded. With PREPARE_BATCH files in flight
    // across up to eight threads, peak memory was set by the largest file in the repository
    // rather than by this config value.
    if c.size as u64 > cfg.workspace.max_file_bytes {
        return oversized_prepared(&c.rel, c.size, c.mtime, existing);
    }
    let bytes = match std::fs::read(&c.path) {
        Ok(b) => b,
        Err(_) => return purge_if_indexed(&c.rel, existing),
    };
    // The stat that produced `c.size` can be stale by the time the read returns: a log or
    // dist bundle appended between the two sails past the pre-read check above. Re-check
    // with the length actually read, before the buffer is scanned or hashed.
    if bytes.len() as u64 > cfg.workspace.max_file_bytes {
        return oversized_prepared(&c.rel, bytes.len() as i64, c.mtime, existing);
    }
    // The whole buffer, not the first 4 KB: a binary file whose NUL bytes all sit past the
    // probe window was admitted as text and went through `from_utf8_lossy` into the index.
    // Scanning every byte costs nothing extra -- `blake3` below already reads all of them.
    if bytes.contains(&0) {
        return purge_if_indexed(&c.rel, existing);
    }

    let hash = blake3::hash(&bytes);
    if let Some((old_size, old_mtime, old_hash)) = existing.get(&c.rel) {
        if old_hash.as_slice() == hash.as_bytes() {
            // Same content, and the row already carries exactly this size and timestamp:
            // nothing to record. This is the whole-second-mtime case the fast path refuses
            // to decide -- returning `Touched` here would have made every reconcile of such
            // a file a write.
            if *old_size == c.size && *old_mtime == c.mtime {
                return Prepared::Nothing;
            }
            // Same content, different metadata: a checkout, a touch, a clock skew. Rewriting
            // the row would throw away and re-parse a file that has not changed.
            return Prepared::Touched {
                rel: c.rel.clone(),
                size: c.size,
                mtime: c.mtime,
            };
        }
    }

    let lang = detect_language(&c.rel);
    // The size limit is enforced by the two guards around the read, so it has no branch
    // here: `c.size` was checked before reading and `bytes.len()` after, and a file that
    // passed both is within the limit by construction.
    let status = if is_generated_file(&c.rel, &bytes) {
        "skipped_generated"
    } else if longest_line_chars(&bytes) > cfg.workspace.max_line_chars {
        // Minified JS and one-line JSON. Parsing them produces one enormous chunk and
        // a symbol table full of noise, so they are admitted to the index but not
        // chunked -- the same treatment as a generated file.
        "skipped_long_line"
    } else {
        "ready"
    };

    let text = String::from_utf8_lossy(&bytes);

    let (ast, parent_indices, chunks) = if status == "ready" {
        let ast = extract_symbols_and_calls(lang, &text);
        let raw_spans: Vec<(u32, u32)> = ast
            .symbols
            .iter()
            .map(|s| (s.start_line, s.end_line))
            .collect();
        // PRD 5.3 breadcrumb: smallest-strictly-containing rule, computed once here and reused
        // when persisting `symbols.parent_symbol_id`.
        let parent_indices = compute_parent_indices(&raw_spans);
        let spans: Vec<SymbolSpan> = ast
            .symbols
            .iter()
            .enumerate()
            .map(|(i, s)| SymbolSpan {
                name: s.name.clone(),
                kind: s.kind.clone(),
                start_line: s.start_line,
                end_line: s.end_line,
                scope_label: parent_indices[i]
                    .map(|j| ast.symbols[j].qualified_name.clone())
                    .unwrap_or_default(),
            })
            .collect();
        let chunks = chunk_source_with_symbols(&c.rel, &text, &cfg.chunking, &spans)
            .into_iter()
            .map(|ch| {
                // Attribute the chunk to the *smallest symbol whose body contains the chunk
                // start*. The previous "first symbol starting inside the window" rule labelled
                // half of all chunks with a symbol that begins after them, so the line range
                // shown in `peek` did not match the body returned for that symbol id.
                let idx = ast
                    .symbols
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.start_line <= ch.start_line && s.end_line >= ch.start_line)
                    .min_by_key(|(_, s)| s.end_line.saturating_sub(s.start_line))
                    .map(|(i, _)| i);
                let ch_hash = *blake3::hash(ch.content.as_bytes()).as_bytes();
                (ch, idx, ch_hash)
            })
            .collect();
        (ast, parent_indices, chunks)
    } else {
        (AstExtractResult::default(), Vec::new(), Vec::new())
    };

    Prepared::Changed(Box::new(ChangedFile {
        rel: c.rel.clone(),
        lang,
        size: c.size,
        mtime: c.mtime,
        hash: *hash.as_bytes(),
        status,
        ast,
        parent_indices,
        chunks,
    }))
}

fn compute_parent_indices(spans: &[(u32, u32)]) -> Vec<Option<usize>> {
    let mut out = vec![None; spans.len()];
    if spans.len() <= 64 {
        for (i, &(start, end)) in spans.iter().enumerate() {
            out[i] = spans
                .iter()
                .enumerate()
                .filter(|&(j, &(s2, e2))| {
                    j != i && s2 <= start && e2 >= end && (s2 < start || e2 > end)
                })
                .min_by_key(|&(j, &(s2, e2))| (e2.saturating_sub(s2), j))
                .map(|(j, _)| j);
        }
        return out;
    }

    // For large files, sweep sorted intervals with an active enclosing stack to avoid O(n^2).
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_unstable_by_key(|&i| (spans[i].0, std::cmp::Reverse(spans[i].1), i));
    let mut stack: Vec<usize> = Vec::new();
    for i in order {
        let (s, e) = spans[i];
        while let Some(&top) = stack.last() {
            if spans[top].1 < e {
                stack.pop();
            } else {
                break;
            }
        }
        out[i] = stack
            .iter()
            .rev()
            .copied()
            .find(|&j| spans[j].0 < s || spans[j].1 > e);
        if stack.last().is_none_or(|&top| spans[top] != spans[i]) {
            stack.push(i);
        }
    }
    out
}

/// Delete one indexed file and make its old symbol names part of the resolution scope.
///
/// Both a vanished path and a file that turned binary/unreadable can make a previously
/// ambiguous callee globally unique, so they must share this logic rather than one of them
/// silently skipping the scope update.
fn delete_indexed_file(
    tx: &rusqlite::Transaction<'_>,
    rel: &str,
    scope: &mut ScopeBuilder,
) -> AceResult<()> {
    if scope.enabled {
        let old: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT s.name FROM symbols s JOIN files fl ON fl.id = s.file_id
                      WHERE fl.rel_path = ?1",
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![rel], |r| r.get::<_, String>(0))
                .map_err(|e| AceError::Storage(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| AceError::Storage(e.to_string()))?
        };
        scope.names.extend(old);
    }
    tx.execute("DELETE FROM files WHERE rel_path = ?1", params![rel])
        .map_err(|e| AceError::Storage(e.to_string()))?;
    Ok(())
}

/// Write one prepared file. Serial by construction: it needs the transaction.
fn apply_prepared(
    tx: &rusqlite::Transaction<'_>,
    prepared: Prepared,
    report: &mut ReconcileReport,
    now_ts: i64,
    cfg: &AceConfig,
    scope: &mut ScopeBuilder,
    existing: &HashMap<String, (i64, i64, Vec<u8>)>,
) -> AceResult<()> {
    match prepared {
        Prepared::Nothing => Ok(()),
        Prepared::Purge(rel) => {
            delete_indexed_file(tx, &rel, scope)?;
            report.deleted += 1;
            Ok(())
        }
        Prepared::Touched { rel, size, mtime } => {
            tx.execute(
                "UPDATE files SET mtime_ns = ?1, size_bytes = ?2 WHERE rel_path = ?3",
                params![mtime, size, rel],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            report.unchanged += 1;
            Ok(())
        }
        Prepared::Changed(f) => write_changed(tx, *f, report, now_ts, cfg, scope, existing),
    }
}

fn write_changed(
    tx: &rusqlite::Transaction<'_>,
    f: ChangedFile,
    report: &mut ReconcileReport,
    now_ts: i64,
    cfg: &AceConfig,
    scope: &mut ScopeBuilder,
    existing: &HashMap<String, (i64, i64, Vec<u8>)>,
) -> AceResult<()> {
    if scope.enabled {
        // The names this file defines *now* are half the scope: an edge anywhere in the repo
        // whose callee has one of these names could newly bind to it.
        scope
            .names
            .extend(f.ast.symbols.iter().map(|sym| sym.name.clone()));
        // Imports matter too -- a call resolved through a re-export chain keys off the alias,
        // which is not a symbol name and would otherwise fall outside the scope.
        for imp in &f.ast.imports {
            scope.names.insert(imp.imported_name.clone());
            scope.names.insert(imp.local_alias.clone());
        }
        // And the names it used to define: deleting a symbol can make a previously ambiguous
        // name globally unique, which is an L4 match for edges that never changed.
        let old: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT s.name FROM symbols s JOIN files fl ON fl.id = s.file_id
                      WHERE fl.rel_path = ?1",
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![f.rel], |r| r.get::<_, String>(0))
                .map_err(|e| AceError::Storage(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| AceError::Storage(e.to_string()))?
        };
        scope.names.extend(old);
    }

    if existing.contains_key(&f.rel) {
        tx.prepare_cached("DELETE FROM files WHERE rel_path = ?1")
            .map_err(|e| AceError::Storage(e.to_string()))?
            .execute(params![f.rel])
            .map_err(|e| AceError::Storage(e.to_string()))?;
    }

    tx.execute(
        "INSERT INTO files(rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            f.rel,
            f.lang,
            f.size,
            f.mtime,
            f.hash.as_slice(),
            f.status,
            now_ts
        ],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    let file_id = tx.last_insert_rowid();
    if scope.enabled {
        scope.files.push(file_id);
    }
    report.added_or_updated += 1;

    if f.status != "ready" {
        return Ok(());
    }

    let mut sym_ids = Vec::with_capacity(f.ast.symbols.len());
    for sym in &f.ast.symbols {
        tx.prepare_cached(
            "INSERT INTO symbols(file_id, parent_symbol_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte, arity)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .map_err(|e| AceError::Storage(e.to_string()))?
        .execute(params![
            file_id,
            sym.name,
            sym.qualified_name,
            sym.kind,
            sym.signature,
            sym.visibility,
            sym.start_line,
            sym.end_line,
            sym.start_byte as i64,
            sym.end_byte as i64,
            sym.arity,
        ])
        .map_err(|e| AceError::Storage(e.to_string()))?;
        sym_ids.push(tx.last_insert_rowid());
    }

    // Record parameter types so a receiver call can be resolved through the type of
    // the variable it is called on. Inserted here rather than during resolution
    // because the type level is a SQL join, and it needs the rows on disk.
    for (i, sym) in f.ast.symbols.iter().enumerate() {
        // A repeated parameter name (`def f(a, a)` is legal, if unwise, Python) must not
        // reach the `OR REPLACE` twice: the second insert silently overwrote the first
        // param's type, which L3 receiver resolution then used for the wrong declaration.
        // Keep the first occurrence.
        let mut seen_locals: HashSet<&str> = HashSet::new();
        for (pname, ptype) in &sym.params {
            if !seen_locals.insert(pname.as_str()) {
                continue;
            }
            tx.prepare_cached(
                "INSERT OR REPLACE INTO symbol_locals(symbol_id, name, type_name)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?
            .execute(params![sym_ids[i], pname, ptype])
            .map_err(|e| AceError::Storage(e.to_string()))?;
        }
    }

    // Record containment so `symbol_outline` can nest methods under their type and
    // honour max_depth. Indices were computed once on the worker thread.
    for (i, parent_opt) in f.parent_indices.iter().enumerate() {
        if let Some(j) = *parent_opt {
            tx.prepare_cached("UPDATE symbols SET parent_symbol_id = ?1 WHERE id = ?2")
                .map_err(|e| AceError::Storage(e.to_string()))?
                .execute(params![sym_ids[j], sym_ids[i]])
                .map_err(|e| AceError::Storage(e.to_string()))?;
        }
    }

    for imp in &f.ast.imports {
        tx.prepare_cached(
            "INSERT INTO imports(file_id, raw_specifier, resolved_file_id, imported_name, local_alias, is_reexport, line)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6)",
        )
        .map_err(|e| AceError::Storage(e.to_string()))?
        .execute(params![
            file_id,
            imp.raw_specifier,
            imp.imported_name,
            imp.local_alias,
            imp.is_reexport as i32,
            imp.line,
        ])
        .map_err(|e| AceError::Storage(e.to_string()))?;
    }

    for call in &f.ast.calls {
        let src_sym_id = call.caller_symbol_idx.and_then(|i| sym_ids.get(i).copied());
        // confidence starts at 0.0 = "not resolved yet". The resolver raises it as it
        // resolves the edge; leaving a non-zero default here would make unresolved
        // edges outrank genuine L5 (0.40) matches in confidence-ordered queries and
        // would leak into per-file relatedness scores.
        tx.prepare_cached(
            "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
             VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?5, ?7, ?6, 0.0, 'ast')",
        )
        .map_err(|e| AceError::Storage(e.to_string()))?
        .execute(params![
            file_id,
            src_sym_id,
            call.callee_name,
            call.receiver_hint,
            call.call_arity,
            call.call_line,
            call.edge_kind,
        ])
        .map_err(|e| AceError::Storage(e.to_string()))?;
    }

    for (c, sym_idx, ch_hash) in &f.chunks {
        let (primary_sym_id, sym_name) = match sym_idx {
            Some(i) => (Some(sym_ids[*i]), f.ast.symbols[*i].name.as_str()),
            None => (None, c.symbol_name.as_str()),
        };
        // `prepare_cached` rather than `execute`: the statement is re-prepared on every call
        // otherwise, and a cold index runs this query once per chunk. The cache lives on the
        // connection, so it survives across files and across reconciles.
        tx.prepare_cached(
            "INSERT INTO chunks(file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .map_err(|e| AceError::Storage(e.to_string()))?
        .execute(params![
            file_id,
            primary_sym_id,
            f.rel,
            sym_name,
            ch_hash.as_slice(),
            c.start_line,
            c.end_line,
            c.non_ws_chars as i64,
            c.content,
            c.pretokenized
        ])
        .map_err(|e| AceError::Storage(e.to_string()))?;
        // Queue the new chunk for embedding. Draining the queue is what makes an
        // interrupted `index` resumable: the vectors that were already paid for are
        // in `embedding_cache`, everything still queued is re-embedded next run.
        // With no provider configured there is no work to queue -- otherwise the
        // queue would sit permanently full and `outbox_pending` would be noise.
        if cfg.embedding.provider != "disabled" {
            let chunk_id = tx.last_insert_rowid();
            tx.prepare_cached(
                "INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (?1, 'embed', ?2)",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?
            .execute(params![chunk_id, now_ts])
            .map_err(|e| AceError::Storage(e.to_string()))?;
        }
        report.total_chunks += 1;
    }

    Ok(())
}

#[cfg(test)]
mod scip_tests;
#[cfg(test)]
mod tests;
