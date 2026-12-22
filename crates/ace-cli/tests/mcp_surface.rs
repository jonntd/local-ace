//! End-to-end tests for the stdio MCP surface.
//!
//! These drive the real binary over stdin/stdout instead of calling `dispatch_tool` directly,
//! because the failures that matter here live in the protocol layer: a dropped line, a
//! missing error code, a tool that answers with an empty success where it should error.
//! Every behaviour asserted below was at some point broken and found by hand; the point of
//! this file is that finding it by hand never has to happen twice.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Server {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_local-ace"))
            .args(["serve", "--root"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("server binary must start");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut server = Self {
            child,
            stdin,
            stdout,
        };
        let init = server.request("initialize", json!({}));
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        server
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn read_response(&mut self) -> Value {
        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .expect("server closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad JSON {line:?}: {e}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.send_raw(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string(),
        );
        self.read_response()
    }

    fn call(&mut self, tool: &str, args: Value) -> (String, bool) {
        let resp = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let result = resp
            .get("result")
            .unwrap_or_else(|| panic!("no result: {resp}"));
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (text, result["isError"].as_bool().unwrap_or(false))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_{}_{}_{}",
        name,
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
        "pub fn alpha() {\n    beta();\n}\n\npub fn beta() {}\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/b.rs"), "pub fn gamma() {}\n").unwrap();
    dir
}

