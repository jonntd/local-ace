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
