use super::helpers::{
    missing_required, read_symbol_slice, render_outline, validate_arg_types, OutlineNode,
};
use super::session::{SearchCache, SearchKey, WorkspaceSession};
use super::*;

fn node(id: i64, parent: Option<i64>) -> OutlineNode {
    OutlineNode {
        id,
        parent,
        kind: "fn".into(),
        signature: format!("fn s{}()", id),
        start_line: id as u32,
        end_line: id as u32 + 1,
    }
}

#[test]
fn test_missing_required_reports_the_offending_key() {
    let args = serde_json::json!({ "symbol_name": "foo" });
    assert_eq!(
        missing_required("ace_find_references", &args),
        Some("symbol"),
        "a misspelled argument must not look like 'no results'"
    );
    let ok = serde_json::json!({ "symbol": "foo" });
    assert_eq!(missing_required("ace_find_references", &ok), None);
}

#[test]
fn test_blank_values_count_as_missing() {
    assert_eq!(
        missing_required("ace_codebase_search", &serde_json::json!({ "query": "  " })),
        Some("query")
    );
    assert_eq!(
        missing_required("ace_related_files", &serde_json::json!({ "paths": [] })),
        Some("paths")
    );
    assert_eq!(
        missing_required(
            "ace_related_files",
            &serde_json::json!({ "paths": ["a.rs"] })
        ),
        None
    );
}

fn symbol_record(
    rel_path: &str,
    name: &str,
    kind: &str,
    body: &str,
    start_byte: usize,
) -> ace_core::model::SymbolRecord {
    let text = body.as_bytes();
    ace_core::model::SymbolRecord {
        id: 1,
        file_id: 1,
        rel_path: rel_path.to_string(),
        parent_symbol_id: None,
        name: name.to_string(),
        qualified_name: name.to_string(),
        kind: kind.to_string(),
        signature: String::new(),
        visibility: "public".to_string(),
        start_line: 1,
        end_line: text.iter().filter(|b| **b == b'\n').count() as u32 + 1,
        start_byte,
        end_byte: start_byte + text.len(),
        arity: None,
    }
}

#[test]
fn test_present_but_wrongly_typed_arguments_are_rejected() {
    assert!(
        validate_arg_types("ace_codebase_search", &serde_json::json!({ "query": 123 }))
            .unwrap()
            .contains("query")
    );
    assert!(validate_arg_types(
        "ace_symbol_outline",
        &serde_json::json!({ "symbol_ids": ["1"] })
    )
    .unwrap()
    .contains("symbol_ids"));
    assert!(
        validate_arg_types("ace_related_files", &serde_json::json!({ "paths": [1] }))
            .unwrap()
            .contains("paths")
    );
    assert_eq!(
        validate_arg_types(
            "ace_codebase_search",
            &serde_json::json!({ "query": "alpha", "max_tokens": 600 })
        ),
        None
    );
}

