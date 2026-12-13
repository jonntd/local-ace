use super::helpers::{missing_required, read_symbol_slice, render_outline, OutlineNode};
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
