#[cfg(test)]
mod tests {
    use super::super::imports::CrateLayout;
    use super::super::*;

    #[test]
    fn test_module_candidates_cover_module_and_item_forms() {
        let segs = vec!["storage".to_string(), "sqlite".to_string()];
        let cands = module_candidates("crates/ace-engine/src", &segs);
        assert!(cands.contains(&"crates/ace-engine/src/storage/sqlite.rs".to_string()));
        assert!(cands.contains(&"crates/ace-engine/src/storage/sqlite/mod.rs".to_string()));
    }

    #[test]
    fn test_crate_layout_maps_package_names_to_src_dirs() {
        let files = [
            "crates/ace-core/src/config.rs".to_string(),
            "crates/ace-engine/src/storage/sqlite.rs".to_string(),
            "src/main.rs".to_string(),
        ];
        let layout = CrateLayout::build(files.iter().map(|f| f.as_str()));
        assert_eq!(
            layout.roots.get("ace_core").map(String::as_str),
            Some("crates/ace-core/src")
        );
        assert_eq!(
            layout.roots.get("ace_engine").map(String::as_str),
            Some("crates/ace-engine/src")
        );
        assert_eq!(layout.roots.get("").map(String::as_str), Some("src"));
    }

    #[test]
    fn test_resolve_cross_crate_item_import() {
        let files = [
            "crates/ace-core/src/config.rs".to_string(),
            "crates/ace-engine/src/storage/sqlite.rs".to_string(),
            "crates/ace-engine/src/parse/ast.rs".to_string(),
        ];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(files.iter().map(|f| f.as_str()));
        let hit = layout.resolve(
            "crates/ace-engine/src/parse/ast.rs",
            "ace_core::config::AceConfig",
            "AceConfig",
            &existing,
        );
        assert_eq!(hit.as_deref(), Some("crates/ace-core/src/config.rs"));
    }

    #[test]
    fn test_resolve_intra_crate_module_import() {
        let files = [
            "crates/ace-engine/src/parse/ast.rs".to_string(),
            "crates/ace-engine/src/parse/tokenizer.rs".to_string(),
        ];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(files.iter().map(|f| f.as_str()));
        let hit = layout.resolve(
            "crates/ace-engine/src/parse/ast.rs",
            "crate::parse::tokenizer::pretokenize_text",
            "pretokenize_text",
            &existing,
        );
        assert_eq!(
            hit.as_deref(),
            Some("crates/ace-engine/src/parse/tokenizer.rs")
        );
    }

    #[test]
    fn test_resolve_external_crate_is_skipped() {
        let files = ["crates/ace-engine/src/parse/ast.rs".to_string()];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(files.iter().map(|f| f.as_str()));
        assert!(layout
            .resolve(
                "crates/ace-engine/src/parse/ast.rs",
                "std::collections::HashMap",
                "HashMap",
                &existing
            )
            .is_none());
    }
}

/// End-to-end tests for the confidence cascade SQL itself.
///
/// These exist because a schema/statement incompatibility once made the whole `index`
/// command fail while every other unit test stayed green -- nothing exercised the SQL.
#[cfg(test)]
mod cascade_tests {
    use super::super::*;
    use crate::storage::sqlite::SqliteStore;

    fn fixture() -> SqliteStore {
        let path = std::env::temp_dir().join(format!(
            "ace_resolver_test_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();

        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1,'src/a.rs','rust',1,1,x'00',0),
                          (2,'src/b.rs','rust',1,1,x'00',0),
                          (3,'src/c.rs','rust',1,1,x'00',0);",
            )
            .unwrap();

        let sym = |file: i64, name: &str, qname: &str, arity: i64| {
            store
                .conn()
                .execute(
                    "INSERT INTO symbols(file_id, name, qualified_name, kind, signature,
                                         visibility, start_line, end_line, start_byte, end_byte, arity)
                     VALUES (?1, ?2, ?3, 'fn', ?2, 'public', 1, 1, 0, 0, ?4)",
                    params![file, name, qname, arity],
                )
                .unwrap();
            store.conn().last_insert_rowid()
        };
        sym(2, "target", "b::target", 2);
        sym(3, "receiver_fn", "Store::receiver_fn", 1);
        sym(3, "dup", "c::dup", 0);
        sym(1, "dup", "a::dup", 1);
        let local_fn_id = sym(1, "local_fn", "a::local_fn", 0);
        sym(2, "external_fn", "b::external_fn", 1);
        sym(3, "external_fn", "c::external_fn", 1);
        sym(2, "solo", "b::solo", 0);
        sym(3, "solo", "c::solo", 3);

