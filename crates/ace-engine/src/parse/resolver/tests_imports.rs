/// PRD §5.4 (audit 5.7): `#include` is C/C++'s import form, and it is a *star* import -- the
/// whole included file's names enter scope. These tests pin the two halves that were missing
/// before: the specifier resolves to a repo file (with `..` normalised), and the bare call
/// then resolves through L1 instead of falling through to L2/L4/L5 guesses.
#[cfg(test)]
mod include_tests {
    use super::super::*;
    use crate::storage::sqlite::SqliteStore;

    fn temp_store(tag: &str) -> SqliteStore {
        let path = std::env::temp_dir().join(format!(
            "ace_include_test_{}_{}_{}.db",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        SqliteStore::open(&path).unwrap()
    }

    #[test]
    fn test_an_include_resolves_a_bare_c_call_through_l1() {
        let mut store = temp_store("l1");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.cpp', 'cpp', 1, 1, x'00', 0),
                          (2, 'src/engine/store.h', 'c', 1, 1, x'00', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                   VALUES (20, 2, 'connect', 'connect', 'function', 'int connect()', 'unknown',
                           1, 1, 0, 0, 2);
                 INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                   VALUES (1, '../engine/store.h', '*', '*', 1);
                 INSERT INTO edges(id, src_file_id, dst_name_hint, receiver_hint, call_arity,
                                   edge_kind, call_line, confidence, source)
                   VALUES (1, 1, 'connect', NULL, 2, 'calls', 5, 0.0, 'ast');",
            )
            .unwrap();

        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }

        let resolved_import: i64 = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            resolved_import, 2,
            "`../engine/store.h` from src/app must normalise to src/engine/store.h"
        );
        let (qname, conf): (String, f64) = store
            .conn()
            .query_row(
                "SELECT s.qualified_name, e.confidence FROM edges e
                   JOIN symbols s ON s.id = e.dst_symbol_id
                  WHERE e.id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (qname.as_str(), conf),
            ("connect", 0.95),
            "an included header's function is an L1 match, not an L4 guess"
        );
    }

    /// `pool.connect()` depends on `pool`'s type, which no include can name. The star branch
    /// must leave it alone; whatever later level picks it up, the confidence has to stay
    /// below L1's 0.95 or the include has overreached.
    #[test]
    fn test_an_include_does_not_resolve_receiver_calls() {
        let mut store = temp_store("recv");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.cpp', 'cpp', 1, 1, x'00', 0),
                          (2, 'src/engine/store.h', 'c', 1, 1, x'00', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                   VALUES (20, 2, 'connect', 'connect', 'function', 'int connect()', 'unknown',
                           1, 1, 0, 0, 2);
                 INSERT INTO imports(file_id, raw_specifier, resolved_file_id,
                                     imported_name, local_alias, line)
                   VALUES (1, 'engine/store.h', 2, '*', '*', 1);
                 INSERT INTO edges(id, src_file_id, dst_name_hint, receiver_hint, call_arity,
                                   edge_kind, call_line, confidence, source)
                   VALUES (1, 1, 'connect', 'pool', 2, 'calls', 5, 0.0, 'ast');",
            )
            .unwrap();

        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }

        let conf: f64 = store
            .conn()
            .query_row("SELECT confidence FROM edges WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            conf < 0.95,
            "the include is a star import, not a type mapping; got confidence {conf}"
        );
    }

    /// The compiler searches a quoted include against the including file's directory first.
    /// A same-tailed header elsewhere in the repo must not steal the match from the
    /// neighbour file.
    #[test]
    fn test_a_quoted_include_prefers_the_including_files_directory() {
        let mut store = temp_store("quote");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.cpp', 'cpp', 1, 1, x'00', 0),
                          (2, 'src/app/util.h', 'c', 1, 1, x'00', 0),
                          (3, 'include/util.h', 'c', 1, 1, x'00', 0);",
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                 VALUES (1, 'util.h', '*', '*', 1)",
                [],
            )
            .unwrap();

        let tx = store.conn_mut().transaction().unwrap();
        resolve_imports(&tx, None).unwrap();
        tx.commit().unwrap();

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
            "src/app/util.h outranks include/util.h for a quoted include"
        );
    }

    /// `..` past the repo root can never name an indexed file, so it must resolve to nothing
    /// rather than wrap around into a path that does not exist.
    #[test]
    fn test_an_include_escaping_the_repo_root_stays_unresolved() {
        let mut store = temp_store("escape");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/a.c', 'c', 1, 1, x'00', 0),
                          (2, 'vendor/x.h', 'c', 1, 1, x'00', 0);",
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                 VALUES (1, '../../vendor/x.h', '*', '*', 1)",
                [],
            )
            .unwrap();

        let tx = store.conn_mut().transaction().unwrap();
        resolve_imports(&tx, None).unwrap();
        tx.commit().unwrap();

        let target: Option<i64> = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(target, None, "`..` past the root must not match anything");
    }
}

