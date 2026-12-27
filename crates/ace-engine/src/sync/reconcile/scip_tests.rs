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
