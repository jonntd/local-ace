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
mod tests {
    use super::*;
    use crate::storage::sqlite::SqliteStore;

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_reconcile_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    /// The watcher used to decide with `!s.starts_with(".local-ace/")`. An event on the
    /// directory itself is reported as `.local-ace`, with no trailing slash, so it matched and
    /// started a reconcile -- which writes the WAL, which bumps that directory's mtime, which
    /// produces the same event again.
    #[test]
    fn test_an_event_on_an_ignored_directory_itself_is_ignored() {
        for rel in [
            ".local-ace",
            ".local-ace/index.db-wal",
            ".git",
            ".git/index",
            "target",
            "node_modules/pkg/index.js",
            "crates/x/target/debug/out",
        ] {
            assert!(
                is_ignored_rel_path(rel),
                "{rel} must not trigger a reconcile"
            );
        }
        for rel in ["src/main.rs", "crates/local-ace/src/lib.rs", "README.md"] {
            assert!(!is_ignored_rel_path(rel), "{rel} is a real source change");
        }
    }

    fn store_for(dir: &Path) -> SqliteStore {
        SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap()
    }

    /// `reconcile_workspace` returns `AceResult`, but the `files` snapshot query flattened
    /// row decode errors. A row that cannot be decoded was silently dropped from `existing`,
    /// which also hid it from the vanished-file diff and let the reconcile report success.
    #[test]
    fn test_a_file_row_that_cannot_be_decoded_aborts_the_reconcile() {
        let dir = temp_workspace("corrupt_file_row");
        let mut store = store_for(&dir);
        store
            .conn()
            .execute(
                "INSERT INTO files(rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                 VALUES (X'00', 'rust', 1, 0, X'01', 0)",
                [],
            )
            .unwrap();

        let result = reconcile_workspace(&mut store, &dir, &AceConfig::default());
        assert!(
            result.is_err(),
            "a file row that cannot be decoded must be reported, got {result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The binary probe looked at the first 4 KB only, so a file whose NUL bytes all sat past
    /// that window was admitted as text and chunked.
    #[test]
    fn test_a_nul_byte_past_the_first_four_kilobytes_still_marks_a_file_binary() {
        let dir = temp_workspace("binary_tail");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let mut blob = vec![b'a'; 8192];
        blob[8000] = 0;
        std::fs::write(dir.join("src/blob.bin"), &blob).unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let rows: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'src/blob.bin'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "a binary file must not enter the index at all");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that becomes binary is still present in the walk, so the generic `vanished`
    /// pass never saw it. The old implementation returned `Nothing` and left its chunks
    /// searchable forever; the index must instead drop rows whose backing text is gone.
    #[test]
    fn test_a_file_that_turns_binary_is_purged_from_the_index() {
        let dir = temp_workspace("turns_binary");
        let src = dir.join("src/a.rs");
        std::fs::write(&src, "pub fn alpha() {}\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        let chunks_before: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))
            .unwrap();
        assert!(chunks_before > 0, "the fixture must produce chunks");

        let mut binary = vec![b'x'; 4096];
        binary[100] = 0;
        std::fs::write(&src, &binary).unwrap();
        let report = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            report.deleted, 1,
            "a binary transition is an index deletion"
        );

        let chunks_after: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))
            .unwrap();
        let files_after: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'src/a.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            chunks_after, 0,
            "stale source text must not stay searchable"
        );
        assert_eq!(files_after, 0, "the file row must go with its chunks");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A transient walk failure must abort the reconcile, not be flattened away and then
    /// reinterpreted as "every unvisited file was deleted".
    #[cfg(unix)]
    #[test]
    fn test_a_walk_error_never_deletes_indexed_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_workspace("walk_error");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let locked = dir.join("src/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("b.rs"), "pub fn beta() {}\n").unwrap();
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            // Running privileged enough to ignore mode bits: the discriminator is invalid.
            let mut p = std::fs::metadata(&locked).unwrap().permissions();
            p.set_mode(0o755);
            let _ = std::fs::set_permissions(&locked, p);
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let result = reconcile_workspace(&mut store, &dir, &cfg);
        assert!(
            result.is_err(),
            "a walk error must fail the whole reconcile"
        );

        let rows: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'src/a.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1, "an unscannable tree must not wipe the index");

        let mut p = std::fs::metadata(&locked).unwrap().permissions();
        p.set_mode(0o755);
        let _ = std::fs::set_permissions(&locked, p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `max_file_bytes` used to be checked only after `std::fs::read` had already loaded the
    /// whole file, so it did not prevent the read it exists to prevent. The discriminator here
    /// is an oversized file the process cannot open at all: if the preparer tried to read it,
    /// it would get an error and record nothing; because the size is checked first, the file
    /// still gets its `skipped_large` row.
    #[cfg(unix)]
    #[test]
    fn test_oversized_file_is_never_read() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_workspace("oversized");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let big = dir.join("src/big.txt");
        std::fs::write(&big, "x".repeat(4096)).unwrap();

        let mut perms = std::fs::metadata(&big).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&big, perms).unwrap();
        if std::fs::read(&big).is_ok() {
            // Privileged enough to ignore the mode bits, so the discriminator proves nothing.
            let mut p = std::fs::metadata(&big).unwrap().permissions();
            p.set_mode(0o644);
            let _ = std::fs::set_permissions(&big, p);
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut cfg = AceConfig::default();
        cfg.workspace.max_file_bytes = 1024; // big.txt is 4096
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let status: Option<String> = store
            .conn()
            .query_row(
                "SELECT status FROM files WHERE rel_path = 'src/big.txt'",
                [],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(
            status.as_deref(),
            Some("skipped_large"),
            "an oversized file must be recorded without being read"
        );
        let chunks: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE rel_path = 'src/big.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunks, 0, "an oversized file must contribute no chunks");

        // Restore so the temporary directory can be removed.
        let mut p = std::fs::metadata(&big).unwrap().permissions();
        p.set_mode(0o644);
        let _ = std::fs::set_permissions(&big, p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_outbox_tracks_new_chunks_and_prunes_deleted_ones() {
        let dir = temp_workspace("outbox");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let mut cfg = AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let chunks = store.stats("ws", "openai_compat", 0).unwrap().total_chunks;
        assert!(chunks > 0, "fixture must produce chunks");
        assert_eq!(
            store.outbox_pending_count().unwrap(),
            chunks,
            "every new chunk must be queued for embedding"
        );

        std::fs::remove_file(dir.join("src/a.rs")).unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            store.outbox_pending_count().unwrap(),
            0,
            "deleting the file must prune its queue entries"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fingerprints of the database and its write-ahead log.
    ///
    /// `-shm` is deliberately excluded: it is shared memory, rewritten by any reader. Hashes
    /// rather than raw bytes so a failure prints a diff instead of a wall of binary.
    fn db_fingerprint(dir: &Path) -> Vec<(String, usize, String)> {
        ["index.db", "index.db-wal"]
            .iter()
            .filter_map(|name| {
                std::fs::read(dir.join(".local-ace").join(name))
                    .ok()
                    .map(|b| {
                        (
                            name.to_string(),
                            b.len(),
                            blake3::hash(&b).to_hex().to_string(),
                        )
                    })
            })
            .collect()
    }

    /// Number of tables in the connection's temp schema.
    ///
    /// `build_edge_scope` creates its three tables there, and only a run that actually reaches
    /// the write phase does. Counting them is the only in-process way to tell "returned early"
    /// from "opened a transaction that happened to change nothing": the file bytes are equal in
    /// both cases, because a `DELETE` matching zero rows dirties no page.
    fn temp_tables(store: &SqliteStore) -> i64 {
        store
            .conn()
            .query_row("SELECT count(*) FROM sqlite_temp_master", [], |r| r.get(0))
            .unwrap()
    }

    /// A reconcile that finds the tree exactly as the index recorded it must not write.
    ///
    /// Two separate claims, because one of them is easy to get wrong: the database and its WAL
    /// must be byte-identical afterwards, and the run must have returned before opening a
    /// transaction at all. The byte comparison alone would pass on the old code -- a no-op
    /// `DELETE` writes nothing -- so the temp-table count is what pins the skip down.
    #[test]
    fn test_a_reconcile_that_finds_no_change_writes_nothing() {
        let dir = temp_workspace("nowrite");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() { beta(); }\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();

        // A provider is configured so the outbox is populated: the run that must stay quiet is
        // the one with pending embedding work sitting in the queue, not a special empty case.
        let mut cfg = AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        let mut store = store_for(&dir);
        let first = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(first.added_or_updated, 2, "fixture must index both files");
        assert!(store.outbox_pending_count().unwrap() > 0);
        // The resolver keeps two working tables in the temp schema for the rest of the
        // connection, so the baseline is not zero; what matters is that it does not grow.
        let cold_tables = temp_tables(&store);

        let before = db_fingerprint(&dir);
        let second = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(second.added_or_updated, 0);
        assert_eq!(second.deleted, 0);
        assert_eq!(second.unchanged, 2, "the walk must still clear every file");
        assert_eq!(
            db_fingerprint(&dir),
            before,
            "a no-op reconcile must not touch the database or its WAL"
        );
        assert_eq!(
            temp_tables(&store),
            cold_tables,
            "a no-op reconcile must return before the write phase, not open a transaction"
        );

        // A deletion is a real change, and the run after it has to be quiet again -- otherwise
        // the skip only ever worked for trees that had never been modified.
        std::fs::remove_file(dir.join("src/b.rs")).unwrap();
        let third = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(third.deleted, 1);
        assert!(
            temp_tables(&store) > cold_tables,
            "a real change must build the edge-scope tables, or the guard above proves nothing"
        );
        let changed_tables = temp_tables(&store);
        let before = db_fingerprint(&dir);
        let fourth = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(fourth.unchanged, 1);
        assert_eq!(fourth.deleted, 0);
        assert_eq!(
            db_fingerprint(&dir),
            before,
            "the reconcile after a deletion must not write either"
        );
        assert_eq!(
            temp_tables(&store),
            changed_tables,
            "the skip must not rebuild the scope either"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_outbox_stays_empty_without_a_provider() {
        let dir = temp_workspace("noprovider");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            store.outbox_pending_count().unwrap(),
            0,
            "no provider means no embedding work to queue"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `clear_outbox` must not touch `embedding_cache`. The queue is a "still needs a vector"
    /// marker; the vectors themselves are keyed by content hash in the cache table, and a
    /// provider that comes back finds its work by scanning `chunks` directly.
    #[test]
    fn test_clearing_the_outbox_keeps_the_vectors_already_paid_for() {
        let dir = temp_workspace("clear_outbox");
        let store = store_for(&dir);
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/auth.rs', 'rust', 32, 1, X'01', 1);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                    start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 'src/auth.rs', 'verify_token', X'BB', 1, 3, 18,
                           'fn verify_token() {}', 'fn verify token');
                 INSERT INTO embedding_cache(content_only_hash, model_id, dim, vector_f16, updated_at)
                   VALUES (X'BB', 'test-model', 2, X'0001', 1);
                 INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1);",
            )
            .unwrap();

        assert_eq!(store.clear_outbox().unwrap(), 1);
        assert_eq!(store.outbox_pending_count().unwrap(), 0);

        let cached: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cached, 1,
            "a paid-for vector must survive the queue being emptied"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `prune_outbox` only removes rows whose chunk is gone. Rows whose chunk is alive but
    /// already has a vector are `clear_embedded_outbox`'s business, and rows whose chunk is
    /// alive with no vector are legitimate pending work. This pins which is which, so a
    /// future "just delete everything" cannot quietly drop resumable work.
    #[test]
    fn test_pruning_the_outbox_only_removes_rows_whose_chunk_is_gone() {
        let dir = temp_workspace("prune_scope");
        let store = store_for(&dir);
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/auth.rs', 'rust', 32, 1, X'01', 1);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                    start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 'src/auth.rs', 'verify_token', X'BB', 1, 3, 18,
                           'fn verify_token() {}', 'fn verify token');
                 INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1);
                 INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (999, 'embed', 1);",
            )
            .unwrap();

        assert_eq!(
            store.prune_outbox().unwrap(),
            1,
            "only the orphaned row goes"
        );
        assert_eq!(
            store.outbox_pending_count().unwrap(),
            1,
            "the row whose chunk still exists must stay queued"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The graph's own completeness, stated the way it should be read.
    ///
    /// `resolved / total` conflates two different things: a call we failed to resolve, and a
    /// call to `to_string()` that has no definition anywhere. This test pins the distinction
    /// on a fixture that contains both.
    #[test]
    fn test_stats_separate_resolvable_calls_from_external_ones() {
        let dir = temp_workspace("stats");
        // `beta()` and `alpha_name()` exist here; `max()` is imported from std and does not.
        // `to_string()` / `len()` are method calls into std.
        std::fs::write(
            dir.join("src/a.rs"),
            "use std::cmp::max;\n\npub fn alpha() {\n    beta();\n    let n = max(1, 2);\n    let s = alpha_name().to_string();\n    s.len();\n    let _ = n;\n}\n\npub fn beta() {}\n\nfn alpha_name() -> String {\n    String::new()\n}\n",
        )
        .unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let st = store.stats("ws", "disabled", 0).unwrap();
        assert!(st.edges_bare > 0, "the fixture has bare calls: {:?}", st);
        assert!(
            st.edges_bare_resolvable > 0,
            "`beta()` and `alpha_name()` exist in the workspace"
        );
        assert!(
            st.edges_bare_resolvable < st.edges_bare,
            "`max()` comes from std and must not count as resolvable: {:?}",
            st
        );
        assert_eq!(
            st.edges_bare_resolved, st.edges_bare_resolvable,
            "every bare call whose name exists locally must resolve: {:?}",
            st
        );
        assert!(
            st.edges_method > 0 && st.edges_method_resolved < st.edges_method,
            "method calls into std stay unresolved and must not be counted as failures: {:?}",
            st
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One file may not monopolise the candidate pool.
    ///
    /// A long file that repeats a query's vocabulary used to fill most of the top 40, so the
    /// ranking reflected which document was largest rather than which file answered the
    /// question. The cap keeps at least a few slots for everything else.
    #[test]
    fn test_fts_pool_caps_chunks_per_file() {
        let dir = temp_workspace("poolcap");
        let mut big = String::new();
        for i in 0..6 {
            big.push_str(&format!(
                "pub fn widget_{}() -> usize {{\n    // widget widget widget\n    {}\n}}\n\n",
                i, i
            ));
        }
        std::fs::write(dir.join("src/big.rs"), big).unwrap();
        std::fs::write(
            dir.join("src/other.rs"),
            "pub fn widget_elsewhere() -> usize {\n    1\n}\n",
        )
        .unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let hits = store.fts_search("\"widget\"", None, 40).unwrap();
        assert!(!hits.is_empty(), "the fixture must match something");
        let from_big = hits
            .iter()
            .filter(|(c, _)| c.rel_path == "src/big.rs")
            .count();
        assert!(
            from_big <= 3,
            "src/big.rs contributed {from_big} chunks; the pool cap is 3"
        );
        assert!(
            hits.iter().any(|(c, _)| c.rel_path == "src/other.rs"),
            "the smaller file must still reach the pool"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `extra_ignore_globs` was parsed and then ignored, so a project that excluded
    /// `**/fixtures/**` still got fixtures in the index and in its search results.
    #[test]
    fn test_extra_ignore_globs_excludes_matching_paths() {
        let dir = temp_workspace("globs");
        std::fs::create_dir_all(dir.join("src/fixtures")).unwrap();
        std::fs::write(dir.join("src/keep.rs"), "pub fn kept() {}\n").unwrap();
        std::fs::write(
            dir.join("src/fixtures/blob.rs"),
            "pub fn fixture_noise() {}\n",
        )
        .unwrap();

        let mut cfg = AceConfig::default();
        cfg.workspace.extra_ignore_globs = vec!["**/fixtures/**".to_string()];
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let kept: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'src/keep.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let skipped: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path LIKE '%fixtures%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1, "the ordinary file must still be indexed");
        assert_eq!(
            skipped, 0,
            "an ignored glob must keep the file out entirely"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_single_enormous_line_is_not_chunked() {
        // Minified JS / one-line JSON: 20k characters on one line.
        let dir = temp_workspace("longline");
        let blob = format!(
            "pub fn minified() {{ let x = \"{}\"; }}\n",
            "a".repeat(20_000)
        );
        std::fs::write(dir.join("src/min.js"), blob).unwrap();
        std::fs::write(dir.join("src/ok.rs"), "pub fn fine() {}\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let status: String = store
            .conn()
            .query_row(
                "SELECT status FROM files WHERE rel_path = 'src/min.js'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "skipped_long_line",
            "the file must be recorded, not parsed"
        );

        let min_chunks: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE rel_path = 'src/min.js'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            min_chunks, 0,
            "a single 20k-char line must not become a chunk"
        );

        let ok_chunks: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE rel_path = 'src/ok.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ok_chunks > 0, "the ordinary file must still be chunked");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_longest_line_counts_characters_not_bytes() {
        // 5 CJK characters are 15 bytes; a byte-based check would call this a 15-char line.
        assert_eq!(longest_line_chars("索引构建\nab\n".as_bytes()), 4);
        assert_eq!(longest_line_chars("ab\n索引构建".as_bytes()), 4);
        assert_eq!(longest_line_chars(b"no newline at end"), 17);
    }

    /// `reconcile_threads = 0` is documented as auto: half the cores, clamped to [2, 8].
    /// The clamp matters on a 2-core CI box (1 would be legal arithmetic but is not what
    /// the setting promises) and on a 128-core server (64 threads for a repo of 40 files
    /// is pure overhead).
    #[test]
    fn test_auto_reconcile_threads_stays_inside_the_documented_range() {
        let auto = reconcile_threads(0);
        assert!((2..=8).contains(&auto), "auto resolved to {}", auto);

        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        assert_eq!(auto, (cores / 2).clamp(2, 8));
    }

    #[test]
    fn test_explicit_reconcile_threads_is_honoured_but_clamped() {
        assert_eq!(reconcile_threads(1), 1);
        assert_eq!(reconcile_threads(4), 4);
        assert_eq!(
            reconcile_threads(MAX_RECONCILE_THREADS),
            MAX_RECONCILE_THREADS
        );
        // A typo must not try to spawn a thousand threads.
        assert_eq!(reconcile_threads(1000), MAX_RECONCILE_THREADS);
    }

    /// The parallel phase must not change what ends up in the index.
    ///
    /// Parsing and chunking moved off the writer thread, and chunk-to-symbol attribution now
    /// travels as a symbol *index* that is turned into an id later. If that mapping were off
    /// by one, `peek` would return the body of the neighbouring function -- a wrong answer
    /// that still looks like a valid one. Two stores, same content, one thread versus many.
    #[test]
    fn test_parallel_prepare_produces_an_identical_index() {
        let bodies = |dir: &Path, threads: usize| {
            let mut cfg = AceConfig::default();
            cfg.sync.reconcile_threads = threads;
            let mut store = store_for(dir);
            let report = reconcile_workspace(&mut store, dir, &cfg).unwrap();
            let stats = store.stats("ws", "disabled", 0).unwrap();
            (
                report.total_chunks,
                stats.total_files,
                stats.total_symbols,
                stats.total_chunks,
                stats.total_edges,
                stats.edges_resolved,
            )
        };

        // Enough files to cross PARALLEL_MIN_FILES, so the pool actually runs.
        let n = PARALLEL_MIN_FILES + 40;
        let mut dirs = Vec::new();
        for variant in ["serial", "parallel"] {
            let dir = temp_workspace(variant);
            for i in 0..n {
                // Each file calls the next one, so the graph has real edges to resolve.
                let callee = format!("fn f{}() {{}}\n", i + 1);
                let caller = format!("fn f{}() {{ f{}(); }}\n", i, i + 1);
                std::fs::write(dir.join("src").join(format!("m{}.rs", i)), callee).unwrap();
                std::fs::write(dir.join("src").join(format!("c{}.rs", i)), caller).unwrap();
            }
            dirs.push(dir);
        }

        let serial = bodies(&dirs[0], 1);
        let parallel = bodies(&dirs[1], 8);
        assert!(serial.3 > 0, "fixture must produce chunks");
        assert_eq!(
            serial, parallel,
            "parallel reconcile must produce the same index as serial"
        );

        // Spot-check the attribution that the index mapping feeds: `peek` on a symbol id
        // must return that symbol's body, not its neighbour's.
        let store = store_for(&dirs[1]);
        let (sym_name, content) = store
            .conn()
            .query_row(
                "SELECT s.name, c.content FROM symbols s JOIN chunks c ON c.primary_symbol_id = s.id
                 WHERE s.name = 'f7' LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap();
        assert_eq!(sym_name, "f7");
        assert!(
            content.contains("fn f7("),
            "chunk attributed to f7 must contain f7's body, got: {:?}",
            content
        );

        // Guard the deferred cold-build path (cache boost + dropped indexes/FTS triggers):
        // after reconcile returns, `cache_size` is back at -16000, `chunks_fts` matches newly
        // indexed content, and every trigger & secondary index matches the serial schema.
        let cache_size: i64 = store
            .conn()
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cache_size, -16000,
            "cold-build cache boost must be restored"
        );
        let fts_hits: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH 'f7'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(fts_hits >= 1, "chunks_fts must be rebuilt after cold load");
        let schema_of = |dir: &Path| -> Vec<(String, String, String)> {
            let s = store_for(dir);
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT type, name, sql FROM sqlite_master
                      WHERE sql IS NOT NULL ORDER BY type, name",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(
            schema_of(&dirs[0]),
            schema_of(&dirs[1]),
            "deferred cold-build DDL must restore every index and trigger verbatim"
        );

        for dir in &dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// PRD §5.8: a subtype edge must survive the write path and resolve to the base class.
    ///
    /// The AST test only proves extraction. This one covers the part that actually starved the
    /// graph: the INSERT hard-coded `'calls'`, so even a correctly extracted `extends` would
    /// have landed as a call site and no per-kind weight could ever see it.
    #[test]
    fn test_a_subclass_edge_keeps_its_kind_and_resolves_to_the_base_class() {
        let dir = temp_workspace("extends_edge");
        std::fs::write(dir.join("src/animal.ts"), "export class Animal {}\n").unwrap();
        std::fs::write(
            dir.join("src/dog.ts"),
            "import { Animal } from './animal';\nexport class Dog extends Animal {}\n",
        )
        .unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let (kind, confidence, dst): (String, f64, String) = store
            .conn()
            .query_row(
                "SELECT e.edge_kind, e.confidence, COALESCE(f.rel_path, '')
                   FROM edges e
                   LEFT JOIN symbols s ON s.id = e.dst_symbol_id
                   LEFT JOIN files f ON f.id = s.file_id
                  WHERE e.dst_name_hint = 'Animal'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "extends");
        assert_eq!(
            dst, "src/animal.ts",
            "the edge must resolve to the base class"
        );
        assert!(
            confidence >= 0.95,
            "an import-backed resolution is L1 (0.95), got {confidence}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dump every edge as (source file, line, callee, target file, target symbol, confidence).
    ///
    /// Symbol ids are insertion-order dependent and therefore not comparable across two
    /// databases; names and paths are.
    fn edge_fingerprint(store: &SqliteStore) -> Vec<(String, u32, String, String, String, i64)> {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT sf.rel_path, e.call_line, e.dst_name_hint,
                        COALESCE(tf.rel_path, ''), COALESCE(s.name, ''),
                        CAST(e.confidence * 100 AS INTEGER)
                   FROM edges e
                   JOIN files sf ON sf.id = e.src_file_id
                   LEFT JOIN symbols s ON s.id = e.dst_symbol_id
                   LEFT JOIN files tf ON tf.id = s.file_id
                  ORDER BY 1, 2, 3",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, u32>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .unwrap();
        rows.flatten().collect()
    }

    /// Scoped resolution must be indistinguishable from a full pass.
    ///
    /// An incremental reconcile only re-examines edges it can prove could have changed. That
    /// optimisation is only safe if it is *exactly* equivalent to resolving everything, so this
    /// test builds the same final tree twice: once by editing an existing index (scoped), once
    /// from scratch (unscoped), and compares every edge's binding and confidence.
    ///
    /// The edits are chosen to hit each way an untouched edge can change its answer:
    /// deleting a file makes a duplicated name globally unique (an edge in a file that never
    /// changed has to be re-resolved), adding a file makes a dangling call resolvable, and
    /// rewriting a file replaces its own edges.
    #[test]
    fn test_scoped_resolution_matches_a_full_pass() {
        let initial = [
            (
                "src/a.rs",
                "pub fn alpha() -> u32 { 1 }\npub fn save() -> u32 { 2 }\n",
            ),
            (
                "src/b.rs",
                "use crate::a::alpha;\npub fn beta() -> u32 { alpha() }\n",
            ),
            ("src/c.rs", "pub fn save() -> u32 { 3 }\n"),
            // Two `save`s exist, so this is ambiguous and stays unresolved.
            ("src/d.rs", "pub fn delta() -> u32 { save() }\n"),
            // `later` is defined nowhere yet.
            ("src/e.rs", "pub fn eps() -> u32 { later() }\n"),
        ];
        // Applied to the incremental workspace, and written directly into the reference one.
        let final_state = [
            ("src/a.rs", "pub fn alpha() -> u32 { 1 }\npub fn save() -> u32 { 2 }\npub fn omega() -> u32 { 4 }\n"),
            ("src/b.rs", "use crate::a::alpha;\npub fn beta() -> u32 { alpha() }\n"),
            ("src/d.rs", "pub fn delta() -> u32 { save() }\n"),
            ("src/e.rs", "pub fn eps() -> u32 { later() }\n"),
            ("src/f.rs", "pub fn later() -> u32 { 9 }\n"),
        ];

        let incr = temp_workspace("scope_incr");
        let reference = temp_workspace("scope_ref");
        for (path, body) in initial {
            std::fs::write(incr.join(path), body).unwrap();
        }
        for (path, body) in final_state {
            std::fs::write(reference.join(path), body).unwrap();
        }

        let cfg = AceConfig::default();
        let mut incr_store = store_for(&incr);
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        // Before the edit: `save` is ambiguous, `later` does not exist.
        let before = edge_fingerprint(&incr_store);
        let resolved = |fp: &[(String, u32, String, String, String, i64)], hint: &str| {
            fp.iter()
                .find(|e| e.2 == hint)
                .map(|e| e.4.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            resolved(&before, "save"),
            "",
            "two `save`s must stay ambiguous"
        );
        assert_eq!(
            resolved(&before, "later"),
            "",
            "`later` has no definition yet"
        );

        // Apply the edits, then reconcile again -- this is the scoped pass.
        std::fs::remove_file(incr.join("src/c.rs")).unwrap();
        for (path, body) in [
            ("src/a.rs", "pub fn alpha() -> u32 { 1 }\npub fn save() -> u32 { 2 }\npub fn omega() -> u32 { 4 }\n"),
            ("src/f.rs", "pub fn later() -> u32 { 9 }\n"),
        ] {
            std::fs::write(incr.join(path), body).unwrap();
        }
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        // The cold build of the same tree, with no scope at all.
        let mut ref_store = store_for(&reference);
        reconcile_workspace(&mut ref_store, &reference, &cfg).unwrap();

        let after = edge_fingerprint(&incr_store);
        assert_eq!(
            resolved(&after, "save"),
            "save",
            "deleting the duplicate must unblock L4"
        );
        assert_eq!(
            resolved(&after, "later"),
            "later",
            "the new file must satisfy the call"
        );
        assert_eq!(
            after,
            edge_fingerprint(&ref_store),
            "scoped resolution diverged from a full pass"
        );

        for dir in [&incr, &reference] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Editing the *defining* file must keep edges resolved that reach the callee through a
    /// `use ... as` alias in an untouched file. The edge's `dst_name_hint` is the alias, so
    /// selecting scope edges by the touched callee name alone missed them: after the FK
    /// cascade nulled `dst_symbol_id`, no resolution level could see the edge again, and the
    /// alias call site stayed unresolved forever while a cold rebuild resolved it fine.
    #[test]
    fn test_an_edit_of_the_callee_file_keeps_edges_resolved_through_other_files_aliases() {
        let dir = temp_workspace("alias_scope");
        std::fs::write(dir.join("src/m.rs"), "pub fn thing() -> u32 { 1 }\n").unwrap();
        std::fs::write(
            dir.join("src/g.rs"),
            "use crate::m::thing as stuff;\npub fn caller() -> u32 { stuff() }\n",
        )
        .unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let resolved_through_alias = |fp: &[(String, u32, String, String, String, i64)]| {
            fp.iter()
                .find(|e| e.2 == "stuff")
                .map(|e| (e.4.clone(), e.3.clone()))
                .unwrap_or_default()
        };
        let before = edge_fingerprint(&store);
        assert_eq!(
            resolved_through_alias(&before),
            ("thing".to_string(), "src/m.rs".to_string()),
            "the aliased call must resolve on the cold pass"
        );

        // Re-parse m.rs: its symbols are deleted and re-inserted, the FK cascade nulls the
        // edge's `dst_symbol_id`, and the scoped pass has to pick the edge up again -- the
        // alias is the only name the edge carries, so the scope must grow to include it.
        std::fs::write(
            dir.join("src/m.rs"),
            "pub fn thing() -> u32 { 2 }\npub fn extra() -> u32 { 3 }\n",
        )
        .unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let after = edge_fingerprint(&store);
        assert_eq!(
            resolved_through_alias(&after),
            ("thing".to_string(), "src/m.rs".to_string()),
            "editing the callee file dropped the `use ... as` call site's resolution"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `touch -t` sets tv_nsec = 0, i.e. exactly the whole-second precision that makes the
    /// size+mtime fast path unsafe. Spawning `touch` keeps the test free of a dev-dependency
    /// just for utimensat, and every CI platform has it.
    fn set_whole_second_mtime(path: &std::path::Path) {
        let status = std::process::Command::new("touch")
            .arg("-t")
            .arg("202001010000")
            .arg(path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "touch -t must be available on the test host"
        );
    }

    /// A whole-second mtime is not a fingerprint: filesystems that store only seconds can
    /// keep the exact same timestamp across a rewrite, and the fast path used to trust that,
    /// skipping the read and serving the old content forever.
    #[test]
    fn test_a_whole_second_mtime_is_not_trusted_to_skip_the_read() {
        let dir = temp_workspace("whole_second");
        std::fs::write(dir.join("src/x.rs"), "pub fn one() -> u32 { 1 }\n").unwrap();
        set_whole_second_mtime(&dir.join("src/x.rs"));

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        // Same size, same whole-second timestamp, different content.
        std::fs::write(dir.join("src/x.rs"), "pub fn two() -> u32 { 2 }\n").unwrap();
        set_whole_second_mtime(&dir.join("src/x.rs"));
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let symbol: String = store
            .conn()
            .query_row(
                "SELECT s.name FROM symbols s JOIN files f ON f.id = s.file_id
                  WHERE f.rel_path = 'src/x.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            symbol, "two",
            "a rewrite that kept size and whole-second mtime must still be re-read"
        );

        // And a genuinely unchanged whole-second file must not write on every reconcile:
        // the hash hit classifies as `Nothing` instead of `Touched`, which used to dirty
        // the row (and the WAL) once per run.
        let before = db_fingerprint(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            before,
            db_fingerprint(&dir),
            "a no-op reconcile of a whole-second file must not write"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `max_file_bytes` used to apply only to files that changed after the setting moved:
    /// raising it never re-admitted a `skipped_large` row, lowering it never demoted an
    /// indexed one. Both directions must converge on what a build with the new limit
    /// would produce.
    #[test]
    fn test_changing_max_file_bytes_reevaluates_what_the_old_limit_exempted() {
        let dir = temp_workspace("limit_reeval");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() -> u32 { 1 }\n").unwrap();
        std::fs::write(
            dir.join("src/big.rs"),
            format!("pub fn big() -> u32 {{ {} }}\n", "1+".repeat(64)),
        )
        .unwrap();

        let status_of = |store: &SqliteStore, rel: &str| -> String {
            store
                .conn()
                .query_row("SELECT status FROM files WHERE rel_path = ?1", [rel], |r| {
                    r.get(0)
                })
                .unwrap()
        };

        let mut cfg = AceConfig::default();
        cfg.workspace.max_file_bytes = 64; // a.rs fits, big.rs (152 bytes) does not.
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(status_of(&store, "src/big.rs"), "skipped_large");

        // Raise the limit: the exempted row must be re-admitted without the file changing.
        cfg.workspace.max_file_bytes = 1024;
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            status_of(&store, "src/big.rs"),
            "ready",
            "raising the limit must re-index the file the old limit exempted"
        );
        let chunks: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE rel_path = 'src/big.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(chunks > 0, "the re-admitted file must contribute chunks");

        // Lower it again: the file must be demoted by re-evaluation, not left indexed.
        cfg.workspace.max_file_bytes = 64;
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            status_of(&store, "src/big.rs"),
            "skipped_large",
            "lowering the limit must demote the file"
        );
        let chunks_after: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE rel_path = 'src/big.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunks_after, 0, "the demoted file must lose its chunks");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ignored-directory filter used to test the components of the *absolute* path, so
    /// a checkout at `.../target/myrepo` or `.../vendor/myrepo` matched the component above
    /// the workspace root: every file was dropped from the walk, the empty `seen_paths` read
    /// as a mass deletion, and the next reconcile wiped the index.
    #[test]
    fn test_a_repository_nested_under_an_ignored_directory_name_is_still_indexed() {
        let outer = temp_workspace("nested_root");
        let dir = outer.join("vendor").join("myrepo");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() -> u32 { 1 }\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        let report = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            report.added_or_updated, 1,
            "the file must be indexed; an ancestor directory's name is not an ignore rule"
        );

        // A second pass must not mistake the filtered walk for a mass deletion either.
        let report = reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            report.deleted, 0,
            "an ignored ancestor must not read as vanished files"
        );

        let _ = std::fs::remove_dir_all(&outer);
    }

    /// `fn f(a: Store, a: Config)` is a semantic error but a syntactically valid one, and it
    /// is indexed as written. The second `a` used to overwrite the first param's type row
    /// via `INSERT OR REPLACE`, so receiver resolution saw the wrong declaration.
    #[test]
    fn test_a_repeated_parameter_name_keeps_the_first_locals_row() {
        let dir = temp_workspace("dup_params");
        std::fs::write(dir.join("src/dup.rs"), "pub fn f(a: Store, a: Config) {}\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let rows: Vec<(String, String)> = store
            .conn()
            .prepare(
                "SELECT sl.name, sl.type_name FROM symbol_locals sl
                   JOIN symbols s ON s.id = sl.symbol_id WHERE s.name = 'f'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            rows,
            vec![("a".to_string(), "Store".to_string())],
            "the first declaration of a repeated parameter must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD 5.1 level 2: lock files, minified bundles, map files and wasm are *completely*
    /// ignored. Before this rule, `Cargo.lock` and a `.map` file were admitted as "ready" --
    /// a `.map` file is the original source next to the bundle, so the index carried every
    /// file twice and the ranking had two answers for the same function.
    #[test]
    fn test_artifacts_are_excluded_entirely() {
        let dir = temp_workspace("artifacts");
        std::fs::write(dir.join("Cargo.lock"), "# checksum hash\n").unwrap();
        std::fs::write(dir.join("package-lock.json"), "{}\n").unwrap();
        std::fs::write(dir.join("pnpm-lock.yaml"), "lockfileVersion: 6\n").unwrap();
        std::fs::write(dir.join("min.js"), "function a(){}\n").unwrap();
        std::fs::write(dir.join("min.min.js"), "function a(){}\n").unwrap();
        std::fs::write(dir.join("bundle.map"), "{\"sources\":[]}\n").unwrap();
        std::fs::write(dir.join("core.wasm"), b"\0asm\0\0\0\0").unwrap();
        std::fs::write(dir.join("src/main.rs"), "pub fn alpha() {}\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let rows: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files
                  WHERE rel_path LIKE '%Cargo.lock%'
                     OR rel_path LIKE '%package-lock.json%'
                     OR rel_path LIKE '%pnpm-lock.yaml%'
                     OR rel_path LIKE '%.min.js%'
                     OR rel_path LIKE '%bundle.map%'
                     OR rel_path LIKE '%.wasm%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "artifacts must not appear in files at all");

        // A plain .js file is source and stays.
        let plain: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'min.js'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(plain, 1, "min.js without a .min.js name is still source");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD 5.1 level 1: a project `.aceignore` carries exclusions without going through
    /// `extra_ignore_globs`, and `vendor/` is in the built-in blacklist.
    #[test]
    fn test_aceignore_and_vendor_are_excluded() {
        let dir = temp_workspace("aceignore");
        std::fs::write(dir.join(".aceignore"), "secrets/\n").unwrap();
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("secrets/a.rs"), "pub fn password() {}\n").unwrap();
        std::fs::create_dir_all(dir.join("vendor/x")).unwrap();
        std::fs::write(dir.join("vendor/x/lib.rs"), "pub fn vendored() {}\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "pub fn alpha() {}\n").unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let rows: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path LIKE '%vendor%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "vendor/ is in the built-in blacklist");

        let secret: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path LIKE '%password%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(secret, 0, ".aceignore must exclude secrets/");
        assert!(
            !std::fs::read_to_string(dir.join(".local-ace").join("config.toml"))
                .unwrap_or_default()
                .contains("secrets"),
            "the exclusion came from .aceignore, not extra_ignore_globs"
        );

        let main: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE rel_path = 'src/main.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(main, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD §11.3: moving a function to a new module while leaving a `pub use`
    /// re-export behind must incrementally re-target callers through the
    /// re-export chain with zero divergence from a cold full index.
    #[test]
    fn test_incremental_move_with_reexport_matches_cold_index() {
        let incr = temp_workspace("move_reexport_incr");
        let reference = temp_workspace("move_reexport_ref");
        std::fs::write(incr.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
        std::fs::write(
            reference.join("Cargo.toml"),
            "[package]\nname = \"probe\"\n",
        )
        .unwrap();

        std::fs::write(incr.join("src/a.rs"), "pub fn compute() -> u32 { 42 }\n").unwrap();
        std::fs::write(
            incr.join("src/caller.rs"),
            "use crate::a::compute;\npub fn run() -> u32 { compute() }\n",
        )
        .unwrap();

        let cfg = AceConfig::default();
        let mut incr_store = store_for(&incr);
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        // Move `compute` into `src/core.rs` and leave a re-export in `src/a.rs`.
        let final_files = [
            ("src/core.rs", "pub fn compute() -> u32 { 42 }\n"),
            ("src/a.rs", "pub use crate::core::compute;\n"),
            (
                "src/caller.rs",
                "use crate::a::compute;\npub fn run() -> u32 { compute() }\n",
            ),
        ];
        for (rel, body) in final_files {
            std::fs::write(incr.join(rel), body).unwrap();
            std::fs::write(reference.join(rel), body).unwrap();
        }
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        let mut ref_store = store_for(&reference);
        reconcile_workspace(&mut ref_store, &reference, &cfg).unwrap();

        let after = edge_fingerprint(&incr_store);
        assert!(
            after.iter().any(|e| e.0 == "src/caller.rs"
                && e.2 == "compute"
                && e.3 == "src/core.rs"
                && e.5 >= 95),
            "re-exported move must re-target caller to src/core.rs at L1 (>=0.95), got {:?}",
            after
        );
        assert_eq!(
            after,
            edge_fingerprint(&ref_store),
            "incremental move+re-export must match a cold index"
        );

        let _ = std::fs::remove_dir_all(&incr);
        let _ = std::fs::remove_dir_all(&reference);
    }

    /// PRD §7.3: `imports` edges weigh 0.7 in the file graph, but only if they exist.
    /// `sync_import_edges` projects every resolved `imports` row into exactly one edge per
    /// (file, target, kind): two `use` statements against the same module are one coupling,
    /// not 0.7 twice. `source = 'import'` keeps the row out of every binding level (they all
    /// filter `source = 'ast'`), so a module path can never be matched against a symbol name,
    /// and the bare-call stats must not count it as repair work that never happens.
    #[test]
    fn test_resolved_imports_gain_exactly_one_file_edge_that_no_binding_level_touches() {
        let dir = temp_workspace("import_file_edge");
        std::fs::write(
            dir.join("src/a.rs"),
            "pub fn alpha() -> u32 { 7 }\npub fn beta() -> u32 { 8 }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/caller.rs"),
            "use crate::a::alpha;\nuse crate::a::beta;\npub fn run() -> u32 { alpha() + beta() }\n",
        )
        .unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let structural = |store: &SqliteStore| -> Vec<(String, String, String, f64, Option<i64>)> {
            store
                .conn()
                .prepare(
                    "SELECT sf.rel_path, tf.rel_path, e.edge_kind, e.confidence, e.dst_symbol_id
                       FROM edges e
                       JOIN files sf ON sf.id = e.src_file_id
                       JOIN files tf ON tf.id = e.dst_file_id
                      WHERE e.source = 'import'",
                )
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .flatten()
                .collect()
        };
        assert_eq!(
            structural(&store),
            vec![(
                "src/caller.rs".to_string(),
                "src/a.rs".to_string(),
                "imports".to_string(),
                1.0,
                None
            )],
            "two uses of crate::a collapse into one file edge; it never binds a symbol"
        );

        // A second reconcile over an unchanged tree must not grow a second edge: the
        // repair has to be idempotent, or every sync would double the coupling weight.
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            structural(&store).len(),
            1,
            "re-running the projection must not duplicate the edge"
        );

        // The bare-call stats count `alpha()` and `beta()` -- not the structural edge,
        // which would otherwise report repair work that never happens.
        let st = store.stats("ws", "disabled", 0).unwrap();
        assert_eq!(
            st.edges_bare, 2,
            "stats must exclude file-level import edges: {st:?}"
        );

        // Deleting the target must drop the edge: `resolved_file_id` goes NULL with the
        // file row, and the repair's DELETE half collects the orphan.
        std::fs::remove_file(dir.join("src/a.rs")).unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert!(
            structural(&store).is_empty(),
            "a structural edge must not outlive the import that spawned it"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting an import target must delete the structural edge row itself, not merely
    /// null its `dst_file_id` via the FK cascade. The scoped repair skipped the importer
    /// because its own content did not change and its import no longer resolved to
    /// anything, leaving an orphan `source='import'` row that a cold index never creates.
    #[test]
    fn test_deleting_an_import_target_removes_its_structural_edge_row() {
        let dir = temp_workspace("import_edge_target_deleted");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() -> u32 { 7 }\n").unwrap();
        std::fs::write(
            dir.join("src/caller.rs"),
            "use crate::a::alpha;\npub fn run() -> u32 { alpha() }\n",
        )
        .unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        let count = |store: &SqliteStore| -> i64 {
            store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM edges WHERE source = 'import'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            count(&store),
            1,
            "the resolved import must produce one edge"
        );

        std::fs::remove_file(dir.join("src/a.rs")).unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        assert_eq!(
            count(&store),
            0,
            "the edge must be deleted, not left orphaned with a NULL target"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD §7.3: a re-export is its own edge kind at 1.2 -- `pub use crate::core::compute`
    /// in `src/a.rs` links `a.rs` to `core.rs`, while the plain `use crate::a::compute` in
    /// `caller.rs` links `caller.rs` to `a.rs` at 0.7. Same table, same writer, two kinds,
    /// two weights: if `is_reexport` were dropped from the projection both pairs would
    /// collapse to `imports` and the re-export's extra weight would vanish.
    #[test]
    fn test_a_reexport_row_gains_a_reexports_edge() {
        let dir = temp_workspace("reexport_file_edge");
        std::fs::write(dir.join("src/core.rs"), "pub fn compute() -> u32 { 42 }\n").unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub use crate::core::compute;\n").unwrap();
        std::fs::write(
            dir.join("src/caller.rs"),
            "use crate::a::compute;\npub fn run() -> u32 { compute() }\n",
        )
        .unwrap();

        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let rows: Vec<(String, String, String)> = store
            .conn()
            .prepare(
                "SELECT sf.rel_path, tf.rel_path, e.edge_kind
                   FROM edges e
                   JOIN files sf ON sf.id = e.src_file_id
                   JOIN files tf ON tf.id = e.dst_file_id
                  WHERE e.source = 'import'
                 ORDER BY 1",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "src/a.rs".to_string(),
                    "src/core.rs".to_string(),
                    "reexports".to_string()
                ),
                (
                    "src/caller.rs".to_string(),
                    "src/a.rs".to_string(),
                    "imports".to_string()
                ),
            ],
            "the re-export and the plain use must land as their own kinds on their own pairs"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD §11.3: deleting a method and its call site while keeping sibling
    /// methods intact must leave zero ghost symbols or edges and match a cold index.
    #[test]
    fn test_incremental_delete_method_and_caller_matches_cold_index() {
        let incr = temp_workspace("del_method_incr");
        let reference = temp_workspace("del_method_ref");

        std::fs::write(
            incr.join("src/store.rs"),
            "pub struct Store;\nimpl Store {\n    pub fn keep(&self) -> u32 { 1 }\n    pub fn drop_me(&self) -> u32 { 2 }\n}\n",
        )
        .unwrap();
        std::fs::write(
            incr.join("src/user.rs"),
            "use crate::store::Store;\npub fn run(s: &Store) -> u32 { s.keep() + s.drop_me() }\n",
        )
        .unwrap();

        let cfg = AceConfig::default();
        let mut incr_store = store_for(&incr);
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        // Remove `drop_me` and its call site while keeping `keep`.
        let final_files = [
            (
                "src/store.rs",
                "pub struct Store;\nimpl Store {\n    pub fn keep(&self) -> u32 { 1 }\n}\n",
            ),
            (
                "src/user.rs",
                "use crate::store::Store;\npub fn run(s: &Store) -> u32 { s.keep() }\n",
            ),
        ];
        for (rel, body) in final_files {
            std::fs::write(incr.join(rel), body).unwrap();
            std::fs::write(reference.join(rel), body).unwrap();
        }
        reconcile_workspace(&mut incr_store, &incr, &cfg).unwrap();

        let mut ref_store = store_for(&reference);
        reconcile_workspace(&mut ref_store, &reference, &cfg).unwrap();

        let ghost_syms: i64 = incr_store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM symbols WHERE name = 'drop_me'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ghost_syms, 0, "deleted method must not remain in symbols");

        let after = edge_fingerprint(&incr_store);
        assert!(
            !after.iter().any(|e| e.2 == "drop_me"),
            "deleted call site must leave no ghost edge: {:?}",
            after
        );
        assert_eq!(
            after,
            edge_fingerprint(&ref_store),
            "incremental method+caller deletion must match a cold index"
        );

        let _ = std::fs::remove_dir_all(&incr);
        let _ = std::fs::remove_dir_all(&reference);
    }
}

#[cfg(test)]
mod scip_tests {
    use super::*;
    use crate::storage::sqlite::SqliteStore;
    use std::path::Path;

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_scip_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    fn store_for(dir: &Path) -> SqliteStore {
        SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap()
    }

    #[test]
    fn test_reconcile_does_not_downgrade_scip_edges() {
        let dir = temp_workspace("keep");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() { beta(); }\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        // A SCIP edge whose symbol lookup failed at import time: confidence is compiler
        // truth, target is a bare name.
        store
            .conn()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, 'gamma', NULL, NULL, 'calls', 9, 1.0, 'scip')",
                [],
            )
            .unwrap();

        // Any change forces the reset + re-resolve path.
        std::fs::write(dir.join("src/c.rs"), "pub fn gamma() {}\n").unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let (conf, source): (f64, String) = store
            .conn()
            .query_row(
                "SELECT confidence, source FROM edges WHERE dst_name_hint = 'gamma' AND source = 'scip'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            conf, 1.0,
            "a SCIP edge must keep its confidence across reconciles"
        );
        assert_eq!(source, "scip");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ast_edges_are_still_reset_and_reresolved() {
        let dir = temp_workspace("reset");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() { beta(); }\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = store_for(&dir);
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        // An AST edge that lost its target keeps a stale confidence -- this must be cleared.
        store
            .conn()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, 'gone', NULL, NULL, 'calls', 9, 0.75, 'ast')",
                [],
            )
            .unwrap();

        std::fs::write(dir.join("src/c.rs"), "pub fn gamma() {}\n").unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let conf: f64 = store
            .conn()
            .query_row(
                "SELECT confidence FROM edges WHERE dst_name_hint = 'gone'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            conf, 0.0,
            "an AST edge pointing nowhere must read as unresolved"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