#[cfg(test)]
mod reexport_tests {
    use super::super::*;
    use crate::storage::sqlite::SqliteStore;

    /// a.rs -> (import) b.rs -> (pub use) c.rs. The symbol lives only in c.rs, so the call in
    /// a.rs can only resolve by walking the re-export chain.
    fn fixture() -> (SqliteStore, i64) {
        let path = std::env::temp_dir().join(format!(
            "ace_reexport_test_{}_{}.db",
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
        store
            .conn()
            .execute(
                "INSERT INTO symbols(file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                 VALUES (3, 'thing', 'c::thing', 'fn', 'thing', 'public', 1, 1, 0, 0, 0)",
                [],
            )
            .unwrap();
        // a.rs imports `thing` from b.rs; b.rs re-exports it from c.rs.
        store
            .conn()
            .execute_batch(
                "INSERT INTO imports(file_id, raw_specifier, resolved_file_id, imported_name, local_alias, is_reexport, line)
                 VALUES (1,'crate::b::thing',2,'thing','thing',0,1),
                        (2,'crate::c::thing',3,'thing','thing',1,1);",
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, 'thing', NULL, 0, 'calls', 1, 0.0, 'ast')",
                [],
            )
            .unwrap();
        let edge_id = store.conn().last_insert_rowid();
        (store, edge_id)
    }

    #[test]
    fn test_reexport_chain_resolves_through_two_files() {
        let (mut store, edge_id) = fixture();
        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }
        let row: Option<(String, f64)> = store
            .conn()
            .query_row(
                "SELECT s.qualified_name, e.confidence
                 FROM edges e JOIN symbols s ON s.id = e.dst_symbol_id
                 WHERE e.id = ?1",
                params![edge_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        assert_eq!(
            row,
            Some(("c::thing".to_string(), 0.95)),
            "the chain a -> b -> c must resolve at L1 confidence"
        );
    }

    #[test]
    fn test_reexport_chain_tracks_renamed_alias_and_star() {
        let path = std::env::temp_dir().join(format!(
            "ace_reexport_rename_{}_{}.db",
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
                   VALUES (1,'src/a.rs','rust',1,1,x'00',0),
                          (2,'src/b.rs','rust',1,1,x'00',0),
                          (3,'src/c.rs','rust',1,1,x'00',0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte, arity)
                   VALUES (30, 3, 'orig_fn', 'c::orig_fn', 'fn', 'pub fn orig_fn()', 'public', 1, 1, 0, 0, 0),
                          (31, 3, 'star_fn', 'c::star_fn', 'fn', 'pub fn star_fn()', 'public', 2, 2, 0, 0, 0);
                 INSERT INTO imports(file_id, raw_specifier, resolved_file_id, imported_name, local_alias, is_reexport, line)
                   VALUES (1, 'crate::b::public_alias', 2, 'public_alias', 'local_fn', 0, 1),
                          (2, 'crate::c::orig_fn', 3, 'orig_fn', 'public_alias', 1, 1),
                          (1, 'crate::b::star_fn', 2, 'star_fn', 'star_fn', 0, 2),
                          (2, 'crate::c', 3, '*', '*', 1, 2);
                 INSERT INTO edges(id, src_file_id, dst_name_hint, call_arity, edge_kind, call_line, confidence, source)
                   VALUES (101, 1, 'local_fn', 0, 'calls', 5, 0.0, 'ast'),
                          (102, 1, 'star_fn', 0, 'calls', 6, 0.0, 'ast');",
            )
            .unwrap();
        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }
        let renamed: (Option<i64>, f64) = store
            .conn()
            .query_row(
                "SELECT dst_symbol_id, confidence FROM edges WHERE id = 101",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(renamed, (Some(30), 0.95));

        let starred: (Option<i64>, f64) = store
            .conn()
            .query_row(
                "SELECT dst_symbol_id, confidence FROM edges WHERE id = 102",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(starred, (Some(31), 0.95));
    }

    #[test]
    fn test_reexport_chain_stops_after_three_hops() {
        // A self-referential re-export cycle must terminate instead of looping.
        let (mut store, edge_id) = fixture();
        store
            .conn()
            .execute_batch(
                "INSERT INTO imports(file_id, raw_specifier, resolved_file_id, imported_name, local_alias, is_reexport, line)
                 VALUES (3,'crate::b::loop_name',2,'loop_name','loop_name',1,2),
                        (2,'crate::c::loop_name',3,'loop_name','loop_name',1,2);
                 INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, 'loop_name', NULL, 0, 'calls', 2, 0.0, 'ast');",
            )
            .unwrap();
        let loop_edge = store.conn().last_insert_rowid();
        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }
        let resolved_loop: Option<i64> = store
            .conn()
            .query_row(
                "SELECT dst_symbol_id FROM edges WHERE id = ?1",
                params![loop_edge],
                |r| r.get(0),
            )
            .ok();
        assert!(
            resolved_loop.is_none(),
            "a cycle with no definition must stay unresolved"
        );
        // The genuine chain still resolves.
        let ok: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM edges WHERE id = ?1 AND dst_symbol_id IS NOT NULL",
                params![edge_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok, 1);
    }
}

/// The type level resolves a receiver call through the *declared type of the variable*, not
/// just when the receiver happens to be spelled like a type name.
///
/// This is the case that matters in real code: `store.save()` where the enclosing function
/// takes `store: &mut Store`. Before `symbol_locals` existed the join compared the receiver
/// against `qualified_name`, so `store` never matched `Store::save` and the call stayed
/// unresolved even though the answer was in the signature two lines up.
///
/// The fixture keeps *two* symbols named `save` on purpose. With a single one, the globally
/// unique level (L4) would bind the call at 0.75 and the test would pass without the type
/// level doing anything -- which is exactly how the gap stayed hidden.
#[cfg(test)]
mod receiver_type_tests {
    use super::super::*;
    use crate::storage::sqlite::SqliteStore;

    /// (store, edge through a typed receiver, edge through an unknown receiver, edge through a wrong type)
    fn fixture() -> (SqliteStore, i64, i64, i64) {
        let path = std::env::temp_dir().join(format!(
            "ace_receiver_test_{}_{}.db",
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
                   VALUES (1,'src/caller.rs','rust',1,1,x'00',0),
                          (2,'src/store.rs','rust',1,1,x'00',0);",
            )
            .unwrap();
        // Two same-named methods in different types, so L4 (globally unique) cannot fire.
        store
            .conn()
            .execute_batch(
                "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                 VALUES (20, 2, 'save', 'Store::save', 'fn', 'fn save(&self)', 'public', 3, 5, 0, 0, 1),
                        (21, 2, 'save', 'Other::save', 'fn', 'fn save(&self)', 'public', 7, 9, 0, 0, 1);",
            )
            .unwrap();
        // The caller: fn persist(store: &mut Store) { store.save(1); }
        store
            .conn()
            .execute(
                "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                 VALUES (10, 1, 'persist', 'persist', 'fn', 'fn persist(store: &mut Store)', 'public', 1, 4, 0, 0, 1)",
                [],
            )
            .unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO symbol_locals(symbol_id, name, type_name) VALUES (10, 'store', 'Store'),
                                                                           (10, 'cfg', 'AceConfig');",
            )
            .unwrap();
        let edge = |receiver: &str, line: i64| -> i64 {
            store
                .conn()
                .execute(
                    "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                       dst_name_hint, receiver_hint, call_arity, edge_kind,
                                       call_line, confidence, source)
                     VALUES (1, 10, NULL, NULL, 'save', ?1, 1, 'calls', ?2, 0.0, 'ast')",
                    params![receiver, line],
                )
                .unwrap();
            store.conn().last_insert_rowid()
        };
        let via_var = edge("store", 2);
        let via_unknown = edge("mystery", 3);
        let via_wrong_type = edge("cfg", 4);
        (store, via_var, via_unknown, via_wrong_type)
    }

    fn dst_of(store: &SqliteStore, edge: i64) -> Option<(Option<i64>, f64)> {
        store
            .conn()
            .query_row(
                "SELECT dst_symbol_id, confidence FROM edges WHERE id = ?1",
                params![edge],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    #[test]
    fn test_receiver_variable_resolves_through_its_parameter_type() {
        let (mut store, via_var, via_unknown, via_wrong_type) = fixture();
        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let (dst, conf) = dst_of(&store, via_var).unwrap();
        assert_eq!(
            dst,
            Some(20),
            "a method call on a parameter must resolve through the parameter type"
        );
        assert_eq!(conf, 0.85, "type-level matches carry the L3 confidence");

        let (dst, _) = dst_of(&store, via_unknown).unwrap();
        assert!(
            dst.is_none(),
            "a receiver with no known type must not be guessed"
        );

        let (dst, _) = dst_of(&store, via_wrong_type).unwrap();
        assert!(
            dst.is_none(),
            "a receiver typed AceConfig must not bind to Store::save"
        );
    }

    #[test]
    fn test_l2_package_scope_distinguishes_sibling_dirs_with_same_depth() {
        let path = std::env::temp_dir().join(format!(
            "ace_l2_sibling_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&path).unwrap();
        store.conn().execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1,'pkg/alpha/caller.go','go',1,1,x'00',0),
                      (2,'pkg/beta/callee.go','go',1,1,x'00',0),
                      (3,'pkg/gamma/callee.go','go',1,1,x'00',0);
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (10, 2, 'helper', 'helper', 'fn', 'func helper()', 'unknown', 1, 1, 0, 0),
                      (11, 3, 'helper', 'helper', 'fn', 'func helper()', 'unknown', 1, 1, 0, 0);
             INSERT INTO edges(id, src_file_id, dst_name_hint, edge_kind, call_line, confidence, source)
               VALUES (100, 1, 'helper', 'calls', 5, 0.0, 'ast');",
        ).unwrap();
        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();
        let conf: f64 = store
            .conn()
            .query_row("SELECT confidence FROM edges WHERE id = 100", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_ne!(
            conf, 0.90,
            "sibling dirs pkg/alpha and pkg/beta must not match at L2"
        );
    }

    #[test]
    fn test_l3_does_not_substring_match_unrelated_receiver_type() {
        let path = std::env::temp_dir().join(format!(
            "ace_l3_substr_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = SqliteStore::open(&path).unwrap();
        store.conn().execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1,'src/a.rs','rust',1,1,x'00',0),
                      (2,'src/b.rs','rust',1,1,x'00',0);
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte, arity)
               VALUES (10, 1, 'run', 'run', 'fn', 'fn run()', 'public', 1, 3, 0, 0, 0),
                      (20, 2, 'save', 'BackupStore::save', 'fn', 'pub fn save(&self)', 'public', 1, 2, 0, 0, 0),
                      (21, 2, 'save', 'OtherStore::save', 'fn', 'pub fn save(&self)', 'public', 4, 5, 0, 0, 0);
             INSERT INTO edges(id, src_file_id, src_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
               VALUES (100, 1, 10, 'save', 'Store', 0, 'calls', 2, 0.0, 'ast');",
        ).unwrap();
        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();
        let dst: Option<i64> = store
            .conn()
            .query_row("SELECT dst_symbol_id FROM edges WHERE id = 100", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            dst.is_none(),
            "receiver 'Store' must not substring-match 'BackupStore::save'"
        );
    }
}

/// PRD §5.9 (audit 5.9): a CommonJS `require('./util')` is an import, so the module it names
/// has to resolve like one and the calls through it have to reach L1 confidence.
#[cfg(test)]
mod require_tests {
    use super::super::imports::resolve_relative_js;
    use super::super::*;
    use crate::storage::sqlite::SqliteStore;

    fn temp_store(tag: &str) -> SqliteStore {
        let path = std::env::temp_dir().join(format!(
            "ace_require_test_{}_{}_{}.db",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        SqliteStore::open(&path).unwrap()
    }

    /// `require('./util')` from `src/app/main.js` must find `src/app/util.js`, not the
    /// crate-root `src/util.js` the layout heuristic would have picked.
    #[test]
    fn test_a_relative_require_resolves_against_the_importing_directory() {
        let files = [
            "src/app/main.js",
            "src/app/util.js",
            "src/util.js",
            "src/lib/index.ts",
            "src/config.json",
        ];
        let existing: HashSet<&str> = files.iter().copied().collect();
        assert_eq!(
            resolve_relative_js("src/app/main.js", "./util", &existing).as_deref(),
            Some("src/app/util.js")
        );
        assert_eq!(
            resolve_relative_js("src/app/main.js", "../lib", &existing).as_deref(),
            Some("src/lib/index.ts"),
            "a directory specifier falls back to its index file"
        );
        assert_eq!(
            resolve_relative_js("src/app/main.js", "../config.json", &existing).as_deref(),
            Some("src/config.json"),
            "an explicit CommonJS .json module is matched exactly"
        );
        assert_eq!(
            resolve_relative_js("src/app/main.js", "./missing", &existing),
            None
        );
    }

    /// Bare specifiers name packages, not sibling files; only the config maps may claim them.
    #[test]
    fn test_a_bare_require_specifier_is_not_directory_relative() {
        let files = ["src/app/main.js", "src/app/lodash.js"];
        let existing: HashSet<&str> = files.iter().copied().collect();
        assert_eq!(
            resolve_relative_js("src/app/main.js", "lodash", &existing),
            None
        );
    }

    /// A bare `require('lodash')` names an external package. With no tsconfig/baseUrl or
    /// workspace crate claiming it, the import row stays unresolved instead of pointing at
    /// some same-named file the layout heuristic happened to find.
    #[test]
    fn test_a_bare_require_import_stays_unresolved_without_a_config_map() {
        let mut store = temp_store("bare");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.js', 'javascript', 1, 1, x'00', 0);
                 INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                   VALUES (1, 'lodash', '*', '*', 1);",
            )
            .unwrap();

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let target: Option<i64> = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            target, None,
            "a bare specifier is an external package, not a workspace file"
        );
    }

    /// `./util` that does not exist beside `main.js` must not fall back to `src/util.js`:
    /// Node does not search crate roots for relative paths, and a false edge is worse than
    /// an unresolved import.
    #[test]
    fn test_a_missing_relative_require_does_not_fall_back_to_a_crate_root_file() {
        let mut store = temp_store("decoy");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.js', 'javascript', 1, 1, x'00', 0),
                          (2, 'src/util.js', 'javascript', 1, 1, x'00', 0);
                 INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                   VALUES (1, './util', '*', '*', 1);",
            )
            .unwrap();

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let target: Option<i64> = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            target, None,
            "a relative specifier must only match the importing directory"
        );
    }

    /// End-to-end through the real cascade: the import binds to the sibling file and a call
    /// into it resolves at L1's 0.95, exactly like an ESM `import`.
    #[test]
    fn test_a_require_import_feeds_l1_at_import_confidence() {
        let mut store = temp_store("l1");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/app/main.js', 'javascript', 1, 1, x'00', 0),
                          (2, 'src/app/util.js', 'javascript', 1, 1, x'00', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature,
                                     visibility, start_line, end_line, start_byte, end_byte, arity)
                   VALUES (20, 2, 'helper', 'helper', 'function', 'function helper()', 'private',
                           1, 1, 0, 0, 0);
                 INSERT INTO imports(file_id, raw_specifier, imported_name, local_alias, line)
                   VALUES (1, './util', '*', '*', 1);
                 INSERT INTO edges(id, src_file_id, dst_name_hint, receiver_hint, call_arity,
                                   edge_kind, call_line, confidence, source)
                   VALUES (100, 1, 'helper', NULL, 0, 'calls', 5, 0.0, 'ast');",
            )
            .unwrap();

        {
            let tx = store.conn_mut().transaction().unwrap();
            resolve_edges_in_tx(&tx).unwrap();
            tx.commit().unwrap();
        }

        let resolved_import: i64 = store
            .conn()
            .query_row(
                "SELECT resolved_file_id FROM imports WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(resolved_import, 2, "`./util` must resolve against src/app");

        let (dst, conf): (Option<i64>, f64) = store
            .conn()
            .query_row(
                "SELECT dst_symbol_id, confidence FROM edges WHERE id = 100",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (dst, conf),
            (Some(20), 0.95),
            "a call through a required module is an L1 match, not an L4 guess"
        );
    }
}