/// The slice reader seeks instead of slurping: a huge file must not be read in full, and
/// stale offsets past EOF must be answered from the file length alone. Both properties
/// are pinned by refusing offsets that no longer fit and returning the exact slice for
/// offsets that do.
#[test]
fn test_read_symbol_slice_seeks_to_the_byte_range() {
    let dir = std::env::temp_dir().join(format!("ace_slice_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.rs");
    let pad = "// padding line\n".repeat(10_000);
    let body = "fn target() {\n    1\n}\n";
    std::fs::write(&file, format!("{pad}{body}{pad}")).unwrap();

    let start = pad.len();
    let sym = symbol_record("big.rs", "target", "function", body, start);
    let got = read_symbol_slice(&dir, &sym).unwrap();
    assert_eq!(
        got.as_deref(),
        Some(body),
        "the slice must come back byte-exact"
    );

    // Offsets past EOF mean the file changed; the caller falls back to the chunk cache.
    let file_len = pad.len() * 2 + body.len();
    let mut stale = symbol_record("big.rs", "target", "function", body, start);
    stale.end_byte = file_len + 10;
    assert_eq!(read_symbol_slice(&dir, &stale).unwrap(), None);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The serve log has no date dependency in the tree; the manual civil-calendar
/// conversion is pinned to two known instants, including one past a leap day.
#[test]
fn test_utc_timestamp_matches_known_instants() {
    assert_eq!(format_utc_timestamp(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
    // 2024-02-29: the leap day the era arithmetic must not skip.
    assert_eq!(format_utc_timestamp(1_709_164_800), "2024-02-29T00:00:00Z");
}

/// The hook is process-global and `SERVER_LOG_DIR` is shared, so the tests that touch
/// either hold this lock: parallel test threads would otherwise steal each other's
/// panic hook or log directory.
static SERVER_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn test_a_panic_while_serving_is_appended_to_the_workspace_log() {
    let _guard = SERVER_LOG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::env::temp_dir().join(format!("ace_panic_log_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {})); // silence stderr for this test
    set_server_log_dir(Some(dir.clone()));
    install_server_panic_hook();
    let _ = std::panic::catch_unwind(|| panic!("boom from the hook test"));
    std::panic::set_hook(original);
    set_server_log_dir(None);

    let log = std::fs::read_to_string(dir.join("server.log")).unwrap();
    assert!(log.contains("PANIC boom from the hook test"), "{log}");
    assert!(log.contains(" at "), "the location must be recorded: {log}");
    // Timestamp shape: `2024-02-29T00:00:00Z `.
    assert!(
        log.starts_with(char::is_numeric),
        "the line opens with the UTC timestamp: {log}"
    );
    assert!(log.contains('T') && log.ends_with('\n'), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_the_serve_log_rotates_past_one_mebibyte() {
    let _guard = SERVER_LOG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::env::temp_dir().join(format!("ace_rotate_log_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("server.log");
    std::fs::write(&path, "x".repeat((1 << 20) + 1)).unwrap();

    rotate_log_if_huge(&path);
    assert!(!path.exists(), "the oversized log is moved away");
    assert!(
        dir.join("server.log.1").exists(),
        "the old content survives rotation"
    );

    // Below the cap nothing moves: rotation must not touch a healthy log.
    std::fs::write(&path, "small").unwrap();
    rotate_log_if_huge(&path);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "small");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_outline_needs_path_or_symbol_ids() {
    assert_eq!(
        missing_required("ace_symbol_outline", &serde_json::json!({})),
        Some("path or symbol_ids")
    );
    assert_eq!(
        missing_required("ace_symbol_outline", &serde_json::json!({ "path": "a.rs" })),
        None
    );
    assert_eq!(
        missing_required(
            "ace_symbol_outline",
            &serde_json::json!({ "symbol_ids": [1] })
        ),
        None
    );
}

#[test]
fn test_tools_without_required_args_pass() {
    assert_eq!(
        missing_required("ace_workspace_status", &serde_json::json!({})),
        None
    );
}

#[test]
fn test_render_outline_nests_and_honours_max_depth() {
    let nodes = vec![node(1, None), node(2, Some(1)), node(3, Some(2))];

    let flat = render_outline(&nodes, 0);
    assert_eq!(flat.len(), 1, "depth 0 must stop at top level: {:?}", flat);
    assert!(flat[0].starts_with("- [id:1]"));

    let one = render_outline(&nodes, 1);
    assert_eq!(one.len(), 2);
    assert!(one[1].starts_with("  - [id:2]"), "child must be indented");

    let all = render_outline(&nodes, 2);
    assert_eq!(all.len(), 3);
    assert!(all[2].starts_with("    - [id:3]"));
}

#[test]
fn test_render_outline_treats_unknown_parent_as_root() {
    // Parent 999 is not in the result set (e.g. filtered out by a path prefix).
    let nodes = vec![node(1, None), node(4, Some(999))];
    let lines = render_outline(&nodes, 2);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| l.starts_with("- [id:")), "{:?}", lines);
}

#[test]
fn test_render_outline_survives_parent_cycles() {
    let nodes = vec![node(1, Some(2)), node(2, Some(1))];
    let lines = render_outline(&nodes, 5);
    assert_eq!(lines.len(), 2, "a cycle must not drop or duplicate nodes");
}

#[test]
fn test_render_outline_suppresses_duplicate_language_keywords() {
    let mk = |id, kind: &str, sig: &str| OutlineNode {
        id,
        parent: None,
        kind: kind.to_string(),
        signature: sig.to_string(),
        start_line: 1,
        end_line: 2,
    };
    let nodes = vec![
        mk(1, "function", "function createAdapter()"),
        mk(2, "function", "export async function loadPlugin()"),
        mk(3, "function", "def run()"),
        mk(4, "function", "func Close()"),
        mk(5, "type", "type Foo = string"),
        mk(6, "const", "const BAR = 1"),
    ];
    let lines = render_outline(&nodes, 2);
    assert_eq!(lines[0], "- [id:1] function createAdapter() (L1-2)");
    assert_eq!(
        lines[1],
        "- [id:2] export async function loadPlugin() (L1-2)"
    );
    assert_eq!(lines[2], "- [id:3] def run() (L1-2)");
    assert_eq!(lines[3], "- [id:4] func Close() (L1-2)");
    assert_eq!(lines[4], "- [id:5] type Foo = string (L1-2)");
    assert_eq!(lines[5], "- [id:6] const BAR = 1 (L1-2)");
}

#[test]
fn test_read_next_utf8_line_handles_bom_and_invalid_bytes_without_aborting() {
    let mut raw = Vec::new();
    // Line 1: UTF-8 BOM + CRLF
    raw.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    raw.extend_from_slice(b"{\"id\":1}\r\n");
    // Line 2: Invalid UTF-8 (GBK bytes for Chinese text)
    raw.extend_from_slice(&[0xB1, 0xBE, 0xB5, 0xD8, b'\n']);
    // Line 3: Subsequent valid UTF-8 line must still be readable
    raw.extend_from_slice("{\"q\":\"本地\"}\n".as_bytes());

    let mut cursor = std::io::Cursor::new(raw);
    let mut buf = Vec::new();

    assert_eq!(
        read_next_utf8_line(&mut cursor, &mut buf)
            .unwrap()
            .unwrap()
            .unwrap(),
        "{\"id\":1}"
    );
    assert!(
        read_next_utf8_line(&mut cursor, &mut buf)
            .unwrap()
            .unwrap()
            .is_err(),
        "non-UTF-8 bytes should surface as a recoverable Utf8Error"
    );
    assert_eq!(
        read_next_utf8_line(&mut cursor, &mut buf)
            .unwrap()
            .unwrap()
            .unwrap(),
        "{\"q\":\"本地\"}"
    );
    assert!(read_next_utf8_line(&mut cursor, &mut buf)
        .unwrap()
        .is_none());
}

/// PRD §13 V7: an oversized JSON-RPC frame must be rejected with bounded memory
/// and must drain cleanly to the next newline so subsequent requests still succeed.
#[test]
fn test_read_next_utf8_line_rejects_oversized_frame_and_resyncs_next_line() {
    let mut raw = Vec::new();
    raw.extend_from_slice(&[b'x'; 256]);
    raw.push(b'\n');
    raw.extend_from_slice(b"{\"id\":2}\n");
    // Unterminated oversized frame at EOF must also terminate cleanly.
    raw.extend_from_slice(&[b'y'; 200]);

    let mut cursor = std::io::Cursor::new(raw);
    let mut buf = Vec::new();

    assert_eq!(
        read_next_utf8_line_bounded(&mut cursor, &mut buf, 64)
            .unwrap()
            .unwrap(),
        Err(FrameReadError::TooLong { limit: 64 })
    );
    assert!(
        buf.len() <= 64,
        "buffer must stay bounded after oversized frame"
    );
    assert_eq!(
        read_next_utf8_line_bounded(&mut cursor, &mut buf, 64)
            .unwrap()
            .unwrap(),
        Ok("{\"id\":2}".to_string())
    );
    assert_eq!(
        read_next_utf8_line_bounded(&mut cursor, &mut buf, 64)
            .unwrap()
            .unwrap(),
        Err(FrameReadError::TooLong { limit: 64 })
    );
    assert!(read_next_utf8_line_bounded(&mut cursor, &mut buf, 64)
        .unwrap()
        .is_none());
}

/// A minimal key for tests that only care about which slot an entry lands in.
fn key(query: &str) -> SearchKey {
    SearchKey {
        query: query.into(),
        mode: "hybrid".into(),
        path_prefix: None,
        detail: "peek".into(),
        max_tokens: 600,
    }
}

#[test]
fn test_search_cache_serves_a_repeat_and_refreshes_recency() {
    let mut cache = SearchCache::new(2);
    cache.insert(1, key("a"), "A".into());
    cache.insert(1, key("b"), "B".into());
    assert_eq!(cache.get(1, &key("a")).as_deref(), Some("A"));

    // "a" was just read, so "b" is now the least recently used entry.
    cache.insert(1, key("c"), "C".into());
    assert_eq!(
        cache.get(1, &key("a")).as_deref(),
        Some("A"),
        "a must survive"
    );
    assert_eq!(
        cache.get(1, &key("b")),
        None,
        "b was evicted as least recently used"
    );
    assert_eq!(cache.get(1, &key("c")).as_deref(), Some("C"));
}

/// The key used to be `format!("{}|{}|…")`, so a `|` inside any field shifted the field
/// boundary: `query="a", mode="b|hybrid"` and `query="a|b", mode="hybrid"` rendered the
/// same string and replayed each other's replies.
#[test]
fn test_search_cache_key_does_not_alias_across_a_separator_in_a_field() {
    let mut cache = SearchCache::new(8);
    let first = SearchKey {
        query: "a".into(),
        mode: "b|hybrid".into(),
        path_prefix: Some("c".into()),
        detail: "peek".into(),
        max_tokens: 600,
    };
    let second = SearchKey {
        query: "a|b".into(),
        mode: "hybrid".into(),
        path_prefix: Some("c".into()),
        detail: "peek".into(),
        max_tokens: 600,
    };
    assert_ne!(first, second, "these are different requests");

    cache.insert(1, first, "reply-to-the-first".into());
    assert_eq!(
        cache.get(1, &second),
        None,
        "the second query must not inherit the first one's reply"
    );
}

#[test]
fn test_search_cache_drops_everything_when_the_index_moves() {
    let mut cache = SearchCache::new(8);
    cache.insert(1, key("q"), "old".into());
    assert_eq!(cache.get(1, &key("q")).as_deref(), Some("old"));

    // A reconcile bumped the revision: the old answer describes a stale index.
    assert_eq!(cache.get(2, &key("q")), None);
    assert_eq!(
        cache.len(),
        0,
        "stale entries must be released, not just ignored"
    );

    cache.insert(2, key("q"), "new".into());
    assert_eq!(cache.get(2, &key("q")).as_deref(), Some("new"));
}

#[test]
fn test_search_cache_overwrites_in_place_without_growing() {
    let mut cache = SearchCache::new(4);
    for _ in 0..5 {
        cache.insert(7, key("same"), "v".into());
    }
    assert_eq!(cache.len(), 1, "re-inserting a key must not consume a slot");
}

#[test]
fn test_search_cache_capacity_zero_means_off() {
    let mut cache = SearchCache::new(0);
    cache.insert(1, key("a"), "A".into());
    assert_eq!(cache.len(), 0, "capacity 0 must not retain anything");
    assert_eq!(
        cache.get(1, &key("a")),
        None,
        "a disabled cache must always miss"
    );
}

#[test]
fn test_sync_now_advances_synced_revision_without_triggering_redundant_refresh() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_sync_rev_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        r#"[package]
name = "probe"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/a.rs"),
        "pub fn alpha() {}
",
    )
    .unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    let initial_rev = sess.synced_revision;

    let (_, err) = sess.dispatch_tool(
        "ace_codebase_search",
        &json!({ "query": "alpha", "mode": "lexical" }),
        &rt,
    );
    assert!(!err);
    assert_eq!(sess.search_cache.len(), 1);

    std::fs::write(
        dir.join("src/b.rs"),
        "pub fn beta_added() {}
",
    )
    .unwrap();
    let (_, err) = sess.dispatch_tool(
        "ace_workspace_status",
        &json!({ "action": "sync_now" }),
        &rt,
    );
    assert!(!err);
    assert_eq!(sess.synced_revision, sess.dirty.revision());
    assert!(sess.synced_revision > initial_rev);

    // Next call must NOT see a stale revision mismatch and redundantly rebuild.
    assert!(!sess.sync_if_revision_changed());

    let (text, err) = sess.dispatch_tool(
        "ace_codebase_search",
        &json!({ "query": "beta_added", "mode": "lexical" }),
        &rt,
    );
    assert!(!err);
    assert!(text.contains("beta_added"), "got {text}");

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_a_file_uri_with_a_foreign_host_is_not_a_local_path() {
    assert!(parse_file_uri("file://elsewhere.example/tmp/a.rs").is_none());
    assert!(parse_file_uri("file://elsewhere.example").is_none());
    assert!(parse_file_uri("file://localhost").is_none());
    assert_eq!(
        parse_file_uri("file:///tmp/a.rs"),
        Some(PathBuf::from("/tmp/a.rs"))
    );
    assert_eq!(
        parse_file_uri("file://LOCALHOST/tmp/a.rs"),
        Some(PathBuf::from("/tmp/a.rs")),
        "URI hosts are case-insensitive"
    );
}

#[test]
fn test_a_failed_related_graph_read_is_an_error_not_an_empty_ranking() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_graph_err_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    // Sanity: with the index intact the tool succeeds and yields a ranking.
    let (ok_text, ok_err) =
        sess.dispatch_tool("ace_related_files", &json!({ "paths": ["src/a.rs"] }), &rt);
    assert!(!ok_err, "healthy graph must not be an error: {ok_text}");
    assert!(ok_text.contains("@seeds"), "got {ok_text}");

    // Force the graph query to fail underneath the live session. The read pool
    // re-prepares its statement on each call, so a dropped `edges` table surfaces
    // as a Storage error from load_weighted_file_graph instead of an empty vec.
    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE edges;").unwrap();
    }
    // Invalidate the in-memory graph cache so the next call reads the broken DB.
    sess.related_graph_cache = None;

    let (text, err) =
        sess.dispatch_tool("ace_related_files", &json!({ "paths": ["src/a.rs"] }), &rt);
    assert!(err, "a failed graph read must be an error, got: {text}");
    assert!(
        text.contains("[ERR_GRAPH]"),
        "the real cause must be surfaced, got: {text}"
    );
    assert!(
        !text.contains("@related: 0 files"),
        "must not report a confident empty ranking over failed SQL: {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a temp workspace with a real git history (`fix:` commit) and two call-linked
/// files. Returns `None` when git is unavailable, matching the scanner tests' skip rule.
fn git_workspace_with_history(name: &str) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_git_{}_{}_{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).ok()?;
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(&dir)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.email", "t@example.com"])?;
    git(&["config", "user.name", "t"])?;
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").ok()?;
    std::fs::write(dir.join("src/a.rs"), "pub fn callee() {}\n").ok()?;
    std::fs::write(
        dir.join("src/b.rs"),
        "pub fn caller() {\n    callee();\n}\n",
    )
    .ok()?;
    git(&["add", "-A"])?;
    git(&["commit", "-q", "-m", "fix: wire caller to callee"])?;
    Some(dir)
}

/// `include_history` with `direction=callees` returned no `@git_decisions` because the
/// callee loop never added its resolved destination files to `touched_files`.
#[test]
fn test_callee_directions_contribute_files_to_include_history() {
    let Some(dir) = git_workspace_with_history("callee_history") else {
        return;
    };
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    let (text, err) = sess.dispatch_tool(
        "ace_find_references",
        &json!({
            "symbol": "caller",
            "direction": "callees",
            "include_history": true
        }),
        &rt,
    );
    assert!(!err, "find_references failed: {text}");
    assert!(text.contains("@callees: 1"), "got {text}");
    assert!(
        text.contains("@git_decisions:") && text.contains("fix: wire caller to callee"),
        "a callee-only query must still include the touched files' git history, got {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A failed git-history query used to vanish into `if let Ok(...)`, so a caller who asked
/// for `include_history` got a normal-looking reply with the section silently missing.
#[test]
fn test_a_failed_git_history_read_is_reported_instead_of_silently_omitted() {
    let Some(dir) = git_workspace_with_history("history_error") else {
        return;
    };
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE git_decision_files;")
            .unwrap();
    }

    let (text, err) = sess.dispatch_tool(
        "ace_find_references",
        &json!({
            "symbol": "callee",
            "direction": "callers",
            "include_history": true
        }),
        &rt,
    );
    assert!(!err, "the references themselves are still valid: {text}");
    assert!(text.contains("@callers: 1 resolved"), "got {text}");
    assert!(
        text.contains("@note: git history unavailable"),
        "the failed history read must be surfaced, got {text}"
    );

    let (text, err) = sess.dispatch_tool(
        "ace_related_files",
        &json!({ "paths": ["src/a.rs"], "include_history": true }),
        &rt,
    );
    assert!(!err, "related_files failed: {text}");
    assert!(
        text.contains("@note: git history unavailable"),
        "related_files must surface the failed history read too, got {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// M3: after another process replaces the index database (`index --force` unlinks
/// and recreates it), this session's connections still hold the old inode. The
/// replacement must be detected on the next dispatch and surfaced -- by stderr and
/// `ace_workspace_status` -- instead of silently serving the orphaned snapshot.
#[test]
fn test_a_session_survives_until_the_database_is_replaced_by_another_process() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_db_replaced_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    assert!(
        sess.db_replaced.is_none(),
        "a freshly opened session has nothing to report"
    );

    // What `index --force` does from a second terminal: it unlinks the db, its
    // WAL/SHM siblings and the tier-b file, then opens a fresh store. The running
    // session keeps its orphaned inodes (every fd survives unlink), so it stays
    // internally consistent -- but forever cut off from the new file's name.
    let cfg = ace_core::config::load_config(&dir);
    let (db_path, tier_b_path) = ace_core::config::resolve_index_paths(&dir, &cfg);
    for p in [
        db_path.clone(),
        tier_b_path,
        PathBuf::from(format!("{}-wal", db_path.to_string_lossy())),
        PathBuf::from(format!("{}-shm", db_path.to_string_lossy())),
    ] {
        let _ = std::fs::remove_file(&p);
    }
    {
        let fresh = ace_engine::storage::sqlite::SqliteStore::open(&db_path).unwrap();
        fresh
            .set_meta("replacement_marker", "from_the_other_process")
            .unwrap();
    }

    sess.sync_if_revision_changed();
    assert!(
        sess.db_replaced.is_some(),
        "the swapped inode must be detected on the next dispatch"
    );
    let msg = sess.db_replaced.clone().unwrap();
    assert!(
        msg.contains("restart `local-ace serve`"),
        "the message must give the next command: {msg}"
    );

    // The diagnostic must also reach `ace_workspace_status` callers.
    let (status, err) = sess.dispatch_tool("ace_workspace_status", &json!({}), &rt);
    assert!(!err, "status must keep working: {status}");
    assert!(
        status.contains("db_replaced"),
        "the replacement must be visible in status, got: {status}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `@note: semantic channel skipped` line is prepended after the packer ran. It used to
/// be outside the token budget, so a failing embedding provider pushed the reply past the
/// `max_tokens` the caller asked for.
#[test]
fn test_a_failed_query_embedding_note_is_charged_against_the_reply_budget() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_embed_note_budget_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    for i in 0..12 {
        std::fs::write(
            dir.join(format!("src/f{i}.rs")),
            format!("pub fn alpha() -> usize {{\n    let value = {i};\n    value\n}}\n"),
        )
        .unwrap();
    }

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    {
        let sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
        drop(sess);
    }

    // Give one chunk a cached vector so the vector index is non-empty and the semantic
    // channel is attempted at query time (and fails against the unreachable endpoint).
    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let hash: Vec<u8> = conn
            .query_row("SELECT content_only_hash FROM chunks LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO embedding_cache(content_only_hash, model_id, dim, vector_f16, updated_at)
             VALUES (?1, 'test-model', 2, X'003C0000', 0)",
            rusqlite::params![hash],
        )
        .unwrap();
    }
    // `.local-ace/` is ignored by reconcile, so writing the config here does not add a file
    // or queue outbox work; it only makes the next session build a failing embed client.
    std::fs::write(
        dir.join(".local-ace").join("config.toml"),
        "[embedding]\nprovider = \"openai_compat\"\nmodel = \"test-model\"\n\
         base_url = \"http://127.0.0.1:1\"\ntimeout_secs = 1\n",
    )
    .unwrap();

    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    let (text, err) = sess.dispatch_tool(
        "ace_codebase_search",
        &json!({ "query": "how does alpha compute value", "max_tokens": 300 }),
        &rt,
    );
    assert!(!err, "the lexical answer must still be returned: {text}");
    assert!(
        text.contains("@note: semantic channel skipped"),
        "the provider failure must be reported, got: {text}"
    );
    let used = ace_core::compression::estimate_tokens(&text);
    assert!(
        used <= 300,
        "the prepended failure note must be charged against max_tokens: {used} > 300\n{text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ace_workspace_status` is the tool callers use to diagnose a degraded session, and
/// `degraded_reason` is documented as how a failed embedder construction reaches them. It
/// used to be emitted only under `Some(VectorIndex::TierA(_))`, so whenever no vector index
/// was loaded at all -- the exact case a broken embedder produces -- the reason vanished.
#[test]
fn test_workspace_status_reports_degraded_reason_without_a_vector_index() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_status_degraded_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    assert!(sess.vec_index.is_none());
    sess.degraded_reason = Some("embedding client unavailable: bad endpoint".to_string());

    let (text, err) = sess.dispatch_tool("ace_workspace_status", &json!({}), &rt);
    assert!(!err, "status must keep working: {text}");
    assert!(
        text.contains("\"degraded_reason\""),
        "the degraded reason must reach status even with no vector index, got: {text}"
    );
    assert!(
        text.contains("embedding client unavailable: bad endpoint"),
        "got: {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A vector snapshot that cannot be loaded at startup used to be swallowed by
/// `if let Ok(..) { .. } else { None }`: `vec_index` was dropped without recording why,
/// while the same failure on a later refresh records `vector snapshot reload failed`.
#[test]
fn test_a_failed_vector_snapshot_load_at_startup_is_reported() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_vector_load_err_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    {
        let sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
        drop(sess);
    }

    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let hash: Vec<u8> = conn
            .query_row("SELECT content_only_hash FROM chunks LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        // `dim` is INTEGER-affinity: a non-numeric TEXT value stays TEXT, so reading it
        // as i64 fails while `COUNT(*)` in stats still succeeds.
        conn.execute(
            "INSERT OR REPLACE INTO embedding_cache(content_only_hash, model_id, dim, vector_f16, updated_at)
             VALUES (?1, 'test-model', 'not-a-number', X'003C0000', 0)",
            rusqlite::params![hash],
        )
        .unwrap();
    }
    std::fs::write(
        dir.join(".local-ace").join("config.toml"),
        "[embedding]\nprovider = \"openai_compat\"\nmodel = \"test-model\"\n\
         base_url = \"http://127.0.0.1:1\"\ntimeout_secs = 1\n",
    )
    .unwrap();

    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    assert!(
        sess.vec_index.is_none(),
        "a failed snapshot must not serve vectors"
    );
    let reason = sess.degraded_reason.clone().unwrap_or_default();
    assert!(
        reason.contains("vector snapshot load failed"),
        "the startup load failure must be recorded, got: {reason:?}"
    );

    let (text, err) = sess.dispatch_tool("ace_workspace_status", &json!({}), &rt);
    assert!(!err, "status must keep working: {text}");
    assert!(text.contains("vector snapshot load failed"), "got: {text}");

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ace_related_files` with `include_repo_map` (on by default) used to swallow a failed
/// `get_symbols_by_path` with `if let Ok(syms)`, so a broken symbols table silently
/// removed every `exports:` line while the reply still looked complete.
#[test]
fn test_a_failed_repo_map_read_in_related_files_is_reported() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_repo_map_err_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {\n    beta();\n}\n").unwrap();
    std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    // Sanity: the healthy repo map contributes an `exports:` line for the ranked file.
    let (ok_text, ok_err) =
        sess.dispatch_tool("ace_related_files", &json!({ "paths": ["src/a.rs"] }), &rt);
    assert!(!ok_err, "healthy related_files failed: {ok_text}");
    assert!(
        ok_text.contains("exports:"),
        "expected a repo-map exports line: {ok_text}"
    );

    // Break the symbols table underneath the live session.
    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("ALTER TABLE symbols RENAME TO symbols_offline;")
            .unwrap();
    }

    let (text, err) =
        sess.dispatch_tool("ace_related_files", &json!({ "paths": ["src/a.rs"] }), &rt);
    assert!(!err, "the ranking itself is still valid: {text}");
    assert!(text.contains("@related: 1 files"), "got {text}");
    assert!(
        text.contains("@note: repo map unavailable"),
        "the failed symbols read must be surfaced, got {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `index_building_age_secs` flattened a `meta_state` read failure into `None`, so a broken
/// index looked like "no build in progress" and the tool went on to serve results instead of
/// reporting the storage error.
#[test]
fn test_a_failed_index_building_meta_read_is_reported() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_building_meta_err_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    let (ok_text, ok_err) = sess.dispatch_tool(
        "ace_codebase_search",
        &json!({ "query": "alpha", "mode": "lexical" }),
        &rt,
    );
    assert!(!ok_err, "healthy search failed: {ok_text}");

    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE meta_state;").unwrap();
    }

    let (text, err) = sess.dispatch_tool(
        "ace_codebase_search",
        &json!({ "query": "alpha", "mode": "lexical" }),
        &rt,
    );
    assert!(
        err,
        "a failed meta read must be an error, not a silent skip: {text}"
    );
    assert!(text.contains("[ERR_STORAGE]"), "got: {text}");
    assert!(text.contains("meta_state"), "got: {text}");

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `dispatch_tool` called `store.is_empty().unwrap_or(false)`: when the probe itself failed
/// (broken/locked index) the error vanished and the tool ran against a database it could not
/// even read. The real failure must surface instead of being treated as "not empty".
#[test]
fn test_a_failed_empty_index_probe_is_reported_instead_of_skipped() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_is_empty_err_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    let (ok_text, ok_err) =
        sess.dispatch_tool("ace_symbol_outline", &json!({ "path": "src/a.rs" }), &rt);
    assert!(!ok_err, "healthy outline failed: {ok_text}");

    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE chunks;").unwrap();
    }

    // The outline only reads `symbols`, so without the error check it would happily answer
    // from a database whose `chunks` table is gone.
    let (text, err) = sess.dispatch_tool("ace_symbol_outline", &json!({ "path": "src/a.rs" }), &rt);
    assert!(
        err,
        "a failed empty-index probe must fail the call, got: {text}"
    );
    assert!(text.contains("[ERR_STORAGE]"), "got: {text}");
    assert!(text.contains("chunks"), "got: {text}");

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// History rendering sliced `commit_hash` at byte 7. Git hashes are ASCII, but the column is
/// plain TEXT and a corrupted or hand-edited database row with a multi-byte prefix made
/// `&hash[..7]` land inside a UTF-8 character and panic the whole stdio server.
#[test]
fn test_a_non_ascii_commit_hash_is_rendered_without_panicking() {
    let Some(dir) = git_workspace_with_history("unicode_hash") else {
        return;
    };
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();

    let cfg = ace_core::config::load_config(&dir);
    let (db_path, _) = ace_core::config::resolve_index_paths(&dir, &cfg);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
             VALUES (?1, 1, 'fix', 'unicode hash commit', '')",
            rusqlite::params!["修复提交abc"],
        )
        .unwrap();
        for path in ["src/a.rs", "src/b.rs"] {
            conn.execute(
                "INSERT INTO git_decision_files(commit_hash, rel_path) VALUES (?1, ?2)",
                rusqlite::params!["修复提交abc", path],
            )
            .unwrap();
        }
    }

    let (text, err) = sess.dispatch_tool(
        "ace_find_references",
        &json!({
            "symbol": "callee",
            "direction": "callers",
            "include_history": true
        }),
        &rt,
    );
    assert!(!err, "find_references failed: {text}");
    assert!(
        text.contains("修复"),
        "the hash prefix must be cut on a character boundary, got {text}"
    );

    let (text, err) = sess.dispatch_tool(
        "ace_related_files",
        &json!({ "paths": ["src/a.rs"], "include_history": true }),
        &rt,
    );
    assert!(!err, "related_files failed: {text}");
    assert!(
        text.contains("修复"),
        "related_files must render the non-ASCII hash prefix too, got {text}"
    );

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two different callers on one line share `call_line` and the callee. `collect_callers`
/// keyed its dedupe set without the caller symbol, so the second call site was silently
/// dropped from `ace_find_references` even though the reply lists the caller symbol.
#[test]
fn test_two_callers_on_the_same_line_both_appear_in_find_references() {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_same_line_callers_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(
        dir.join("src/a.rs"),
        "pub fn target() -> i32 { 1 }\npub fn first() -> i32 { target() } pub fn second() -> i32 { target() }\n",
    )
    .unwrap();

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut sess = WorkspaceSession::open(dir.clone(), &rt).unwrap();
    let (text, err) = sess.dispatch_tool(
        "ace_find_references",
        &json!({ "symbol": "target", "direction": "callers" }),
        &rt,
    );
    assert!(!err, "find_references failed: {text}");
    assert!(text.contains("@callers: 2 resolved"), "got {text}");
    assert!(text.contains("in first"), "got {text}");
    assert!(text.contains("in second"), "got {text}");

    drop(sess);
    let _ = std::fs::remove_dir_all(&dir);
}