fn index(dir: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["index", "--root"])
        .arg(dir)
        .arg("--no-embed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_protocol_level_errors_are_reported_not_dropped() {
    let dir = workspace("proto");
    index(&dir);
    let mut s = Server::start(&dir);

    // Invalid JSON must produce -32700 rather than being silently ignored: a dropped line
    // leaves the client waiting forever.
    s.send_raw("{ this is not json");
    let resp = s.read_response();
    assert_eq!(resp["error"]["code"], -32700, "got {resp}");
    assert!(resp["id"].is_null());

    // Unknown method must produce -32601.
    let resp = s.request("tools/nonexistent", json!({}));
    assert_eq!(resp["error"]["code"], -32601, "got {resp}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_tool_list_is_the_static_five() {
    let dir = workspace("tools");
    index(&dir);
    let mut s = Server::start(&dir);
    let resp = s.request("tools/list", json!({}));
    let tools = resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "ace_codebase_search",
            "ace_symbol_outline",
            "ace_find_references",
            "ace_related_files",
            "ace_workspace_status",
        ],
        "the tool surface is frozen for prompt caching"
    );
    // PRD §8 budget: the whole schema must stay well under 1,500 tokens.
    let chars = serde_json::to_string(tools).unwrap().len();
    assert!(chars < 6_000, "schema grew to {chars} chars");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_modern_protocol_wire_fields_are_present() {
    let dir = workspace("wire");
    index(&dir);
    let mut s = Server::start(&dir);

    // 2026-07-28 clients probe with server/discover before initialize; without it,
    // pin-mode clients refuse the connection and legacy fallbacks reject the version.
    let disc = s.request("server/discover", json!({}));
    let result = disc
        .get("result")
        .unwrap_or_else(|| panic!("no discover result: {disc}"));
    assert_eq!(
        result["supportedVersions"],
        json!(["2026-07-28"]),
        "got {disc}"
    );
    assert!(result["capabilities"]["tools"].is_object(), "got {disc}");
    assert!(result["serverInfo"]["name"].is_string(), "got {disc}");

    // List results must carry resultType plus cache hints (ttlMs/cacheScope).
    let list = s.request("tools/list", json!({}));
    let lresult = list
        .get("result")
        .unwrap_or_else(|| panic!("no tools/list result: {list}"));
    assert_eq!(lresult["resultType"], json!("complete"), "got {list}");
    assert!(lresult["ttlMs"].as_u64().is_some(), "got {list}");
    let scope = lresult["cacheScope"].as_str().unwrap_or_default();
    assert!(scope == "public" || scope == "private", "got {list}");

    // Call results must carry resultType on both the success and unknown-tool paths.
    let call = s.request(
        "tools/call",
        json!({ "name": "ace_workspace_status", "arguments": { "action": "status" } }),
    );
    let cresult = call
        .get("result")
        .unwrap_or_else(|| panic!("no tools/call result: {call}"));
    assert_eq!(cresult["resultType"], json!("complete"), "got {call}");

    let bad = s.request("tools/call", json!({ "name": "nope", "arguments": {} }));
    let bresult = bad
        .get("result")
        .unwrap_or_else(|| panic!("no result: {bad}"));
    assert_eq!(bresult["resultType"], json!("complete"), "got {bad}");
    assert_eq!(bresult["isError"], json!(true), "got {bad}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_missing_required_argument_is_an_error() {
    let dir = workspace("args");
    index(&dir);
    let mut s = Server::start(&dir);

    // A misspelled argument used to yield an empty, successful-looking result.
    let (text, is_error) = s.call("ace_codebase_search", json!({ "querry": "alpha" }));
    assert!(is_error, "expected an error, got {text}");
    assert!(text.contains("ERR_MISSING_ARG"), "got {text}");
    assert!(
        text.contains("query"),
        "the message must name the missing key: {text}"
    );

    let (text, is_error) = s.call("ace_symbol_outline", json!({}));
    assert!(is_error);
    assert!(text.contains("path or symbol_ids"), "got {text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wrong_argument_types_and_unknown_enums_are_reported() {
    let dir = workspace("argtypes");
    index(&dir);
    let mut s = Server::start(&dir);

    // A numeric query passed `missing_required` and became an empty search under the old
    // `as_str().unwrap_or("")` path. It must be rejected, not answered with zero hits.
    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": 123 }));
    assert!(is_error, "expected an error, got {text}");
    assert!(text.contains("ERR_ARG_TYPE"), "got {text}");
    assert!(
        text.contains("query"),
        "the message must name the key: {text}"
    );

    let (text, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": ["1"] }));
    assert!(
        is_error,
        "a string id must not be silently dropped, got {text}"
    );
    assert!(text.contains("ERR_ARG_TYPE"), "got {text}");

    // Unknown enum values are normalised, but the caller must be told -- the same contract
    // `mode` already honours.
    for (tool, args, note) in [
        (
            "ace_find_references",
            json!({ "symbol": "alpha", "direction": "parents" }),
            "unknown direction",
        ),
        (
            "ace_codebase_search",
            json!({ "query": "alpha", "detail": "summary" }),
            "unknown detail",
        ),
        (
            "ace_workspace_status",
            json!({ "action": "refresh" }),
            "unknown action",
        ),
    ] {
        let (text, is_error) = s.call(tool, args);
        assert!(!is_error, "normalised call must succeed: {text}");
        assert!(text.contains(note), "missing {note} note: {text}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_outline_reads_exact_body_and_marks_stale_after_edit() {
    let dir = workspace("outline");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call("ace_symbol_outline", json!({ "path": "src/a.rs" }));
    assert!(!is_error, "got {text}");
    assert!(text.contains("@outline: src/a.rs"), "got {text}");
    assert!(text.contains("alpha"), "got {text}");
    assert!(text.contains("beta"), "got {text}");

    let id: i64 = text
        .lines()
        .find(|l| l.contains("alpha"))
        .and_then(|l| l.split("id:").nth(1))
        .and_then(|s| s.split(']').next())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| panic!("no symbol id in outline: {text}"));

    let (body, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": [id] }));
    assert!(!is_error, "got {body}");
    assert!(body.contains("pub fn alpha()"), "got {body}");
    assert!(
        !body.contains("STALE FALLBACK"),
        "fresh file must not be marked stale"
    );

    // Shift every byte offset; the server has not reconciled yet, so the recorded slice no
    // longer lines up. The body must come from the cache and say so.
    std::fs::write(
        dir.join("src/a.rs"),
        "// shifted\npub fn alpha() {\n    beta();\n}\n\npub fn beta() {}\n",
    )
    .unwrap();
    let (body, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": [id] }));
    assert!(!is_error, "got {body}");
    assert!(
        body.contains("STALE FALLBACK"),
        "a mismatched slice must be flagged, got {body}"
    );
    assert!(
        body.contains("pub fn alpha()"),
        "cached text still answers: {body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_empty_index_reports_index_building() {
    // A bare `.local-ace` directory is a valid project marker, so the server accepts this
    // root while having nothing to index -- which is exactly the "never built" state.
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_empty_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": "alpha" }));
    assert!(
        is_error,
        "empty index must not look like 'no matches': {text}"
    );
    assert!(text.contains("ERR_INDEX_BUILDING"), "got {text}");

    // Status stays available -- it is how the caller diagnoses this.
    let (status, is_error) = s.call("ace_workspace_status", json!({ "action": "status" }));
    assert!(!is_error, "got {status}");
    let parsed: Value = serde_json::from_str(&status).expect("status must be JSON");
    assert_eq!(parsed["total_chunks"], 0);
    assert!(parsed.get("outbox_pending").is_some(), "got {status}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_index_building_flag_blocks_search_until_cleared() {
    let dir = workspace("building");
    index(&dir);
    let mut s = Server::start(&dir);

    // Simulate a concurrent `local-ace index` by writing the flag it sets at startup.
    let db = dir.join(".local-ace").join("index.db");
    let store = ace_engine::storage::sqlite::SqliteStore::open(&db).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    store.set_meta("index_building", &now.to_string()).unwrap();
    drop(store);

    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": "alpha" }));
    assert!(is_error, "got {text}");
    assert!(text.contains("ERR_INDEX_BUILDING"), "got {text}");

    // Clearing the flag must restore normal behaviour.
    let store = ace_engine::storage::sqlite::SqliteStore::open(&db).unwrap();
    store.clear_meta("index_building").unwrap();
    drop(store);

    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": "alpha" }));
    assert!(
        !is_error,
        "search must recover once the build finishes: {text}"
    );
    assert!(text.contains("@mode:"), "got {text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_phase3_switches_come_from_config() {
    let dir = workspace("phase3");
    index(&dir);
    // On by default: `rr` source marker is present.
    let mut s = Server::start(&dir);
    let (text, _) = s.call("ace_codebase_search", json!({ "query": "beta" }));
    assert!(text.contains("rr"), "rerank must be on by default: {text}");
    drop(s);

    // Turn it off through the workspace config file, which is the only knob a user has.
    std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
    std::fs::write(
        dir.join(".local-ace/config.toml"),
        "[retrieval]\nenable_rerank = false\n",
    )
    .unwrap();
    let mut s = Server::start(&dir);
    let (text, _) = s.call("ace_codebase_search", json!({ "query": "beta" }));
    assert!(
        !text.contains("rr"),
        "enable_rerank = false must reach the ranker: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_search_find_references_and_related_files() {
    let dir = workspace("search");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": "beta" }));
    assert!(!is_error, "got {text}");
    assert!(text.contains("@mode:"), "got {text}");
    assert!(text.contains("hits:"), "got {text}");

    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "alpha", "detail": "full" }),
    );
    assert!(!is_error, "got {text}");
    assert!(
        text.contains("blocks"),
        "full detail reports merged blocks: {text}"
    );

    let (text, is_error) = s.call("ace_find_references", json!({ "symbol": "beta" }));
    assert!(!is_error, "got {text}");
    assert!(text.contains("@callers:"), "got {text}");
    assert!(
        text.contains("src/a.rs"),
        "the call site must be named: {text}"
    );

    let (text, is_error) = s.call("ace_related_files", json!({ "paths": ["src/a.rs"] }));
    assert!(!is_error, "got {text}");
    assert!(text.contains("@seeds: src/a.rs"), "got {text}");
    assert!(text.contains("@related:"), "got {text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_chinese_query_reaches_english_code() {
    // The corpus is English; only the question is Chinese. Before the glossary expansion
    // this returned nothing at all: the CJK bigrams in the query had no document to match,
    // so a Chinese developer searching an English repository got Hit@5 = 0.000.
    let dir = std::env::temp_dir().join(format!(
        "ace_mcp_zh_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(
        dir.join("src/cache.rs"),
        "pub fn write_through(key: &str, value: &str) -> String {\n    // store the value in the cache\n    format!(\"{key}={value}\")\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/geometry.rs"),
        "pub fn area(width: f64, height: f64) -> f64 {\n    width * height\n}\n",
    )
    .unwrap();
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call("ace_codebase_search", json!({ "query": "把值写进缓存" }));
    assert!(!is_error, "got {text}");
    assert!(
        text.contains("src/cache.rs"),
        "a Chinese query must reach the English implementation: {text}"
    );
    assert!(
        !text.contains("src/geometry.rs"),
        "unrelated code must not be pulled in by a translated term: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The five error codes in PRD §8 are a contract; a code that is printed but not flagged as an
/// error is only half-kept, because a client that branches on `isError` never sees it.
#[test]
fn test_documented_error_codes_are_flagged_as_errors() {
    let dir = workspace("errcodes");
    index(&dir);
    let mut s = Server::start(&dir);

    // `ERR_REGEX_INVALID`
    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "fn (", "mode": "regex" }),
    );
    assert!(is_error, "invalid regex must be an error, got {text}");
    assert!(text.contains("[ERR_REGEX_INVALID]"), "got {text}");

    // `ERR_SYMBOL_NOT_FOUND` -- and a batch where nothing resolves is the failure case.
    let (text, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": [999999] }));
    assert!(
        is_error,
        "a wholly unresolved id batch must be an error, got {text}"
    );
    assert!(text.contains("[ERR_SYMBOL_NOT_FOUND]"), "got {text}");

    // `ERR_PATH_TRAVERSAL` on both tools that take a path from the caller. Neither reads the
    // file, but answering "0 symbols" / "0 hits" hides a malformed request.
    let (text, is_error) = s.call("ace_symbol_outline", json!({ "path": "../../etc/passwd" }));
    assert!(is_error, "traversal path must be an error, got {text}");
    assert!(text.contains("[ERR_PATH_TRAVERSAL]"), "got {text}");

    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "alpha", "path_prefix": "../.." }),
    );
    assert!(is_error, "traversal prefix must be an error, got {text}");
    assert!(text.contains("[ERR_PATH_TRAVERSAL]"), "got {text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A partially resolvable id batch must still deliver the bodies it found.
#[test]
fn test_partial_symbol_id_batch_keeps_the_bodies_it_found() {
    let dir = workspace("partial");
    index(&dir);
    let mut s = Server::start(&dir);

    let (outline, _) = s.call("ace_symbol_outline", json!({ "path": "src/a.rs" }));
    let id: i64 = outline
        .lines()
        .find(|l| l.contains("alpha"))
        .and_then(|l| l.split("id:").nth(1))
        .and_then(|s| s.split(']').next())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| panic!("no symbol id in outline: {outline}"));

    let (text, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": [id, 999999] }));
    assert!(!is_error, "one hit is not a failed call, got {text}");
    assert!(
        text.contains("pub fn alpha()"),
        "the found body must survive: {text}"
    );
    assert!(
        text.contains("[ERR_SYMBOL_NOT_FOUND] id:999999"),
        "got {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_status_reports_watcher_health() {
    let dir = workspace("watcher_health");
    index(&dir);
    let mut s = Server::start(&dir);
    let (text, is_error) = s.call("ace_workspace_status", json!({ "action": "status" }));
    assert!(!is_error, "got {text}");
    let parsed: Value = serde_json::from_str(&text).expect("status must be JSON");
    assert_eq!(
        parsed["watcher_healthy"],
        json!(true),
        "a working session must expose watcher health: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pipeline treats any unknown `mode` as hybrid. Echoing the caller's string back claimed a
/// mode that does not exist while the search actually ran hybrid.
#[test]
fn test_unknown_search_mode_is_reported_and_falls_back() {
    let dir = workspace("mode");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "alpha", "mode": "semantic" }),
    );
    assert!(
        !is_error,
        "an unknown mode is a fallback, not a failure: {text}"
    );
    assert!(
        text.contains("unknown mode \"semantic\" ignored"),
        "got {text}"
    );
    assert!(
        text.contains("@mode: hybrid"),
        "the effective mode must be reported: {text}"
    );

    // The valid modes keep their own label.
    for mode in ["hybrid", "lexical"] {
        let (text, _) = s.call(
            "ace_codebase_search",
            json!({ "query": "alpha", "mode": mode }),
        );
        assert!(text.contains(&format!("@mode: {}", mode)), "got {text}");
        assert!(!text.contains("unknown mode"), "got {text}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The cache key used the *normalised* `detail` ("peek"), so the reply produced for an
/// unknown `detail` value -- which carries a `@note:` about the fallback -- was filed
/// under the `peek` slot and replayed for callers who asked for peek outright, warning
/// them about an argument they never sent. Same rule the mode half already follows.
#[test]
fn test_an_unknown_detail_note_is_not_replayed_for_a_peek_caller() {
    let dir = workspace("detail_cache_key");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "alpha", "detail": "summary" }),
    );
    assert!(
        !is_error,
        "an unknown detail is a fallback, not a failure: {text}"
    );
    assert!(
        text.contains("unknown detail \"summary\" ignored"),
        "got {text}"
    );

    // The same query as a plain peek (the fallback value) must not inherit the warning.
    let (text, _) = s.call("ace_codebase_search", json!({ "query": "alpha" }));
    assert!(
        !text.contains("unknown detail"),
        "the peek reply replayed the unknown-detail note: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `mode=vector` runs *only* the semantic channel, so with no vectors in the index it returns
/// nothing -- and an empty reply is indistinguishable from "the query matched nothing". The
/// default configuration has no embedding provider, so this is the common case, not an edge one.
#[test]
fn test_vector_mode_without_vectors_says_why_the_reply_is_empty() {
    let dir = workspace("vector_note");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call(
        "ace_codebase_search",
        json!({ "query": "alpha", "mode": "vector" }),
    );
    assert!(
        !is_error,
        "an empty vector search is not a failed call: {text}"
    );
    assert!(
        text.contains("mode=vector found no vectors"),
        "an empty reply must explain itself: {text}"
    );
    assert!(text.contains("@mode: vector"), "got {text}");

    // The note is about the missing vectors, not about the query: hybrid still finds it.
    let (text, _) = s.call("ace_codebase_search", json!({ "query": "alpha" }));
    assert!(!text.contains("found no vectors"), "got {text}");

    let _ = std::fs::remove_dir_all(&dir);
}

fn path_to_file_uri(p: &Path) -> String {
    let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let raw = canon.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("//?/").unwrap_or(&raw);
    if stripped.starts_with('/') {
        format!("file://{}", stripped)
    } else {
        format!("file:///{}", stripped)
    }
}

#[test]
fn test_roots_list_and_hot_switch_workspace() {
    let ws_a = workspace("roots_a");
    std::fs::write(ws_a.join("src/a.rs"), "pub fn unique_alpha_from_a() {}\n").unwrap();
    let ws_b = workspace("roots_b");
    std::fs::write(ws_b.join("src/a.rs"), "pub fn unique_omega_from_b() {}\n").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("server binary must start without --root");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut s = Server {
        child,
        stdin,
        stdout,
    };

    let init = s.request(
        "initialize",
        json!({ "capabilities": { "roots": { "listChanged": true } } }),
    );
    assert!(init.get("result").is_some(), "initialize failed: {init}");

    // Notify initialized -> server requests `roots/list`.
    s.send_raw(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
    let roots_req = s.read_response();
    assert_eq!(
        roots_req["method"], "roots/list",
        "expected roots/list, got {roots_req}"
    );
    let req_id = roots_req["id"].clone();
    s.send_raw(
        &json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "roots": [{ "uri": path_to_file_uri(&ws_a), "name": "ws_a" }] }
        })
        .to_string(),
    );

    let (text_a, is_err_a) = s.call(
        "ace_codebase_search",
        json!({ "query": "unique_alpha_from_a" }),
    );
    assert!(!is_err_a, "search in ws_a failed: {text_a}");
    assert!(
        text_a.contains("unique_alpha_from_a"),
        "expected ws_a symbol, got {text_a}"
    );

    // Hot-switch workspace via notifications/roots/list_changed.
    s.send_raw(
        &json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }).to_string(),
    );
    let roots_req2 = s.read_response();
    assert_eq!(
        roots_req2["method"], "roots/list",
        "expected second roots/list, got {roots_req2}"
    );
    let req_id2 = roots_req2["id"].clone();
    s.send_raw(
        &json!({
            "jsonrpc": "2.0",
            "id": req_id2,
            "result": { "roots": [{ "uri": path_to_file_uri(&ws_b), "name": "ws_b" }] }
        })
        .to_string(),
    );

    let (text_b, is_err_b) = s.call(
        "ace_codebase_search",
        json!({ "query": "unique_omega_from_b" }),
    );
    assert!(!is_err_b, "search in ws_b failed: {text_b}");
    assert!(
        text_b.contains("unique_omega_from_b"),
        "expected ws_b symbol after hot-switch, got {text_b}"
    );

    drop(s);
    let _ = std::fs::remove_dir_all(&ws_a);
    let _ = std::fs::remove_dir_all(&ws_b);
}

#[test]
fn test_sync_now_immediately_visible_on_readonly_connection() {
    let dir = workspace("rw_split");
    index(&dir);
    let mut s = Server::start(&dir);

    // Write a brand-new file after server startup.
    std::fs::write(
        dir.join("src/fresh.rs"),
        "pub fn newly_synced_wal_symbol() -> u32 { 42 }\n",
    )
    .unwrap();

    // Trigger write-connection reconciliation via sync_now.
    let (status_text, status_err) = s.call("ace_workspace_status", json!({ "action": "sync_now" }));
    assert!(!status_err, "sync_now failed: {status_text}");

    // Subsequent query runs on the separate read-only connection and must see the WAL commit immediately.
    let (search_text, search_err) = s.call(
        "ace_codebase_search",
        json!({ "query": "newly_synced_wal_symbol", "mode": "lexical" }),
    );
    assert!(!search_err, "search after sync_now failed: {search_text}");
    assert!(
        search_text.contains("newly_synced_wal_symbol"),
        "readonly connection should see newly synced symbol, got {search_text}"
    );

    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The reply cache keys on the index revision, so a reconcile that changes the corpus must
/// drop it. Without that, the first answer an agent gets would be replayed for the rest of
/// the session -- including after it edited the file it was asking about.
#[test]
fn test_cached_reply_is_dropped_when_the_file_changes() {
    let dir = workspace("cache_stale");
    index(&dir);
    let mut s = Server::start(&dir);

    // `full` rather than the default `peek`: peek prints only the first line of a chunk, so
    // a rewritten body would look identical and the test would pass for the wrong reason.
    let args = json!({ "query": "alpha", "mode": "lexical", "detail": "full" });
    let (before, err) = s.call("ace_codebase_search", args.clone());
    assert!(!err, "first search failed: {before}");
    assert!(before.contains("beta();"), "got {before}");
    assert!(!before.contains("revision_marker_v2"), "got {before}");

    // Rewrite the body so the answer would visibly change, then reconcile.
    std::fs::write(
        dir.join("src/a.rs"),
        "pub fn alpha() {\n    revision_marker_v2();\n}\n\npub fn beta() {}\n",
    )
    .unwrap();
    let (status_text, status_err) = s.call("ace_workspace_status", json!({ "action": "sync_now" }));
    assert!(!status_err, "sync_now failed: {status_text}");

    let (after, err) = s.call("ace_codebase_search", args);
    assert!(!err, "second search failed: {after}");
    assert!(
        after.contains("revision_marker_v2"),
        "a stale cached reply was replayed after the file changed: {after}"
    );
    assert_ne!(
        before, after,
        "the reply must reflect the new index revision"
    );

    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `symbol_ids: ["12"]` -- strings instead of integers -- resolved nothing and returned
/// `("", true)`: `isError` set with an empty body. The convention is that a failed reply
/// starts with `[ERR_...]`, and an empty string tells the caller nothing at all.
#[test]
fn test_string_symbol_ids_produce_an_explained_error() {
    let dir = workspace("string_ids");
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": ["12"] }));
    assert!(
        is_error,
        "a malformed symbol_ids must be reported as an error"
    );
    assert!(
        text.starts_with("[ERR_"),
        "the reply must start with an error code, got {text:?}"
    );

    let (text, is_error) = s.call("ace_symbol_outline", json!({ "symbol_ids": [] }));
    assert!(is_error, "an empty symbol_ids must be reported as an error");
    assert!(text.starts_with("[ERR_"), "got {text:?}");
}

/// A depth-2 walk must only continue through callers whose edge actually resolved. The old
/// loop pushed every level-1 caller onto the frontier, including sites that merely *named*
/// the target without resolving to it -- so an unrelated symbol's real callers showed up as
/// depth-2 callers of the original symbol, at full confidence.
#[test]
fn test_unresolved_name_matches_do_not_extend_the_two_hop_walk() {
    let dir = workspace("hop");
    // `leaf` is private, so the globally-unique-public-name level cannot bind it from another
    // file; `mid` still reaches it through the same-file level. That asymmetry is what leaves
    // `other`'s call site unresolved while a real caller exists.
    std::fs::write(
        dir.join("src/a.rs"),
        "fn leaf() {}\n\npub fn mid() {\n    leaf();\n}\n",
    )
    .unwrap();
    // `other` mentions `leaf` through an unknown receiver, so the edge cannot resolve.
    std::fs::write(
        dir.join("src/c.rs"),
        "pub fn other() {\n    unknown_receiver.leaf();\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/b.rs"), "pub fn top() {\n    other();\n}\n").unwrap();
    index(&dir);
    let mut s = Server::start(&dir);

    let (text, is_error) = s.call(
        "ace_find_references",
        json!({ "symbol": "leaf", "direction": "callers", "depth": 2 }),
    );
    assert!(!is_error, "got {text}");

    assert!(
        text.contains("mid"),
        "the real caller must still be reported: {text}"
    );
    assert!(
        !text.contains("(depth 2)"),
        "nothing should be reachable two hops from an unresolved name match: {text}"
    );
}

/// `initialize` advertised a hardcoded `"0.2.2"` after the crate was bumped to 0.2.3, so
/// every client recorded a version the binary is not. The field must track the package.
#[test]
fn test_initialize_reports_the_crate_version() {
    let dir = workspace("version");
    let mut s = Server::start(&dir);
    let init = s.request("initialize", json!({}));
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION"),
        "serverInfo.version must match the crate version: {init}"
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// MCP only allows a server to issue `roots/list` to a client that declared the `roots`
/// capability. A `list_changed` notification from a client that never declared it used to
/// make the server emit a `roots/list` request anyway, desynchronising the request/response
/// stream for that client.
#[test]
fn test_roots_list_changed_without_the_roots_capability_is_ignored() {
    let dir = workspace("roots_ignored");
    let mut s = Server::start(&dir);

    s.send_raw(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
    s.send_raw(
        &json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }).to_string(),
    );
    s.send_raw(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string());

    let resp = s.read_response();
    assert_eq!(
        resp["id"], 2,
        "the server must answer tools/list instead of sending roots/list to a client \
         without the roots capability, got {resp}"
    );
    assert!(
        resp.get("result").is_some(),
        "tools/list must succeed after ignoring list_changed: {resp}"
    );

    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
