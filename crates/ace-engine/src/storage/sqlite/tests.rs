use super::*;

fn temp_store(name: &str) -> (SqliteStore, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ace_sqlite_{}_{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = SqliteStore::open(&dir.join("index.db")).unwrap();
    (store, dir)
}

/// PRD §7.3: each edge kind carries its own weight into the coupling graph.
///
/// Before this, every writer stored `'calls'`, so the weights were unreachable and a
/// subclass counted exactly as much as a call site. The assertion compares two kinds at
/// equal confidence, so it fails if the CASE collapses back to a plain sum.
#[test]
fn test_file_graph_weights_edges_by_kind() {
    let (store, dir) = temp_store("edge_weights");
    let conn = store.conn();
    for (id, path) in [(1, "a.rs"), (2, "b.rs")] {
        conn.execute(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
             VALUES (?1, ?2, 'rust', 1, 0, X'00', 'ready', 0)",
            params![id, path],
        )
        .unwrap();
    }
    let insert = |kind: &str, confidence: f64| {
        conn.execute(
            "INSERT INTO edges(src_file_id, dst_file_id, dst_name_hint, edge_kind, call_line, confidence, source)
             VALUES (1, 2, 'x', ?1, 1, ?2, 'ast')",
            params![kind, confidence],
        )
        .unwrap();
    };
    insert("extends", 0.5);
    let weighted = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .expect("edge must appear in the graph");
    assert!(
        (weighted - 0.7).abs() < 1e-9,
        "extends at 0.5 confidence must weigh 0.7, got {weighted}"
    );

    // Same confidence, different kind: the weight has to move.
    conn.execute("DELETE FROM edges", []).unwrap();
    insert("references", 0.5);
    let weighted = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .unwrap();
    assert!(
        (weighted - 0.3).abs() < 1e-9,
        "references at 0.5 confidence must weigh 0.3, got {weighted}"
    );

    // The todo gate verbatim: `extends` at 0.9 confidence vs `calls` at 0.5 -- the
    // former must weigh 1.26, the latter 0.5, i.e. the kind multiplier is 1.4 vs 1.0.
    conn.execute("DELETE FROM edges", []).unwrap();
    insert("extends", 0.9);
    let extends_w = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .unwrap();
    conn.execute("DELETE FROM edges", []).unwrap();
    insert("calls", 0.5);
    let calls_w = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .unwrap();
    assert!(
        (extends_w - 1.26).abs() < 1e-9,
        "extends@0.9 -> 1.26, got {extends_w}"
    );
    assert!(
        (calls_w - 0.5).abs() < 1e-9,
        "calls@0.5 -> 0.5, got {calls_w}"
    );

    // The two kinds that only file-level writers emit: `sync_import_edges` stores them at
    // confidence 1.0, so their PRD weights must surface unchanged -- 0.7 and 1.2, never
    // the 1.0 fall-through of an unlisted kind.
    conn.execute("DELETE FROM edges", []).unwrap();
    insert("imports", 1.0);
    let imports_w = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .unwrap();
    conn.execute("DELETE FROM edges", []).unwrap();
    insert("reexports", 1.0);
    let reexports_w = store
        .load_weighted_file_graph()
        .unwrap()
        .into_iter()
        .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
        .map(|(_, _, w)| w)
        .unwrap();
    assert!(
        (imports_w - 0.7).abs() < 1e-9,
        "imports@1.0 -> 0.7, got {imports_w}"
    );
    assert!(
        (reexports_w - 1.2).abs() < 1e-9,
        "reexports@1.0 -> 1.2, got {reexports_w}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// PRD §7.3: co-change weight enters the graph normalised, then scaled by 0.35.
///
/// The stored weight is a decayed commit count, so 30 recent co-commits used to push an
/// edge of 10.5 into a graph whose structural edges sit near 1.0 -- git history owned the
/// whole walk. Normalisation has to bound the contribution without flattening a cold
/// repository (a global maximum would leave a single-pair history at zero forever).
#[test]
fn test_cochange_weight_is_normalised_before_the_coefficient() {
    let (store, dir) = temp_store("cochange_norm");
    let conn = store.conn();
    let insert_pair = |a: &str, b: &str, w: f64| {
        conn.execute(
            "INSERT INTO git_cochange(file_a, file_b, cochange_count, weight) VALUES (?1, ?2, 30, ?3)",
            params![a, b, w],
        )
        .unwrap();
    };
    // A cold repository: one pair, 30 recent co-changes. Normalised to 1.0, so the
    // contribution is exactly the coefficient -- the loudest git history can ever be.
    insert_pair("a.rs", "b.rs", 30.0);
    let graph = store.load_weighted_file_graph().unwrap();
    let get = |s: &str, d: &str| {
        graph
            .iter()
            .find(|(x, y, _)| x == s && y == d)
            .map(|(_, _, w)| *w)
            .unwrap()
    };
    assert!(
        (get("a.rs", "b.rs") - 0.35).abs() < 1e-9,
        "a lone pair must contribute exactly 0.35, got {}",
        get("a.rs", "b.rs")
    );

    // A busier history: a also moved with c. Shares of the same 0.35 budget, in
    // proportion, and never above it.
    insert_pair("a.rs", "c.rs", 3.0);
    let graph = store.load_weighted_file_graph().unwrap();
    let get = |s: &str, d: &str| {
        graph
            .iter()
            .find(|(x, y, _)| x == s && y == d)
            .map(|(_, _, w)| *w)
            .unwrap()
    };
    // mass(a) = 33 is the larger endpoint total for both pairs.
    assert!((get("a.rs", "b.rs") - 0.35 * 30.0 / 33.0).abs() < 1e-9);
    assert!((get("a.rs", "c.rs") - 0.35 * 3.0 / 33.0).abs() < 1e-9);
    assert!(
        get("a.rs", "b.rs") <= 0.35 + 1e-9,
        "30 co-changes must not outweigh the 0.35 coefficient"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `ace_find_references` reports call sites; a subclass is not a caller.
///
/// The filter is what keeps the rendered output identical now that the graph also stores
/// subtype edges. Without it the tool would list `class Dog` under "callers" of `Animal`.
#[test]
fn test_find_callers_reports_call_sites_only() {
    let (store, dir) = temp_store("callers_only");
    let conn = store.conn();
    conn.execute(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
         VALUES (1, 'a.rs', 'rust', 1, 0, X'00', 'ready', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
         VALUES (10, 1, 'Dog', 'Dog', 'class', 'class Dog', 'public', 1, 2, 0, 10)",
        [],
    )
    .unwrap();
    for kind in ["calls", "extends"] {
        conn.execute(
            "INSERT INTO edges(src_file_id, src_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
             VALUES (1, 10, 'Animal', NULL, 0, ?1, 3, 0.9, 'ast')",
            params![kind],
        )
        .unwrap();
    }
    let callers = store.find_callers("Animal", None).unwrap();
    assert_eq!(callers.len(), 1, "only the call site is a caller");
    assert_eq!(callers[0].edge_kind, "calls");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Same-file call sites at equal confidence must come out in source order: the query
/// ordered only by confidence and file path, so the row order decided how
/// `ace_find_references` listed callers and which rows survived the LIMIT.
#[test]
fn test_find_callers_orders_same_file_ties_by_call_line() {
    let (store, dir) = temp_store("callers_order");
    let conn = store.conn();
    conn.execute(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
         VALUES (1, 'a.rs', 'rust', 1, 0, X'00', 'ready', 0)",
        [],
    )
    .unwrap();
    for line in [50u32, 10] {
        conn.execute(
            "INSERT INTO edges(src_file_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
             VALUES (1, 'beta', NULL, 0, 'calls', ?1, 0.9, 'ast')",
            params![line],
        )
        .unwrap();
    }
    let lines: Vec<u32> = store
        .find_callers("beta", None)
        .unwrap()
        .into_iter()
        .map(|e| e.call_line)
        .collect();
    assert_eq!(lines, vec![10, 50]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Two callees on the same call line at equal confidence must be ordered
/// deterministically by name; otherwise the reply order follows insert order.
#[test]
fn test_find_callees_orders_same_line_ties_by_callee_name() {
    let (store, dir) = temp_store("callees_order");
    let conn = store.conn();
    conn.execute_batch(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
           VALUES (1, 'a.rs', 'rust', 1, 0, X'00', 'ready', 0);
         INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
           VALUES (10, 1, 'caller', 'caller', 'function', 'fn caller()', 'public', 1, 5, 0, 10);",
    )
    .unwrap();
    for hint in ["zeta", "alpha"] {
        conn.execute(
            "INSERT INTO edges(src_file_id, src_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
             VALUES (1, 10, ?1, NULL, 0, 'calls', 5, 0.9, 'ast')",
            params![hint],
        )
        .unwrap();
    }
    let hints: Vec<String> = store
        .find_callees("caller", None)
        .unwrap()
        .into_iter()
        .map(|e| e.dst_symbol_name)
        .collect();
    assert_eq!(hints, vec!["alpha", "zeta"]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Two symbols on the same line must be ordered by byte offset, not by whatever row
/// order SQLite returned: `ace_symbol_outline` renders siblings in query order.
#[test]
fn test_get_symbols_by_path_orders_same_line_symbols_by_start_byte() {
    let (store, dir) = temp_store("outline_order");
    let conn = store.conn();
    conn.execute(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
         VALUES (1, 'a.rs', 'rust', 1, 0, X'00', 'ready', 0)",
        [],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
           VALUES (10, 1, 'second', 'second', 'function', 'fn second()', 'public', 3, 3, 40, 52),
                  (11, 1, 'first', 'first', 'function', 'fn first()', 'public', 3, 3, 10, 20);",
    )
    .unwrap();
    let names: Vec<String> = store
        .get_symbols_by_path("a.rs")
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["first", "second"]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The `sym` channel's recall source: name variants must all resolve (query as typed,
/// lowercase, underscore form) and `path_prefix` must filter, because the channel runs
/// on the hybrid hot path where a caller may scope the search to one directory.
#[test]
fn test_symbol_search_matches_name_variants_and_respects_path_prefix() {
    let (store, dir) = temp_store("symbol_search");
    let conn = store.conn();
    conn.execute_batch(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
           VALUES (1, 'src/graph.rs', 'rust', 1, 0, X'01', 'ready', 0),
                  (2, 'src/store.rs', 'rust', 1, 0, X'02', 'ready', 0);
         INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
           VALUES (10, 1, 'personalized_pagerank', 'personalized_pagerank', 'function', 'fn', 'public', 1, 2, 0, 10),
                  (11, 2, 'save', 'Store::save', 'function', 'fn', 'public', 1, 2, 0, 10);
         INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
           VALUES (20, 1, 10, 'src/graph.rs', 'personalized_pagerank', X'03', 1, 2, 4, 'fn personalized_pagerank() {}', 'fn personalized pagerank'),
                  (21, 2, 11, 'src/store.rs', 'save', X'04', 1, 2, 4, 'fn save() {}', 'fn save');",
    )
    .unwrap();

    // `personalized pagerank` (q_lower) resolves nothing on its own -- the underscore
    // form is what names the symbol.
    let hits = store
        .symbol_search(
            "personalized pagerank",
            "personalized pagerank",
            "personalized_pagerank",
            None,
            10,
        )
        .unwrap();
    assert_eq!(hits.len(), 1, "the underscore form must name the symbol");
    assert_eq!(hits[0].rel_path, "src/graph.rs");

    let scoped = store
        .symbol_search("save", "save", "save", Some("src/store.rs"), 10)
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].symbol_name, "save");

    let excluded = store
        .symbol_search("save", "save", "save", Some("src/graph.rs"), 10)
        .unwrap();
    assert!(
        excluded.is_empty(),
        "a path_prefix that matches no definition must return nothing"
    );

    let none = store.symbol_search("", "", "", None, 10).unwrap();
    assert!(none.is_empty(), "an empty query must not scan");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The 1-Hop channel's store half: both edge directions are one hop, each row
/// names the seed it hangs off (so the caller decays by its own parent), and
/// the edge confidence survives for that decay.
#[test]
fn test_neighbor_chunks_returns_both_directions_with_confidence_and_seed() {
    let (store, dir) = temp_store("neighbor_chunks");
    let conn = store.conn();
    conn.execute_batch(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
           VALUES (1, 'src/a.rs', 'rust', 1, 0, X'01', 'ready', 0);
         INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
           VALUES (100, 1, 'a', 'a', 'function', 'fn a()', 'public', 1, 2, 0, 10),
                  (101, 1, 'b', 'b', 'function', 'fn b()', 'public', 3, 4, 11, 20),
                  (102, 1, 'c', 'c', 'function', 'fn c()', 'public', 5, 6, 21, 30);
         INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
           VALUES (10, 1, 100, 'src/a.rs', 'a', X'02', 1, 2, 4, 'fn a() {}', 'fn a'),
                  (11, 1, 101, 'src/a.rs', 'b', X'03', 3, 4, 4, 'fn b() {}', 'fn b'),
                  (12, 1, 102, 'src/a.rs', 'c', X'04', 5, 6, 4, 'fn c() {}', 'fn c');
         INSERT INTO edges(src_file_id, src_symbol_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source) VALUES
           (1, 100, 101, 'b', NULL, 0, 'calls', 1, 0.9, 'ast'),
           (1, 102, 100, 'a', NULL, 0, 'calls', 5, 0.8, 'ast');",
    )
    .unwrap();

    let rows = store.neighbor_chunks(&[100], 10).unwrap();
    assert_eq!(rows.len(), 2, "a callee and a caller are both one hop");
    // Confidence desc: the callee (0.9) before the caller (0.8).
    assert_eq!(rows[0].0.symbol_name, "b");
    assert!((rows[0].1 - 0.9).abs() < 1e-12);
    assert_eq!(rows[0].2, 100, "the row must name the seed it connects to");
    assert_eq!(rows[1].0.symbol_name, "c");
    assert!((rows[1].1 - 0.8).abs() < 1e-12);
    assert_eq!(rows[1].2, 100);

    assert!(store.neighbor_chunks(&[], 10).unwrap().is_empty());
    assert!(store.neighbor_chunks(&[999], 10).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// `./src/main.rs` and `/src/main.rs` were compared verbatim against `rel_path`, which
/// carries neither prefix, so both silently matched nothing.
#[test]
fn test_path_prefix_tolerates_the_forms_a_caller_actually_passes() {
    assert_eq!(path_prefix_filters("./src/main.rs").0, "src/main.rs");
    assert_eq!(path_prefix_filters("/src").0, "src");
    assert_eq!(path_prefix_filters("src/").0, "src");
    assert_eq!(path_prefix_filters("./src/").0, "src");
    assert_eq!(path_prefix_filters(".\\src").0, "src");
    // A bare root means the whole repository, which is what the LIKE fallback does.
    assert_eq!(path_prefix_filters("/"), ("".to_string(), "%".to_string()));
    // `.` and `.\` are the same request as `./`: the current directory, i.e. the whole repo.
    // Leaving them as the literal prefix `.` matched nothing.
    assert_eq!(path_prefix_filters("."), ("".to_string(), "%".to_string()));
    assert_eq!(
        path_prefix_filters(".\\"),
        ("".to_string(), "%".to_string())
    );
}

#[test]
fn test_dot_slash_prefix_still_finds_the_chunk() {
    let (mut store, dir) = temp_store("dot_slash");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
    let mut cfg = ace_core::config::AceConfig::default();
    cfg.embedding.provider = "openai_compat".to_string();
    crate::sync::reconcile::reconcile_workspace(&mut store, &dir, &cfg).unwrap();

    for prefix in ["src/a.rs", "./src/a.rs", "/src/a.rs"] {
        assert!(
            !store
                .regex_search("alpha", Some(prefix), 10)
                .unwrap()
                .is_empty(),
            "path_prefix {prefix:?} must find the file"
        );
    }

    // A bare `.` is the same request as `./` ("the whole repo"). `./` normalized to empty and
    // matched everything, but `.` was left as the literal prefix `./`, which no `rel_path`
    // starts with -- so the most natural spelling of "search everything" returned nothing.
    for prefix in [".", "./", ".\\"] {
        assert!(
            !store
                .regex_search("alpha", Some(prefix), 10)
                .unwrap()
                .is_empty(),
            "path_prefix {prefix:?} (whole repo) must find the file"
        );
    }

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Repeated paths must not consume the result budget.
///
/// `ace_find_references` builds its path list by pushing `src_file_path` once per emitted
/// caller edge, so a symbol called forty times from one file passes that path forty times.
/// The lookup used to run its per-path query for every occurrence and stop at `limit`, which
/// meant the same file's two commits were listed again and again while the other files in the
/// list were never reached -- the reply showed duplicate history and hid the rest.
#[test]
fn test_repeated_paths_do_not_crowd_out_other_files_git_decisions() {
    let (store, dir) = temp_store("git_decisions_dedup");

    let insert = |hash: &str, time: i64, path: &str| {
        store
            .conn()
            .execute(
                "INSERT INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
                 VALUES (?1, ?2, 'commit', ?3, '')",
                rusqlite::params![hash, time, format!("subject {hash}")],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO git_decision_files(commit_hash, rel_path) VALUES (?1, ?2)",
                rusqlite::params![hash, path],
            )
            .unwrap();
    };
    // `src/a.rs` has two decisions, `src/b.rs` three: with duplicates in the input the two
    // a.rs rows were re-listed until the limit was hit, and b.rs never appeared.
    insert("a1", 100, "src/a.rs");
    insert("a2", 200, "src/a.rs");
    insert("b1", 300, "src/b.rs");
    insert("b2", 400, "src/b.rs");
    insert("b3", 500, "src/b.rs");

    let paths: Vec<String> = ["src/a.rs", "src/a.rs", "src/a.rs", "src/b.rs"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let decisions = store.get_git_decisions_for_files(&paths, 5).unwrap();

    let mut pairs: Vec<(String, String)> = decisions
        .iter()
        .map(|d| (d.commit_hash.clone(), d.rel_path.clone()))
        .collect();
    let distinct = pairs.len();
    pairs.sort();
    pairs.dedup();
    assert_eq!(
        pairs.len(),
        distinct,
        "the same commit/file pair must not be listed twice, got {decisions:?}"
    );
    assert!(
        pairs.iter().any(|(_, p)| p == "src/b.rs"),
        "a file that appears once must still contribute its history, got {decisions:?}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Both loops push before comparing `out.len() >= limit`, so `limit == 0` yielded one
/// record instead of none. Reachable via `retrieval.default_top_k = 0`.
#[test]
fn test_a_limit_of_zero_returns_no_rows() {
    let (store, dir) = temp_store("limit_zero");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
    let mut cfg = ace_core::config::AceConfig::default();
    cfg.embedding.provider = "openai_compat".to_string();
    let mut store = store;
    crate::sync::reconcile::reconcile_workspace(&mut store, &dir, &cfg).unwrap();

    assert!(
        !store.regex_search("alpha", None, 10).unwrap().is_empty(),
        "fixture must match something"
    );
    assert!(
        store.regex_search("alpha", None, 0).unwrap().is_empty(),
        "limit 0 must return nothing, not the first match"
    );

    store
        .conn()
        .execute(
            "INSERT INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
             VALUES ('h', 1, 'commit', 's', '')",
            [],
        )
        .unwrap();
    store
        .conn()
        .execute(
            "INSERT INTO git_decision_files(commit_hash, rel_path) VALUES ('h', 'src/a.rs')",
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .get_git_decisions_for_files(&["src/a.rs".to_string()], 0)
            .unwrap()
            .len(),
        0,
        "limit 0 must return no git decisions"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `open_readonly` skipped the version check entirely, so `doctor` -- which opens read-only
/// -- would report a healthy all-zero status for a database it could not actually read,
/// because `compute_stats` swallows missing-column errors with `unwrap_or(0)`.
#[test]
fn test_readonly_open_refuses_a_database_from_another_schema_generation() {
    let (store, dir) = temp_store("readonly_schema");
    let path = dir.join("index.db");
    store.set_meta("schema_version", "1").unwrap();
    drop(store);

    let Err(err) = SqliteStore::open_readonly(&path) else {
        panic!("a v1 index must not open silently under a v2 build");
    };
    let msg = err.to_string();
    assert!(msg.contains("older than required"), "got {msg}");
    assert!(
        msg.contains("index --force"),
        "the error must name the fix: {msg}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The memo was keyed on `files` and `edges` alone, so a write that only touched
/// `embedding_cache` -- which is exactly what draining the outbox does -- left
/// `ace_workspace_status` reporting the previous count indefinitely.
#[test]
fn test_stats_notice_a_cache_write_that_touches_no_file_or_edge() {
    let (mut store, dir) = temp_store("stats_fingerprint");

    let before = store.stats("/ws", "local", 0).unwrap();
    assert_eq!(before.cached_embeddings, 0);
    assert_eq!(before.outbox_pending, 0);

    store
        .insert_embeddings_batch("m", &[(vec![1u8, 2, 3], vec![0.5, 0.5])])
        .unwrap();

    let after = store.stats("/ws", "local", 0).unwrap();
    assert_eq!(
        after.cached_embeddings, 1,
        "a write to embedding_cache must invalidate the memo"
    );
    assert_eq!(
        after.total_files, before.total_files,
        "this write genuinely does not change the file count"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PRD §4.1 pins six pragmas. Two of them were missing -- `temp_store = MEMORY` and
/// `cache_size = -16000` -- and nobody noticed because a missing pragma does not fail,
/// it just quietly does the slow thing. With `temp_store` left at its FILE default, every
/// resolution pass wrote its temp table (`_edge_match`, `_edge_scope`, `_l5_pick`) to disk
/// and read it back: cold start was 50% slower on both synthetic scales.
#[test]
fn test_pragma_baseline_matches_the_storage_contract() {
    let (store, dir) = temp_store("pragmas");
    let pragma = |sql: &str| -> String {
        store
            .conn()
            .query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| format!("{:?}", v))
            .unwrap_or_else(|e| format!("error: {}", e))
    };
    assert_eq!(pragma("PRAGMA journal_mode"), "Text(\"wal\")");
    assert_eq!(pragma("PRAGMA synchronous"), "Integer(1)", "NORMAL");
    assert_eq!(pragma("PRAGMA foreign_keys"), "Integer(1)");
    assert_eq!(pragma("PRAGMA temp_store"), "Integer(2)", "MEMORY");
    assert_eq!(pragma("PRAGMA cache_size"), "Integer(-16000)");
    assert_eq!(pragma("PRAGMA busy_timeout"), "Integer(5000)");

    // The read-only connection has to set its own copy: pragmas are per-connection.
    drop(store);
    // The pool's readers cap their cache below the single-connection default so a
    // 2-4 connection pool does not multiply the RSS budget (PRD §1).
    let small = SqliteStore::open_readonly_with_cache(&dir.join("index.db"), 2000).unwrap();
    assert_eq!(
        small
            .conn()
            .query_row("PRAGMA cache_size", [], |r| r
                .get::<_, rusqlite::types::Value>(0))
            .map(|v| format!("{:?}", v))
            .unwrap_or_default(),
        "Integer(-2000)"
    );
    drop(small);
    let reader = SqliteStore::open_readonly(&dir.join("index.db")).unwrap();
    let ro = |sql: &str| -> String {
        reader
            .conn()
            .query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| format!("{:?}", v))
            .unwrap_or_else(|e| format!("error: {}", e))
    };
    assert_eq!(ro("PRAGMA query_only"), "Integer(1)");
    assert_eq!(ro("PRAGMA temp_store"), "Integer(2)");
    assert_eq!(ro("PRAGMA cache_size"), "Integer(-16000)");
    let _ = std::fs::remove_dir_all(dir);
}

/// Every foreign key that points *at* a table needs an index on the referencing column.
///
/// SQLite enforces `ON DELETE CASCADE` / `SET NULL` by looking up the child rows, and
/// without an index that lookup is a full table scan of the child table. Deleting one
/// symbol scanned all 70k `chunks` rows (for `primary_symbol_id ... SET NULL`) and all
/// 32k `symbols` rows (for `parent_symbol_id ... CASCADE`), which made a single-file
/// reconcile take 1.9 s -- 99% of it inside one `DELETE FROM files`.
#[test]
fn test_foreign_key_targets_are_indexed() {
    let (store, dir) = temp_store("fkidx");
    let mut stmt = store
        .conn()
        .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
        .unwrap();
    let indexes: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .flatten()
        .collect();
    for required in [
        "idx_chunks_primary_symbol",
        "idx_symbols_parent",
        // Pre-existing ones, listed so a schema edit cannot quietly drop them either.
        "idx_chunks_file",
        "idx_symbols_file",
        "idx_edges_src_sym",
        "idx_edges_dst_sym",
        "idx_edges_src_file",
        "idx_edges_dst_file",
    ] {
        assert!(
            indexes.iter().any(|i| i == required),
            "missing index {} -- a cascade on that column will scan the whole table",
            required
        );
    }
    drop(stmt);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_embedding_dimension_locks_and_rejects_mismatch() {
    let (mut store, dir) = temp_store("embed_dim_lock");
    let model = "text-embedding-3-small";

    assert_eq!(store.locked_embedding_dim(model).unwrap(), None);
    let n = store
        .insert_embeddings_batch(model, &[(vec![1, 2, 3], vec![1.0, 0.0, 0.0, 0.0])])
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(store.locked_embedding_dim(model).unwrap(), Some(4));
    assert_eq!(
        store.get_meta("embedding_dim").unwrap().as_deref(),
        Some("4")
    );

    // A mismatched vector dimension for the same model must be rejected.
    let err = store
        .insert_embeddings_batch(model, &[(vec![4, 5, 6], vec![1.0, 0.0])])
        .unwrap_err();
    assert!(
        err.to_string().contains("dimension mismatch"),
        "got {}",
        err
    );

    // Non-finite values must also be rejected.
    let err_nan = store
        .insert_embeddings_batch(model, &[(vec![7, 8, 9], vec![f32::NAN, 0.0, 0.0, 0.0])])
        .unwrap_err();
    assert!(
        err_nan.to_string().contains("NaN or Inf"),
        "got {}",
        err_nan
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_path_prefix_escapes_wildcards_and_respects_directory_boundary() {
    let (store, dir) = temp_store("path_prefix_boundary");
    store.conn().execute_batch(
        "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
           (1, 'crates/ace/lib.rs', 'rust', 10, 1, X'01', 1),
           (2, 'crates/ace-cli/lib.rs', 'rust', 10, 1, X'02', 1),
           (3, 'src/a_b/mod.rs', 'rust', 10, 1, X'03', 1),
           (4, 'src/axb/mod.rs', 'rust', 10, 1, X'04', 1);
         INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
           (10, 1, 'crates/ace/lib.rs', 'alpha', X'10', 1, 1, 5, 'alpha', 'alpha'),
           (20, 2, 'crates/ace-cli/lib.rs', 'alpha', X'20', 1, 1, 5, 'alpha', 'alpha'),
           (30, 3, 'src/a_b/mod.rs', 'beta', X'30', 1, 1, 4, 'beta', 'beta'),
           (40, 4, 'src/axb/mod.rs', 'beta', X'40', 1, 1, 4, 'beta', 'beta');"
    ).unwrap();

    let fts_ace = store
        .fts_search("\"alpha\"", Some("crates/ace"), 10)
        .unwrap();
    assert_eq!(fts_ace.len(), 1);
    assert_eq!(fts_ace[0].0.rel_path, "crates/ace/lib.rs");

    let ids_underscore = store.get_chunk_ids_by_path_prefix("src/a_b").unwrap();
    assert!(ids_underscore.contains(&30));
    assert!(!ids_underscore.contains(&40));

    let rx = store.regex_search("beta", Some("src/a_b"), 10).unwrap();
    assert_eq!(rx.len(), 1);
    assert_eq!(rx[0].rel_path, "src/a_b/mod.rs");

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// `regex_search` had no ORDER BY, so `limit` truncated whatever row order SQLite happened
/// to return (rowid/insertion order) and the same query could return a different top-k
/// across index rebuilds. Order by path/line/id so the limit cuts a stable stream.
#[test]
fn test_regex_search_orders_matches_deterministically_before_limit() {
    let (store, dir) = temp_store("regex_order");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
               (1, 'src/z.rs', 'rust', 10, 1, X'01', 1),
               (2, 'src/a.rs', 'rust', 10, 1, X'02', 1);
             INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
               (10, 1, 'src/z.rs', 'beta', X'10', 1, 1, 4, 'beta', 'beta'),
               (20, 2, 'src/a.rs', 'beta', X'20', 1, 1, 4, 'beta', 'beta');",
        )
        .unwrap();

    let rx = store.regex_search("beta", None, 1).unwrap();
    assert_eq!(rx.len(), 1);
    assert_eq!(
        rx[0].rel_path, "src/a.rs",
        "limit must truncate a stable path-ordered stream, not insertion order"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// The stale-fallback symbol body concatenates chunks returned by
/// `get_chunks_for_file_range`. It only ordered by `start_line`, so two chunks starting on
/// the same line came back in rowid order and their contents could be spliced in the wrong
/// order. Order by `start_line, end_line, id` so the concatenation is stable.
#[test]
fn test_file_range_chunks_are_ordered_by_start_line_end_line_and_id() {
    let (store, dir) = temp_store("range_order");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
               (1, 'src/a.rs', 'rust', 10, 1, X'01', 1);
             INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
               (30, 1, 'src/a.rs', 's', X'30', 5, 7, 5, 'early', 'early'),
               (20, 1, 'src/a.rs', 's', X'20', 5, 9, 4, 'late', 'late'),
               (10, 1, 'src/a.rs', 's', X'10', 2, 4, 5, 'first', 'first');",
        )
        .unwrap();

    let chunks = store.get_chunks_for_file_range(1, 1, 10).unwrap();
    let ids: Vec<i64> = chunks.iter().map(|c| c.id).collect();
    assert_eq!(
        ids,
        vec![10, 30, 20],
        "same start_line must break ties by end_line, then id"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// The batched fetch must be a drop-in replacement for the per-id one: same rows, same
/// fields, and a missing id is a miss rather than an error (a concurrent reconcile can
/// delete a chunk between the vector search and the row fetch).
#[test]
fn test_batched_fetch_matches_per_id_and_tolerates_missing_ids() {
    let (store, dir) = temp_store("batch_fetch");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
               (1, 'src/a.rs', 'rust', 30, 1, X'01', 1);
             INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
               (10, 1, 'src/a.rs', 'alpha', X'02', 1, 2, 9, 'fn alpha() {}', 'fn alpha'),
               (11, 1, 'src/a.rs', 'beta',  X'03', 4, 5, 8, 'fn beta() {}',  'fn beta');
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte) VALUES
               (100, 1, 'alpha', 'alpha', 'function', 'fn alpha()', 'public', 1, 2, 0, 12);",
        )
        .unwrap();

    assert!(store.get_chunks_by_ids(&[]).unwrap().is_empty());
    assert!(store.get_symbols_by_ids(&[]).unwrap().is_empty());

    let all = store.get_chunks_by_ids(&[10, 11, 999]).unwrap();
    assert_eq!(
        all.len(),
        2,
        "an id that no longer exists is absent, not an error"
    );
    for id in [10i64, 11] {
        let single = store.get_chunk_by_id(id).unwrap().unwrap();
        let batched = &all[&id];
        assert_eq!(batched.content, single.content);
        assert_eq!(batched.rel_path, single.rel_path);
        assert_eq!(batched.symbol_name, single.symbol_name);
        assert_eq!(batched.start_line, single.start_line);
        assert_eq!(batched.end_line, single.end_line);
    }

    let symbols = store.get_symbols_by_ids(&[100, 999]).unwrap();
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[&100].name, "alpha");
    assert_eq!(symbols[&100].rel_path, "src/a.rs");

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// More ids than one statement's parameter cap must still come back complete.
#[test]
fn test_batched_fetch_spans_parameter_batches() {
    let (store, dir) = temp_store("batch_fetch_split");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/big.rs', 'rust', 10, 1, X'01', 1);",
        )
        .unwrap();
    let mut stmt = store
        .conn()
        .prepare(
            "INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                start_line, end_line, non_ws_chars, content, pretokenized)
             VALUES (?1, 1, 'src/big.rs', 'sym', X'02', ?1, ?1, 1, 'x', 'x')",
        )
        .unwrap();
    let ids: Vec<i64> = (1..=1_200).collect();
    for id in &ids {
        stmt.execute(params![id]).unwrap();
    }
    drop(stmt);

    let fetched = store.get_chunks_by_ids(&ids).unwrap();
    assert_eq!(
        fetched.len(),
        ids.len(),
        "1200 ids exceed the 500-per-statement cap"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_unembedded_and_outbox_emit_identical_embedding_text() {
    let (store, dir) = temp_store("embed_text_parity");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/auth.rs', 'rust', 32, 1, X'01', 1);
             INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 'src/auth.rs', 'verify_token', X'BB', 1, 3, 18,
                       'fn verify_token() {}', 'fn verify token');
             INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'upsert', 1);",
        )
        .unwrap();

    let unembedded = store.get_unembedded_chunks("test-model").unwrap();
    let outbox = store.take_outbox_batch(10).unwrap();
    assert_eq!(unembedded.len(), 1);
    assert_eq!(outbox.len(), 1);
    assert_eq!(unembedded[0].0, outbox[0].1);
    assert_eq!(unembedded[0].1, outbox[0].2);
    assert_eq!(
        unembedded[0].1,
        format_chunk_for_embedding("src/auth.rs", "verify_token", "fn verify_token() {}")
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// PRD §5.3: a method's embedding text must name the type that owns it. The old prefix
/// (`rel_path::symbol_name`) left `Store::save` and `Tx::save` looking identical to the
/// model whenever their bodies were, so the scope is carried through both embed paths.
#[test]
fn test_embedding_text_carries_the_parent_qualified_name_as_scope() {
    let (store, dir) = temp_store("embed_text_scoped");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/store.rs', 'rust', 32, 1, X'01', 1);
             INSERT INTO symbols(id, file_id, parent_symbol_id, name, qualified_name, kind,
                                 signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (100, 1, NULL, 'Store', 'Store', 'struct', 'struct Store', 'public', 1, 10, 0, 100),
                      (101, 1, 100, 'save', 'Store::save', 'method', 'fn save()', 'public', 3, 5, 20, 50);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name,
                                content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 101, 'src/store.rs', 'save', X'BB', 3, 5, 18,
                       'fn save() {}', 'fn save');
             INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1);",
        )
        .unwrap();

    let unembedded = store.get_unembedded_chunks("test-model").unwrap();
    let outbox = store.take_outbox_batch(10).unwrap();
    assert_eq!(unembedded.len(), 1);
    assert_eq!(outbox.len(), 1);
    assert_eq!(
        unembedded[0].1,
        "// File: src/store.rs | Scope: Store\nfn save() {}"
    );
    assert_eq!(unembedded[0].1, outbox[0].2, "both embed paths must agree");

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// A top-level symbol has no parent, and an unnamed chunk has no symbol at all. Both fall
/// back to the file-only breadcrumb instead of dropping out of the embedding queue.
#[test]
fn test_embedding_text_without_a_parent_keeps_the_file_only_breadcrumb() {
    let (store, dir) = temp_store("embed_text_top_level");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/top.rs', 'rust', 32, 1, X'01', 1);
             INSERT INTO symbols(id, file_id, parent_symbol_id, name, qualified_name, kind,
                                 signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (100, 1, NULL, 'top', 'top', 'function', 'fn top()', 'public', 1, 2, 0, 10);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name,
                                content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 100, 'src/top.rs', 'top', X'A1', 1, 2, 10,
                       'fn top() {}', 'fn top'),
                      (11, 1, NULL, 'src/top.rs', '', X'A2', 4, 4, 6,
                       '// note', 'note');
             INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1), (11, 'embed', 2);",
        )
        .unwrap();

    let unembedded = store.get_unembedded_chunks("test-model").unwrap();
    let outbox = store.take_outbox_batch(10).unwrap();
    assert_eq!(unembedded.len(), 2);
    assert_eq!(outbox.len(), 2);
    assert_eq!(unembedded[0].1, "// File: src/top.rs\nfn top() {}");
    assert_eq!(unembedded[1].1, "// File: src/top.rs\n// note");
    let mut texts: Vec<&str> = outbox.iter().map(|(_, _, text)| text.as_str()).collect();
    texts.sort_unstable();
    assert_eq!(
        texts,
        vec![
            "// File: src/top.rs\n// note",
            "// File: src/top.rs\nfn top() {}"
        ],
        "the fallback must be the same on both paths"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// Only the prefix is new: the Chinese body must reach the model byte-for-byte, otherwise
/// the tokenizer sees a different term sequence and the ZH recall experiment is void.
#[test]
fn test_embedding_text_leaves_chinese_bodies_untouched() {
    let (store, dir) = temp_store("embed_text_chinese");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/zh.rs', 'rust', 32, 1, X'01', 1);
             INSERT INTO symbols(id, file_id, parent_symbol_id, name, qualified_name, kind,
                                 signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (100, 1, NULL, '计算器', '计算器', 'struct', 'struct 计算器', 'public', 1, 10, 0, 100),
                      (101, 1, 100, '求和', '计算器::求和', 'method', 'fn 求和()', 'public', 3, 5, 20, 50);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name,
                                content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 101, 'src/zh.rs', '求和', X'BB', 3, 5, 18,
                       'fn 求和() { 返回值 + 1; }', 'fn 求和 返回值');
             INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1);",
        )
        .unwrap();

    let unembedded = store.get_unembedded_chunks("test-model").unwrap();
    assert_eq!(
        unembedded[0].1,
        "// File: src/zh.rs | Scope: 计算器\nfn 求和() { 返回值 + 1; }"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_unembedded_chunks_prioritizes_hub_files_and_public_symbols() {
    let (store, dir) = temp_store("unembedded_priority");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/cold_priv.rs', 'rust', 10, 1, X'01', 1),
                      (2, 'src/cold_pub.rs', 'rust', 10, 1, X'02', 1),
                      (3, 'src/hub.rs', 'rust', 10, 1, X'03', 1);
             INSERT INTO symbols(id, file_id, parent_symbol_id, name, qualified_name, kind,
                                 signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (10, 1, NULL, 'priv_fn', 'priv_fn', 'function', 'fn priv_fn()', 'private', 1, 1, 0, 10),
                      (20, 2, NULL, 'pub_fn', 'pub_fn', 'function', 'pub fn pub_fn()', 'public', 1, 1, 0, 10),
                      (30, 3, NULL, 'hub_fn', 'hub_fn', 'function', 'fn hub_fn()', 'private', 1, 1, 0, 10);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name,
                                content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (1, 1, 10, 'src/cold_priv.rs', 'priv_fn', X'A1', 1, 1, 10, 'priv', 'priv'),
                      (2, 2, 20, 'src/cold_pub.rs', 'pub_fn', X'A2', 1, 1, 10, 'pub', 'pub'),
                      (3, 3, 30, 'src/hub.rs', 'hub_fn', X'A3', 1, 1, 10, 'hub', 'hub');
             INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                               dst_name_hint, edge_kind, call_line, confidence, source)
               VALUES (1, 10, 3, 30, 'hub_fn', 'calls', 1, 0.9, 'ast'),
                      (2, 20, 3, 30, 'hub_fn', 'calls', 1, 0.9, 'ast');",
        )
        .unwrap();

    let order: Vec<Vec<u8>> = store
        .get_unembedded_chunks("test-model")
        .unwrap()
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    // Hub file (in_deg=2) comes first, then public symbol, then unreferenced private symbol.
    assert_eq!(order, vec![vec![0xA3], vec![0xA2], vec![0xA1]]);

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_open_validates_and_initializes_schema_version() {
    let (store, dir) = temp_store("schema_version_check");
    let db_path = dir.join("index.db");
    assert_eq!(
        store.get_meta("schema_version").unwrap().as_deref(),
        Some(CURRENT_SCHEMA_VERSION.to_string().as_str())
    );

    store.set_meta("schema_version", "1").unwrap();
    drop(store);
    let err_old = SqliteStore::open(&db_path).err().unwrap().to_string();
    assert!(err_old.contains("older than required"), "got {err_old}");

    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE meta_state SET value = '99' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    drop(conn);
    let err_new = SqliteStore::open(&db_path).err().unwrap().to_string();
    assert!(err_new.contains("newer than supported"), "got {err_new}");

    let _ = std::fs::remove_dir_all(dir);
}

/// `reconcile.rs` pins its stale-AST sweep to `idx_edges_stale_ast` with `INDEXED BY`,
/// so a schema that silently lost the index would turn every reconcile into an UPDATE
/// failure. This pins the DDL itself: the sweep test would only catch the loss as a
/// confusing `no such index` error at the first write.
#[test]
fn test_the_stale_edge_partial_index_exists_after_init() {
    let (store, dir) = temp_store("stale_edge_index");
    let count: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'idx_edges_stale_ast'
                AND sql LIKE '%confidence > 0.0%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 1,
        "the stale-AST sweep is pinned to this index with INDEXED BY"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// Every count in `compute_stats` used `unwrap_or(0)`, so a database whose tables could not
/// be read produced a complete, "healthy" report of zeros -- `doctor` printed `files: 0,
/// chunks: 0, integrity ok` and the caller could not tell that apart from an empty index.
#[test]
fn test_stats_report_a_broken_query_instead_of_returning_zeros() {
    let (store, dir) = temp_store("stats_broken");

    store
        .conn()
        .execute_batch("DROP TABLE embedding_cache")
        .unwrap();

    let err = store.stats("/ws", "local", 0).unwrap_err().to_string();
    assert!(
        err.contains("embedding_cache"),
        "the error must name the table it could not read: {err}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// `open` used to run `SCHEMA_DDL` before the version gate. The DDL is additive, so a v1
/// database was first grafted with the current build's tables and *then* rejected, leaving
/// a half-migrated file behind the hard error that `index --force` exists to produce from a
/// clean state. After a rejected open the old layout must be untouched.
#[test]
fn test_a_rejected_schema_version_leaves_the_old_layout_untouched() {
    let (store, dir) = temp_store("ddl_after_gate");
    let db_path = dir.join("index.db");
    // Stand in for an old generation: a v1 stamp, and a table the current DDL would
    // recreate on sight is already gone.
    store
        .conn()
        .execute_batch("DROP TABLE embedding_cache")
        .unwrap();
    store.set_meta("schema_version", "1").unwrap();
    drop(store);

    let err = SqliteStore::open(&db_path).err().unwrap().to_string();
    assert!(err.contains("older than required"), "got {err}");

    let conn = Connection::open(&db_path).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'table' AND name = 'embedding_cache'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        n, 0,
        "the DDL must not run before the version gate rejected the database"
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `is_empty` flattened every query error into "empty" with `.ok()`, so a broken index
/// answered `[ERR_INDEX_BUILDING]` ("still building") instead of surfacing the real
/// failure. Only the no-rows answer means empty.
#[test]
fn test_is_empty_reports_a_broken_query_instead_of_answering_empty() {
    let (store, dir) = temp_store("is_empty_broken");

    store.conn().execute_batch("DROP TABLE chunks").unwrap();

    let err = store.is_empty().unwrap_err().to_string();
    assert!(
        err.contains("chunks"),
        "the error must name the table it could not read: {err}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `insert_embeddings_batch` used to `continue` past an empty vector, so a provider that
/// answered `[]` for a chunk left its outbox row in place -- the hash never reached the
/// cache -- and every later run silently paid for the same broken chunk again.
#[test]
fn test_an_empty_embedding_is_refused_and_rolls_the_batch_back() {
    let (mut store, dir) = temp_store("empty_embedding");

    let err = store
        .insert_embeddings_batch("m", &[(vec![1u8, 2, 3], vec![])])
        .unwrap_err()
        .to_string();
    assert!(err.contains("empty vector"), "got {err}");

    // The dim lock is written inside the same transaction, so refusing must not leave a
    // half-applied batch behind either.
    assert!(
        store.locked_embedding_dim("m").unwrap().is_none(),
        "the failed batch must roll back the dimension lock"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two chunks with identical content are one embedding: the batch used to carry one row
/// per outbox event, paying the provider twice for the same text and storing the same
/// vector twice. One row per hash plus the hash-keyed clear covers every duplicate.
#[test]
fn test_an_outbox_batch_embeds_each_content_hash_once() {
    let (mut store, dir) = temp_store("outbox_dedupe");
    store
        .conn()
        .execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/a.rs', 'rust', 32, 1, X'01', 1),
                      (2, 'src/b.rs', 'rust', 32, 1, X'02', 1);
              INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                 start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 'src/a.rs', 'same', X'CC', 1, 3, 12, 'fn same() {}', 'fn same'),
                      (11, 2, 'src/b.rs', 'same', X'CC', 1, 3, 12, 'fn same() {}', 'fn same');
              INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'embed', 1), (11, 'embed', 2);",
        )
        .unwrap();

    assert_eq!(store.outbox_pending_count().unwrap(), 2);
    let batch = store.take_outbox_batch(10).unwrap();
    assert_eq!(batch.len(), 1, "one row per content_only_hash");

    // Embedding the single representative and clearing by hash must retire the duplicate
    // event as well, or the queue would spin.
    let hash = batch[0].1.clone();
    store
        .insert_embeddings_batch("m", &[(hash, vec![0.5, 0.5])])
        .unwrap();
    let cleared = store.clear_embedded_outbox("m").unwrap();
    assert_eq!(cleared, 2, "the hash-keyed clear must drop both events");
    assert_eq!(store.outbox_pending_count().unwrap(), 0);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Decisions are ordered `author_time DESC` with no tiebreak, so two commits authored in the
/// same second came back in insertion/rowid order -- a different order depending on how the
/// rows were written. The tiebreak makes the reply deterministic.
#[test]
fn test_git_decisions_tie_break_same_author_time_by_commit_hash() {
    let (store, dir) = temp_store("git_decisions_tiebreak");
    for hash in ["aaa", "bbb"] {
        store
            .conn()
            .execute(
                "INSERT INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
                 VALUES (?1, 100, 'commit', ?2, '')",
                rusqlite::params![hash, format!("subject {hash}")],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO git_decision_files(commit_hash, rel_path) VALUES (?1, 'src/a.rs')",
                rusqlite::params![hash],
            )
            .unwrap();
    }

    let decisions = store
        .get_git_decisions_for_files(&["src/a.rs".to_string()], 5)
        .unwrap();
    let hashes: Vec<&str> = decisions.iter().map(|d| d.commit_hash.as_str()).collect();
    assert_eq!(
        hashes,
        vec!["bbb", "aaa"],
        "same-second decisions must have a deterministic tiebreak, got {hashes:?}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