        store
            .conn()
            .execute(
                "INSERT INTO imports(file_id, raw_specifier, resolved_file_id, imported_name, local_alias, line)
                 VALUES (1, 'crate::b::target', 2, 'target', 'target', 1)",
                [],
            )
            .unwrap();

        let edge = |hint: &str, receiver: Option<&str>, arity: Option<i64>| {
            store
                .conn()
                .execute(
                    "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                       dst_name_hint, receiver_hint, call_arity, edge_kind,
                                       call_line, confidence, source)
                     VALUES (1, NULL, NULL, NULL, ?1, ?2, ?3, 'calls', 1, 0.0, 'ast')",
                    params![hint, receiver, arity],
                )
                .unwrap();
            store.conn().last_insert_rowid()
        };
        edge("target", None, Some(2)); // 1 -> L1 import
        edge("local_fn", None, Some(0)); // 2 -> L2 same file
        edge("receiver_fn", Some("Store"), Some(1)); // 3 -> L3 receiver
        edge("external_fn", Some("vi"), Some(9)); // 4 -> must stay unresolved
        edge("to_string", None, Some(0)); // 5 -> no such symbol
        edge("solo", None, Some(3)); // 6 -> L5 unique arity, bare call
                                     // 7: a receiver call whose name happens to match a same-file symbol. `Vec::dup()`
                                     // must not bind to `a::dup` just because it is the only `dup` in this file.
        edge("dup", Some("Vec"), Some(1));
        // 8: a receiver call that would resolve to its own enclosing symbol is a mismatched
        // receiver, not recursion. Needs src_symbol_id set, which is what real edges carry.
        store
            .conn()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, ?1, NULL, NULL, 'local_fn', 'Vec', 0, 'calls', 2, 0.0, 'ast')",
                params![local_fn_id],
            )
            .unwrap();

        store
    }

    fn resolved(store: &SqliteStore, edge_id: i64) -> Option<(String, f64)> {
        store
            .conn()
            .query_row(
                "SELECT s.qualified_name, e.confidence
                 FROM edges e JOIN symbols s ON s.id = e.dst_symbol_id
                 WHERE e.id = ?1",
                params![edge_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)),
            )
            .ok()
    }

    #[test]
    fn test_cascade_resolves_each_level_and_rejects_ungrounded_guesses() {
        let mut store = fixture();
        let total = {
            let tx = store.conn_mut().transaction().unwrap();
            let n = resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
            n
        };

        assert_eq!(
            resolved(&store, 1),
            Some(("b::target".to_string(), 0.95)),
            "L1 should follow the import"
        );
        assert_eq!(
            resolved(&store, 2),
            Some(("a::local_fn".to_string(), 0.90)),
            "L2 should pick the same-file symbol"
        );
        assert_eq!(
            resolved(&store, 3),
            Some(("Store::receiver_fn".to_string(), 0.85)),
            "L3 should use the receiver hint"
        );
        assert_eq!(
            resolved(&store, 4),
            None,
            "a receiver call with no same-file candidate must not be guessed"
        );
        assert_eq!(resolved(&store, 5), None, "unknown callee stays unresolved");
        assert_eq!(
            resolved(&store, 6),
            Some(("c::solo".to_string(), 0.40)),
            "L5 should still fire when the arity uniquely identifies the target"
        );
        assert_eq!(
            resolved(&store, 7),
            None,
            "a receiver call must not bind to a same-file symbol of the same name"
        );
        assert_eq!(
            resolved(&store, 8),
            None,
            "a receiver call must not resolve to its own enclosing symbol"
        );
        assert_eq!(
            total, 4,
            "exactly four edges are resolvable in this fixture"
        );
    }

    #[test]
    fn test_resolution_does_not_reference_outer_columns_in_order_by() {
        // Regression guard for the bundled SQLite limitation: every level's ORDER BY must
        // only reference columns of its own query level. If a statement regresses, this
        // fails with "no such column" instead of silently breaking `index`.
        let mut store = fixture();
        let tx = store.conn_mut().transaction().unwrap();
        // The scoped form joins this temp table; both forms have to prepare.
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _edge_scope(edge_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        // L3 runs in Rust (`apply_l3`) rather than a single SQL JOIN statement.
        for (conf, sql) in [(0.95, L1_SQL), (0.90, L2_SQL), (0.75, L4_SQL)] {
            for scoped in [false, true] {
                let stmt = format!("EXPLAIN {}", with_scope(sql, scoped));
                tx.prepare(&stmt).unwrap_or_else(|e| {
                    panic!(
                        "level {} (scoped={}) failed to prepare: {}",
                        conf, scoped, e
                    )
                });
            }
        }
    }

    #[test]
    fn test_l5_records_top_three_candidates_and_skips_ties() {
        let mut store = fixture();
        // `solo` has exactly two candidates with the same directory depth (src/b.rs vs
        // src/c.rs), so only arity separates them: rank 1 is unique, ranks 2..=3 recorded.
        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }
        let candidates: Vec<(i64, i64)> = store
            .conn()
            .prepare("SELECT rank, symbol_id FROM edge_candidates WHERE edge_id = 6 ORDER BY rank")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(candidates.len(), 2, "both candidates are recorded");
        assert_eq!(candidates[0].0, 1);
        assert_eq!(candidates[1].0, 2);
        assert_eq!(
            resolved(&store, 6).map(|(n, _)| n),
            Some("c::solo".to_string()),
            "rank 1 must be the arity-matching candidate"
        );
    }

    #[test]
    fn test_common_dir_depth_counts_shared_segments() {
        assert_eq!(common_dir_depth("src/a/x.rs", "src/a/y.rs"), 2);
        assert_eq!(
            common_dir_depth("crates/ace-engine/src/x.rs", "crates/ace-core/src/y.rs"),
            1
        );
        assert_eq!(common_dir_depth("src/x.rs", "lib/y.rs"), 0);
        assert_eq!(
            common_dir_depth("x.rs", "x.rs"),
            0,
            "file names do not count"
        );
    }

    /// Level 4 is "全仓唯一公开定义" in the PRD: private definitions in other files are not
    /// reachable, so binding to them produced edges pointing at code the caller could not
    /// have called.
    #[test]
    fn test_l4_resolves_public_definitions_only() {
        let path = std::env::temp_dir().join(format!(
            "ace_l4_test_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&path).unwrap();
        store.conn().execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1,'src/caller.rs','rust',1,1,x'00',0),
                      (2,'src/priv.rs','rust',1,1,x'00',0),
                      (3,'src/pub.rs','rust',1,1,x'00',0);",
        ).unwrap();
        // The same name defined twice, only one of them public.
        store
            .conn()
            .execute(
                "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (2,'shared','b::shared','fn','private','private',1,1,0,0)",
                [],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (3,'shared','c::shared','fn','pub shared','public',1,1,0,0)",
                [],
            )
            .unwrap();
        // Only a private definition exists.
        store
            .conn()
            .execute(
                "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (2,'secluded','b::secluded','fn','private','private',1,1,0,0)",
                [],
            )
            .unwrap();

        let edge = |hint: &str| {
            store
                .conn()
                .execute(
                    "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, ?1, NULL, NULL, 'calls', 1, 0.0, 'ast')",
                    params![hint],
                )
                .unwrap();
        };
        edge("shared");
        edge("secluded");

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let row = store
            .conn()
            .query_row(
                "SELECT dst_name_hint, confidence FROM edges ORDER BY call_line",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)),
            )
            .unwrap();
        assert_eq!(row.0, "shared");

        // One public definition between two files: unique, so level 4 binds it...
        assert_eq!(row.1, 0.75, "public + unique -> L4");
        // ...and a receiver call (`diagnostics.push`) must NOT bind to a globally unique
        // unrelated method (`JsonLineDecoder::push`) at L4.
        store
            .conn()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, 'shared', 'diagnostics', 1, 'calls', 2, 0.0, 'ast')",
                [],
            )
            .unwrap();
        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();
        let (recv_conf, recv_sym): (f64, Option<i64>) = store
            .conn()
            .query_row(
                "SELECT confidence, dst_symbol_id FROM edges WHERE receiver_hint = 'diagnostics'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (recv_conf, recv_sym),
            (0.0, None),
            "receiver call must not bind via L4 global uniqueness"
        );
        // ...and the second edge, which only had private candidates, stays unresolved.
        let (conf, sym): (f64, Option<String>) = store
            .conn()
            .query_row(
                "SELECT e.confidence, s.name FROM edges e
               LEFT JOIN symbols s ON s.id = e.dst_symbol_id
              WHERE e.dst_name_hint = 'secluded'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            conf == 0.0 && sym.is_none(),
            "a private-only name must not resolve"
        );
    }

    /// Level 2 covers the file *and* the package (PRD: "同文件或同目录"). Languages that give a
    /// directory its own scope get the wider rule; in Rust it would be a false answer, because
    /// a same-directory callee without `use` does not compile.
    #[test]
    fn test_l2_resolves_same_package_calls_but_not_rust_ones() {
        let path = std::env::temp_dir().join(format!(
            "ace_l2_test_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&path).unwrap();
        store.conn().execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1,'src/a.go','go',1,1,x'00',0),
                      (2,'src/b.go','go',1,1,x'00',0),
                      (3,'src/other/c.go','go',1,1,x'00',0),
                      (4,'src/caller.rs','rust',1,1,x'00',0),
                      (5,'src/callee.rs','rust',1,1,x'00',0);",
        ).unwrap();

        let sym = |file: i64, name: &str, vis: &str| {
            store
                .conn()
                .execute(
                    "INSERT INTO symbols(file_id,
                    name, qualified_name, kind, signature, visibility,
                    start_line, end_line, start_byte, end_byte)
                 VALUES (?1, ?2, ?2, 'fn', ?2, ?3, 1, 1, 0, 0)",
                    params![file, name, vis],
                )
                .unwrap();
        };
        sym(2, "package_local", "unknown");
        sym(3, "other_package", "unknown");
        // A real Rust extractor marks a non-`pub` symbol private, which is exactly why the
        // language gate matters: without `use`, this callee is not reachable.
        sym(5, "rust_needs_use", "private");

        let edge = |file: i64, hint: &str| {
            store
                .conn()
                .execute(
                    "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (?1, NULL, NULL, NULL, ?2, NULL, NULL,
                         'calls', 1, 0.0, 'ast')",
                    params![file, hint],
                )
                .unwrap();
        };
        edge(1, "package_local");
        edge(1, "other_package");
        edge(4, "rust_needs_use");

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let (conf, dst_file): (f64, Option<i64>) = store
            .conn()
            .query_row(
                "SELECT confidence, dst_file_id FROM edges
              WHERE dst_name_hint = 'package_local'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(conf, 0.90, "same-package bare call must resolve at 0.90");
        assert_eq!(
            dst_file,
            Some(2),
            "L2 package match must point dst_file_id at the callee file"
        );

        // A private definition in another file cannot be called, so nothing in the cascade
        // touches it.
        let rust_conf: f64 = store
            .conn()
            .query_row(
                "SELECT MAX(confidence) FROM edges WHERE dst_name_hint = 'rust_needs_use'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rust_conf, 0.0,
            "a Rust same-directory call without an import must not resolve"
        );

        // A different directory is not the same package, so level 2 does not fire -- the
        // global-unique rule is the only thing left, and that binds at 0.75.
        let other_conf: f64 = store
            .conn()
            .query_row(
                "SELECT MAX(confidence) FROM edges WHERE dst_name_hint = 'other_package'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(other_conf, 0.75, "L4 still answers the global-unique case");
    }

    /// The PRD §5.19 config-map layer must be wired into the real entry point: an alias
    /// import that only a tsconfig can explain has to resolve when the workspace root is
    /// passed, proving `resolve_imports` consults the maps before the layout heuristic.
    #[test]
    fn test_config_import_maps_resolve_tsconfig_aliases_end_to_end() {
        let ws = std::env::temp_dir().join(format!(
            "ace_resolver_tsconfig_ws_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(ws.join("packages/app/src")).unwrap();
        std::fs::write(
            ws.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@/*": ["src/*"]}}}"#,
        )
        .unwrap();

        let db = std::env::temp_dir().join(format!(
            "ace_resolver_tsconfig_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&db).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                    VALUES (1, 'packages/app/src/foo.ts', 'typescript', 1, 1, x'00', 0),
                           (2, 'src/lib/util.ts', 'typescript', 1, 1, x'00', 0);
                 INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                    VALUES (1, '@/lib/util', 'util', 'util', 1);",
            )
            .unwrap();

        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx_scoped(&tx, false, &[], Some(&ws)).unwrap();
            tx.commit().unwrap();
        }

        let target: i64 = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            target, 2,
            "the tsconfig @/* alias must resolve through the config-map layer"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_file(&db);
    }

    /// `_` is the normal spelling of a receiver (`store_guard`, `tx_ctx`), and a `LIKE` pattern
    /// built from a column treats it as a single-character wildcard: receiver `a_b` matched a
    /// symbol qualified as `aXb::m`. L3 now compares suffixes instead of running a pattern, so
    /// only a byte-for-byte match binds.
    #[test]
    fn test_l3_does_not_treat_an_underscore_in_the_receiver_as_a_wildcard() {
        let path = std::env::temp_dir().join(format!(
            "ace_l3_wildcard_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1,'src/a.rs','rust',1,1,x'00',0);",
            )
            .unwrap();
        let sym = |name: &str, qname: &str| {
            store
                .conn()
                .execute(
                    "INSERT INTO symbols(file_id, name, qualified_name, kind, signature,
                                         visibility, start_line, end_line, start_byte, end_byte, arity)
                     VALUES (1, ?1, ?2, 'fn', ?1, 'public', 1, 1, 0, 0, 0)",
                    params![name, qname],
                )
                .unwrap();
            store.conn().last_insert_rowid()
        };
        // The qualifier is nested, so the pattern has the `::` the old `LIKE` required and
        // `a_b` can only match through its `_` wildcard hitting the `X`. The name is
        // deliberately NOT globally unique: with a single `method` in the index, L4 would bind
        // the edge regardless of the receiver and hide whether L3 matched at all.
        sym("method", "mod::aXb::method");
        sym("method", "z::method");

        let edge = |receiver: &str| {
            store
                .conn()
                .execute(
                    "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                       dst_name_hint, receiver_hint, call_arity, edge_kind,
                                       call_line, confidence, source)
                     VALUES (1, NULL, NULL, NULL, 'method', ?1, 0, 'calls', 1, 0.0, 'ast')",
                    params![receiver],
                )
                .unwrap();
            store.conn().last_insert_rowid()
        };
        let near_miss = edge("a_b");
        let exact = edge("aXb");

        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }

        assert_eq!(
            resolved(&store, near_miss),
            None,
            "`a_b` must not match the qualifier `aXb`"
        );
        assert_eq!(
            resolved(&store, exact),
            Some(("mod::aXb::method".to_string(), 0.85)),
            "the exact receiver still resolves at L3"
        );

        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
