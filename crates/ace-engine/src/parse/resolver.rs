mod imports;
#[cfg(test)]
mod tests_cascade;
#[cfg(test)]
mod tests_imports;

pub(crate) use imports::{module_candidates, normalize_crate_name, parent_dir, probe_js_path};
use imports::{resolve_imports, sync_import_edges};

use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

/// Resolves imports and AST call edges using the 6-level confidence cascade:
/// L0 SCIP (1.00, imported separately) -> L1 Import (0.95) -> L2 Same-File (0.90)
/// -> L3 Receiver/Type (0.85) -> L4 Global Unique (0.75) -> L5 Disambiguated (0.40).
///
/// Every level is a flat `edges JOIN symbols` query ranked with `ROW_NUMBER()`. SQLite
/// (verified on the bundled 3.46.0) rejects outer-column references inside the `ORDER BY`
/// of a correlated subquery -- `no such column: e.call_arity` -- so the "prefer the
/// candidate whose arity matches the call site" tie-break cannot live in a scalar
/// subquery. Joining first puts both columns in one scope and sidesteps the limitation.
pub fn resolve_edges_in_tx(tx: &Transaction) -> rusqlite::Result<usize> {
    resolve_edges_in_tx_scoped(tx, false, &[], None)
}

/// Filter appended to every level's `WHERE` when resolution is scoped.
///
/// Every level only ever *fills in* edges whose `dst_symbol_id IS NULL` -- none of them
/// re-binds an edge that already points somewhere. That monotonicity is what makes scoping
/// sound: an edge can only change its answer if it is new (its file was rewritten) or if a
/// symbol / import with its callee's name appeared or disappeared, and the caller puts exactly
/// those edges in `_edge_scope`. Re-running all four levels over every unresolved edge in the
/// repository -- most of which are `std` methods that will never resolve -- was 140 ms of every
/// single-file edit.
const SCOPE_FILTER: &str = " AND e.id IN (SELECT edge_id FROM _edge_scope)";

fn with_scope(sql: &str, scoped: bool) -> String {
    if scoped {
        sql.replace("{scope}", SCOPE_FILTER)
    } else {
        sql.replace("{scope}", "")
    }
}

/// Resolve call edges into symbols.
///
/// `scoped = true` means the caller has filled the temp table `_edge_scope(edge_id)` with the
/// edges that could have changed; see `SCOPE_FILTER` for why that is a safe restriction.
/// `changed_files` are the file ids the reconcile rewrote or deleted; they, together with the
/// files whose imports `resolve_imports` resolves here, define which file-level import edges
/// `sync_import_edges` has to repair.
///
/// `workspace_root` feeds the config-file import maps (tsconfig/Cargo.toml/go.mod, PRD
/// §5.19): `None` skips that layer, which is what the in-memory test databases do.
pub fn resolve_edges_in_tx_scoped(
    tx: &Transaction,
    scoped: bool,
    changed_files: &[i64],
    workspace_root: Option<&Path>,
) -> rusqlite::Result<usize> {
    // Defensive: an empty scope resolves nothing, which is the safe failure mode. A missing
    // table would be a hard error on every level instead.
    if scoped {
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _edge_scope(edge_id INTEGER PRIMARY KEY);",
        )?;
    }
    // Imports are deliberately left unscoped: resolving one is a path lookup, the pass costs
    // well under a millisecond, and a new file can make an import in an *unchanged* file
    // resolvable. It reports which files it touched so the import-edge repair below stays
    // correct for those files too.
    let (_resolved_imports, reimported_files) = resolve_imports(tx, workspace_root)?;
    // Freshly resolved imports (and any left over from an older index without these rows)
    // gain their file edges here, so the graph sees PRD §7.3's `imports`/`reexports`
    // weights without a full reindex. Scoped, this touches only the changed files -- an
    // unscoped repair scans every `edges` row because `source` has no index.
    sync_import_edges(tx, scoped, changed_files, &reimported_files)?;

    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _edge_match(
             edge_id INTEGER PRIMARY KEY,
             sym_id  INTEGER NOT NULL,
             file_id INTEGER NOT NULL,
             conf    REAL    NOT NULL
         );
         DELETE FROM _edge_match;",
    )?;

    let mut total = 0usize;
    for (conf, sql) in [(0.95f64, L1_SQL), (0.90f64, L2_SQL), (0.75f64, L4_SQL)] {
        total += apply_level(tx, conf, &with_scope(sql, scoped))?;
        if conf == 0.90 {
            // Level 2 also covers the caller's package (same directory in Go/Java/Python).
            // This has to run before level 4, otherwise the global-unique rule resolves the
            // same edge first and the package match can never be reached.
            total += apply_l2_package_scope(tx, scoped)?;
            // Level 3 runs in Rust with a pre-indexed `(symbol_name, lower_type_suffix)` map.
            // The SQL JOIN on `s.name = e.dst_name_hint` multiplied common method names
            // (`new`, `clone`, `from`, `default`) into millions of pairs and ran LOWER/substr
            // plus correlated EXISTS per pair (~13.3 s of a 13.8 s cold resolve on 4k Rust
            // files).
            total += apply_l3(tx, scoped)?;
        }
        if conf == 0.95 {
            // L1 includes re-export penetration (PRD §5.4), so the chain walk must land
            // before L2 can claim the edge with a same-file name match.
            total += apply_reexport_chains(tx, scoped)?;
        }
    }
    total += apply_l5_with_candidates(tx, scoped)?;

    tx.execute_batch("DELETE FROM _edge_match;")?;
    Ok(total)
}

fn apply_level(tx: &Transaction, conf: f64, match_sql: &str) -> rusqlite::Result<usize> {
    tx.execute_batch("DELETE FROM _edge_match;")?;
    let inserted = tx.execute(
        &format!(
            "INSERT OR REPLACE INTO _edge_match(edge_id, sym_id, file_id, conf) {}",
            match_sql
        ),
        [],
    )?;
    if inserted == 0 {
        return Ok(0);
    }
    tx.execute(
        "UPDATE edges SET
             dst_symbol_id = m.sym_id,
             dst_file_id   = m.file_id,
             confidence    = ?1
         FROM _edge_match m
         WHERE edges.id = m.edge_id AND edges.dst_symbol_id IS NULL",
        params![conf],
    )?;
    Ok(inserted)
}

/// L1 continued: follow `pub use` re-export chains (PRD §5.4, up to 3 hops).
///
/// `L1_SQL` only looks one file deep, so a call through a module that merely re-exports a
/// symbol (`pub use crate::core::thing;`) never resolved. The chain is walked in Rust because
/// it is a variable-length path over `imports`, which SQLite cannot express without recursion
/// that the bundled build does not enable.
///
/// The old implementation loaded every import and every symbol into memory before walking.
/// That was fine for a full reindex, but the walk also runs on single-file edits, where a
/// handful of pending edges pulled 180k rows through HashMap inserts. All three maps are now
/// loaded on demand from indexes: aliases for the pending edges' own files (the only lookup
/// keys the start of a walk can produce), and re-export rows / symbols per BFS node. The
/// `ORDER BY id` clauses replicate the old full-scan order, so duplicate keys resolve to the
/// same winner (last row for `HashMap::insert` maps, first row for the `or_insert` symbol
/// map) and the walk's results are unchanged.
fn apply_reexport_chains(tx: &Transaction, scoped: bool) -> rusqlite::Result<usize> {
    const MAX_HOPS: usize = 3;

    // The pending set comes first: the maps below are only worth loading when there is at
    // least one unresolved bare call.
    let mut pending: Vec<(i64, i64, String)> = Vec::new();
    {
        let sql = with_scope(
            "SELECT e.id, e.src_file_id, e.dst_name_hint FROM edges e
              WHERE e.dst_symbol_id IS NULL AND e.source = 'ast' AND e.receiver_hint IS NULL{scope}",
            scoped,
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            pending.push(row?);
        }
    }
    if pending.is_empty() {
        return Ok(0);
    }

    // (file_id, local_alias) -> (imported_name, resolved_file_id), restricted to the files
    // that own a pending edge: `aliases.get(&(src_file, hint))` is the only read, and a
    // walk can only start from a pending edge's file. The driving set goes through a temp
    // table -- a full reconcile can name every file in the repo, which would blow past
    // SQLite's bound-parameter limit as an IN-list.
    let mut alias_files: Vec<i64> = pending.iter().map(|(_, f, _)| *f).collect();
    alias_files.sort_unstable();
    alias_files.dedup();
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _alias_files(file_id INTEGER PRIMARY KEY);
         DELETE FROM _alias_files;",
    )?;
    {
        let mut insert = tx.prepare("INSERT OR IGNORE INTO _alias_files(file_id) VALUES (?1)")?;
        for id in &alias_files {
            insert.execute(params![id])?;
        }
    }
    let mut aliases: HashMap<(i64, String), (String, i64)> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT i.file_id, i.local_alias, i.imported_name, i.resolved_file_id
               FROM _alias_files f
               JOIN imports i ON i.file_id = f.file_id
              WHERE i.resolved_file_id IS NOT NULL
                AND i.local_alias <> ''
                AND i.imported_name <> ''
                AND NOT (i.local_alias = '*' AND i.imported_name = '*')
              ORDER BY i.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (file_id, alias, imported, target) = row?;
            aliases.insert((file_id, alias), (imported, target));
        }
    }
    tx.execute_batch("DELETE FROM _alias_files;")?;

    // First symbol with (file_id, name) in rowid order, matching the old full-scan
    // `or_insert` map that kept the first row it met.
    let mut find_symbol =
        tx.prepare("SELECT id FROM symbols WHERE file_id = ?1 AND name = ?2 ORDER BY id LIMIT 1")?;
    // `pub use inner::orig as other` exposes `other` and resolves to `orig` in `target`.
    // `ORDER BY id ... LIMIT 1` with DESC keeps the *last* row for duplicate aliases, the
    // same winner the old map (built by overwriting inserts in scan order) produced.
    let mut find_reexport = tx.prepare(
        "SELECT imported_name, resolved_file_id FROM imports
          WHERE file_id = ?1 AND local_alias = ?2 AND is_reexport = 1
            AND imported_name <> '' AND resolved_file_id IS NOT NULL
          ORDER BY id DESC LIMIT 1",
    )?;
    // file_id -> target_file_ids for wildcard re-exports (`export * from ...`), in rowid
    // order like the old scan-built Vec.
    let mut find_star_reexports = tx.prepare(
        "SELECT resolved_file_id FROM imports
          WHERE file_id = ?1 AND is_reexport = 1
            AND local_alias = '*' AND imported_name = '*'
            AND resolved_file_id IS NOT NULL
          ORDER BY id",
    )?;

    let mut matched = 0usize;
    for (edge_id, src_file, hint) in pending {
        let Some((start_name, start_file)) = aliases.get(&(src_file, hint.clone())).cloned() else {
            continue;
        };
        let mut found = None;
        let mut queue: VecDeque<(i64, String, usize)> = VecDeque::new();
        let mut visited: HashSet<(i64, String)> = HashSet::new();
        visited.insert((start_file, start_name.clone()));
        queue.push_back((start_file, start_name, 0));

        while let Some((file, name, hop)) = queue.pop_front() {
            // A symbol hit ends the walk; the first match in rowid order wins, as before.
            if let Some(sym_id) = find_symbol
                .query_row(params![file, name], |r| r.get::<_, i64>(0))
                .optional()?
            {
                found = Some((sym_id, file));
                break;
            }
            // `hop` counts re-export edges already followed from the alias target, so a
            // node at `MAX_HOPS` may not expand further. The old `hop + 1 >= MAX_HOPS`
            // guard stopped one short: the 3-deep chain the doc comment and PRD §5.4
            // promise ("up to 3 hops") never resolved.
            if hop >= MAX_HOPS {
                continue;
            }
            if let Some((next_file, next_name)) = find_reexport
                .query_row(params![file, name], |r| {
                    Ok((r.get::<_, i64>(1)?, r.get::<_, String>(0)?))
                })
                .optional()?
            {
                if visited.insert((next_file, next_name.clone())) {
                    queue.push_back((next_file, next_name, hop + 1));
                }
            }
            {
                let rows = find_star_reexports.query_map(params![file], |r| r.get::<_, i64>(0))?;
                for next_file in rows {
                    let next_file = next_file?;
                    if visited.insert((next_file, name.clone())) {
                        queue.push_back((next_file, name.clone(), hop + 1));
                    }
                }
            }
        }
        if let Some((sym_id, sym_file)) = found {
            tx.execute(
                "INSERT OR REPLACE INTO _edge_match(edge_id, sym_id, file_id, conf)
                 VALUES (?1, ?2, ?3, 0.95)",
                params![edge_id, sym_id, sym_file],
            )?;
            matched += 1;
        }
    }

    if matched == 0 {
        return Ok(0);
    }
    tx.execute(
        "UPDATE edges SET
             dst_symbol_id = m.sym_id,
             dst_file_id   = m.file_id,
             confidence    = 0.95
          FROM _edge_match m
          WHERE edges.id = m.edge_id AND edges.dst_symbol_id IS NULL",
        [],
    )?;
    tx.execute_batch("DELETE FROM _edge_match;")?;
    Ok(matched)
}

/// L1: resolve through an explicit import whose module path maps to a known file.
///
/// The star branch is the include/`using namespace` form (both spell `imported_name='*'`,
/// `local_alias='*'`): a C/C++ translation unit sees *every* symbol of a file it includes, so
/// the callee name is matched against the resolved file's symbols directly. It is gated on
/// `receiver_hint IS NULL` because `store.connect()` depends on the receiver's type, which an
/// include cannot know -- those belong to L3.
const L1_SQL: &str = r#"
SELECT edge_id, sym_id, file_id, 0.95 FROM (
    SELECT e.id       AS edge_id,
           s.id       AS sym_id,
           s.file_id  AS file_id,
           ROW_NUMBER() OVER (
               PARTITION BY e.id
               ORDER BY CASE WHEN e.call_arity IS NOT NULL AND s.arity = e.call_arity THEN 0 ELSE 1 END,
                        s.id
           ) AS rn
    FROM edges e
    JOIN imports i
      ON i.file_id = e.src_file_id
     AND i.resolved_file_id IS NOT NULL
     AND (i.local_alias = e.dst_name_hint
          OR (i.local_alias = '*'
              AND i.imported_name = '*'
              AND e.receiver_hint IS NULL))
    JOIN symbols s
      ON s.file_id = i.resolved_file_id
     AND (s.name = i.imported_name
          OR (i.imported_name = '*' AND s.name = e.dst_name_hint))
    WHERE e.dst_symbol_id IS NULL AND e.source = 'ast'{scope}
) WHERE rn = 1
"#;

/// L2: bare call resolved to a same-file symbol, preferring an arity match.
///
/// Receiver calls are deliberately excluded. `receiver.name()` depends on the receiver's type,
/// which a same-file name match cannot know: `Vec::new()` was being resolved to whatever `new`
/// happened to live in the same file, and every `XConfig::default()` collapsed onto one
/// `default`. Those belong to L3 (receiver/type qualified) or stay unresolved.
const L2_SQL: &str = r#"
SELECT edge_id, sym_id, file_id, 0.90 FROM (
    SELECT e.id       AS edge_id,
           s.id       AS sym_id,
           e.src_file_id AS file_id,
           ROW_NUMBER() OVER (
               PARTITION BY e.id
               ORDER BY CASE WHEN e.call_arity IS NOT NULL AND s.arity = e.call_arity THEN 0 ELSE 1 END,
                        s.id
           ) AS rn
    FROM edges e
    JOIN symbols s
      ON s.file_id = e.src_file_id
     AND s.name = e.dst_name_hint
    WHERE e.dst_symbol_id IS NULL AND e.source = 'ast' AND e.receiver_hint IS NULL{scope}
) WHERE rn = 1
"#;

/// L3: receiver/type-qualified method resolution (`Store::save` style).
///
/// Two ways a receiver names a type:
///
/// 1. It *is* the type -- `SqliteStore::new()`, `AceError::Storage(..)`.
/// 2. It is a *variable* whose declared type is known -- `store.fts_search()`, where the
///    enclosing function takes `store: &mut SqliteStore` (recorded in `symbol_locals`).
///
/// Implemented in Rust with a `(name, ascii_lower_type_suffix) -> symbols` index rather than
/// a SQL `JOIN symbols s ON s.name = e.dst_name_hint`, which hits quadratic blowup on common
/// method names (`new`, `clone`, `from`, `default`) and evaluates `LOWER`/`substr`/`EXISTS`
/// for every pair. Matches the exact SQLite ASCII `LOWER()` semantics and tie-breaking order
/// `(arity match, s.id ASC)`.
fn apply_l3(tx: &Transaction, scoped: bool) -> rusqlite::Result<usize> {
    struct PendingEdge {
        id: i64,
        src_symbol_id: Option<i64>,
        dst_name: String,
        receiver: String,
        call_arity: Option<i64>,
    }

    let mut pending: Vec<PendingEdge> = Vec::new();
    {
        let sql = with_scope(
            "SELECT e.id, e.src_symbol_id, e.dst_name_hint, e.receiver_hint, e.call_arity
               FROM edges e
              WHERE e.dst_symbol_id IS NULL AND e.source = 'ast'
                AND e.receiver_hint IS NOT NULL{scope}",
            scoped,
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(PendingEdge {
                id: r.get(0)?,
                src_symbol_id: r.get(1)?,
                dst_name: r.get(2)?,
                receiver: r.get(3)?,
                call_arity: r.get(4)?,
            })
        })?;
        for row in rows {
            pending.push(row?);
        }
    }
    if pending.is_empty() {
        return Ok(0);
    }

    // Load `symbol_locals` entries relevant to the pending edges.
    let mut locals: HashMap<(i64, String), Vec<String>> = HashMap::new();
    if scoped {
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _l3_src_syms(sym_id INTEGER PRIMARY KEY);
             DELETE FROM _l3_src_syms;",
        )?;
        {
            let mut src_syms: Vec<i64> = pending.iter().filter_map(|e| e.src_symbol_id).collect();
            src_syms.sort_unstable();
            src_syms.dedup();
            let mut ins = tx.prepare("INSERT OR IGNORE INTO _l3_src_syms(sym_id) VALUES (?1)")?;
            for id in src_syms {
                ins.execute(params![id])?;
            }
        }
        let mut stmt = tx.prepare(
            "SELECT L.symbol_id, L.name, L.type_name
               FROM _l3_src_syms ss
               JOIN symbol_locals L ON L.symbol_id = ss.sym_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (sym_id, name, type_name) = row?;
            locals
                .entry((sym_id, name))
                .or_default()
                .push(type_name.to_ascii_lowercase());
        }
        drop(stmt);
        tx.execute_batch("DELETE FROM _l3_src_syms;")?;
    } else {
        let mut stmt = tx.prepare("SELECT symbol_id, name, type_name FROM symbol_locals")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (sym_id, name, type_name) = row?;
            locals
                .entry((sym_id, name))
                .or_default()
                .push(type_name.to_ascii_lowercase());
        }
    }

    // Collect the exact `dst_name -> {lower_type_suffix}` map requested by pending edges so
    // the symbol index only stores entries that can match an edge (and each name is stored
    // once rather than cloned into every key tuple).
    let mut needed: HashMap<String, HashSet<String>> = HashMap::new();
    for e in &pending {
        let entry = needed.entry(e.dst_name.clone()).or_default();
        entry.insert(e.receiver.to_ascii_lowercase());
        if let Some(src_sym) = e.src_symbol_id {
            if let Some(types) = locals.get(&(src_sym, e.receiver.clone())) {
                for t in types {
                    entry.insert(t.clone());
                }
            }
        }
    }

    type SuffixMap = HashMap<String, Vec<(i64, i64, Option<i64>)>>;
    let mut sym_index: HashMap<String, SuffixMap> = HashMap::with_capacity(needed.len());
    let mut index_symbol =
        |sym_id: i64, file_id: i64, name: String, qname: String, arity: Option<i64>| {
            let Some(wanted_suffixes) = needed.get(&name) else {
                return;
            };
            let q_lower = qname.to_ascii_lowercase();
            let n_lower = name.to_ascii_lowercase();
            // Match `q_lower == type || "::" || n_lower` or `q_lower` ending with `"::" || type || "::" || n_lower`.
            let suffix_len = n_lower.len() + 2;
            if q_lower.len() < suffix_len || !q_lower.ends_with(&n_lower) {
                return;
            }
            let prefix_end = q_lower.len() - n_lower.len();
            if !q_lower[..prefix_end].ends_with("::") {
                return;
            }
            let prefix = &q_lower[..prefix_end - 2];

            let mut add_match = |tail: &str| {
                if wanted_suffixes.contains(tail) {
                    sym_index
                        .entry(name.clone())
                        .or_default()
                        .entry(tail.to_string())
                        .or_default()
                        .push((sym_id, file_id, arity));
                }
            };
            // Full prefix (for `LOWER(qualified_name) = LOWER(type) || '::' || LOWER(name)`).
            add_match(prefix);
            // Every `::`-aligned suffix of `prefix` (for `'::' || LOWER(type) || '::' || LOWER(name)`).
            for (pos, _) in prefix.match_indices("::") {
                add_match(&prefix[pos + 2..]);
            }
        };

    if scoped {
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _l3_names(name TEXT PRIMARY KEY);
             DELETE FROM _l3_names;",
        )?;
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO _l3_names(name) VALUES (?1)")?;
            for name in needed.keys() {
                ins.execute(params![name])?;
            }
        }
        let mut stmt = tx.prepare(
            "SELECT s.id, s.file_id, s.name, s.qualified_name, s.arity
               FROM _l3_names n
               JOIN symbols s ON s.name = n.name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, file_id, name, qname, arity) = row?;
            index_symbol(id, file_id, name, qname, arity);
        }
        drop(stmt);
        tx.execute_batch("DELETE FROM _l3_names;")?;
    } else {
        let mut stmt =
            tx.prepare("SELECT id, file_id, name, qualified_name, arity FROM symbols")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, file_id, name, qname, arity) = row?;
            index_symbol(id, file_id, name, qname, arity);
        }
    }
    drop(needed);

    tx.execute_batch("DELETE FROM _edge_match;")?;
    let mut matched = 0usize;
    {
        let mut ins = tx.prepare_cached(
            "INSERT OR REPLACE INTO _edge_match(edge_id, sym_id, file_id, conf)
             VALUES (?1, ?2, ?3, 0.85)",
        )?;
        for e in &pending {
            let Some(by_suffix) = sym_index.get(e.dst_name.as_str()) else {
                continue;
            };
            let mut best: Option<((u8, i64), i64)> = None;
            let mut consider = |cands: &[(i64, i64, Option<i64>)]| {
                for &(sym_id, file_id, arity) in cands {
                    if e.src_symbol_id == Some(sym_id) {
                        continue;
                    }
                    let arity_rank = match (e.call_arity, arity) {
                        (Some(a), Some(b)) if a == b => 0u8,
                        _ => 1u8,
                    };
                    let key = (arity_rank, sym_id);
                    if best.is_none_or(|(cur, _)| key < cur) {
                        best = Some((key, file_id));
                    }
                }
            };

            let recv_lower = e.receiver.to_ascii_lowercase();
            if let Some(cands) = by_suffix.get(recv_lower.as_str()) {
                consider(cands);
            }
            if let Some(src_sym) = e.src_symbol_id {
                if let Some(types) = locals.get(&(src_sym, e.receiver.clone())) {
                    for t in types {
                        if let Some(cands) = by_suffix.get(t.as_str()) {
                            consider(cands);
                        }
                    }
                }
            }

            if let Some(((_, sym_id), file_id)) = best {
                ins.execute(params![e.id, sym_id, file_id])?;
                matched += 1;
            }
        }
    }

    if matched == 0 {
        return Ok(0);
    }
    tx.execute(
        "UPDATE edges SET
             dst_symbol_id = m.sym_id,
             dst_file_id   = m.file_id,
             confidence    = 0.85
         FROM _edge_match m
         WHERE edges.id = m.edge_id AND edges.dst_symbol_id IS NULL",
        [],
    )?;
    tx.execute_batch("DELETE FROM _edge_match;")?;
    Ok(matched)
}

/// L4: globally unique *public* name.
///
/// The PRD says "全仓唯一公开定义" and it matters: a private function that happens to share a
/// name with the callee is not reachable, and binding to it produced a graph edge that pointed
/// at something the caller could not have called. Only explicit `private` is excluded -- Rust
/// and TS/JS are explicit, while languages with no per-symbol export syntax (Python, Go, C)
/// record "unknown" and stay eligible, otherwise level 4 would resolve nothing for them.
///
/// The uniqueness count is over public symbols only, so a public definition with the same name
/// as three private ones is *not* ambiguous -- the private ones cannot be called anyway.
/// Receiver calls (`x.push()`, `text.map()`, `Math.round()`) are excluded: binding them to
/// whichever unrelated type happens to define the sole public method of that name creates
/// massive false graphs (measured on ZCodium: 49,653 / 51,528 resolved method calls were L4
/// false positives such as `text.map -> foundation.ts::map` and
/// `diagnostics.push -> JsonLineDecoder::push`). Receiver calls belong to L3.
const L4_SQL: &str = r#"
SELECT e.id, s.id, s.file_id, 0.75
FROM edges e
JOIN symbols s ON s.name = e.dst_name_hint
WHERE e.dst_symbol_id IS NULL AND e.source = 'ast'
  AND e.receiver_hint IS NULL
  AND s.visibility <> 'private'
  AND (SELECT COUNT(*) FROM symbols s2 WHERE s2.name = e.dst_name_hint
         AND s2.visibility <> 'private') = 1{scope}
"#;

/// L2 continued: bare calls that resolve at *package* scope instead of file scope.
///
/// A same-file name match is a false answer in Rust and TypeScript -- the callee needs an
/// `import`/`use`, which is level 1. But Go, Java and Python give a directory its own scope, so
/// a bare call to a symbol defined alongside the caller is real code, and calling it a
/// same-file-only rule missed every one of them.
fn apply_l2_package_scope(tx: &Transaction, scoped: bool) -> rusqlite::Result<usize> {
    tx.execute_batch("DELETE FROM _edge_match;")?;
    let sql = with_scope(
        "SELECT e.id, e.call_arity, sf.rel_path, s.id, s.file_id, s.arity, f.rel_path
           FROM edges e
           JOIN files sf ON sf.id = e.src_file_id
           JOIN symbols s
             ON s.name = e.dst_name_hint
            AND s.visibility <> 'private'
           JOIN files f ON f.id = s.file_id
          WHERE e.dst_symbol_id IS NULL AND e.source = 'ast' AND e.receiver_hint IS NULL
            AND sf.language IN ('go', 'java', 'python')
            AND f.language = sf.language
            AND f.id <> e.src_file_id{scope}
          ORDER BY e.id, s.id",
        scoped,
    );
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;

    // edge_id -> (arity_rank, sym_id, dst_file_id)
    let mut best: HashMap<i64, (u8, i64, i64)> = HashMap::new();
    for row in rows {
        let (edge_id, call_arity, src_path, sym_id, dst_file_id, sym_arity, dst_path) = row?;
        if parent_dir(&src_path) != parent_dir(&dst_path) {
            continue;
        }
        let arity_rank = match (call_arity, sym_arity) {
            (Some(a), Some(b)) if a == b => 0u8,
            _ => 1u8,
        };
        let cand = (arity_rank, sym_id, dst_file_id);
        match best.get(&edge_id) {
            Some(&cur) if (cur.0, cur.1) <= (cand.0, cand.1) => {}
            _ => {
                best.insert(edge_id, cand);
            }
        }
    }
    drop(stmt);

    if best.is_empty() {
        return Ok(0);
    }
    for (&edge_id, &(_, sym_id, dst_file_id)) in &best {
        tx.execute(
            "INSERT OR REPLACE INTO _edge_match(edge_id, sym_id, file_id, conf)
             VALUES (?1, ?2, ?3, 0.90)",
            params![edge_id, sym_id, dst_file_id],
        )?;
    }
    let updated = tx.execute(
        "UPDATE edges SET
             dst_symbol_id = m.sym_id,
             dst_file_id   = m.file_id,
             confidence    = 0.90
         FROM _edge_match m
         WHERE edges.id = m.edge_id AND edges.dst_symbol_id IS NULL",
        [],
    )?;
    tx.execute_batch("DELETE FROM _edge_match;")?;
    Ok(updated)
}

/// L5: ambiguous bare call (2..=15 same-name candidates), disambiguated by ranking.
///
/// PRD §5.4 ranks candidates by `(common directory prefix depth, arity match, public)` and
/// keeps the top 3. The ranking is computed in Rust because "common directory prefix depth"
/// is not expressible in SQL without string gymnastics, and the candidate set per edge is
/// small (capped at 15).
///
/// The top 3 are recorded in `edge_candidates` so an ambiguous call is inspectable instead
/// of silently collapsed onto one arbitrary definition. The edge itself is only bound when
/// rank 1 *strictly* beats rank 2 on the ranking key -- a tie means the ranking failed to
/// disambiguate, and binding anyway is how `Vec::new()` ended up pointing at
/// `EmbeddingClient::new`. Ties stay unresolved.
fn apply_l5_with_candidates(tx: &Transaction, scoped: bool) -> rusqlite::Result<usize> {
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _l5_pick(
             edge_id INTEGER PRIMARY KEY,
             sym_id  INTEGER NOT NULL,
             file_id INTEGER NOT NULL
         );
         DELETE FROM _l5_pick;",
    )?;
    // Clearing the whole candidate table would drop the recorded alternatives of every
    // ambiguous call outside the scope, and those edges are not re-examined in this pass --
    // the ambiguity would silently stop being inspectable.
    if scoped {
        tx.execute(
            "DELETE FROM edge_candidates WHERE edge_id IN (SELECT edge_id FROM _edge_scope)",
            [],
        )?;
    } else {
        tx.execute("DELETE FROM edge_candidates", [])?;
    }

    struct Candidate {
        sym_id: i64,
        file_id: i64,
        path: String,
        arity: Option<i64>,
        is_public: bool,
    }

    let sql = with_scope(
        "SELECT e.id, sf.rel_path, e.call_arity,
                s.id, s.file_id, cf.rel_path, s.arity, s.visibility
           FROM edges e
           JOIN files sf ON sf.id = e.src_file_id
           JOIN symbols s ON s.name = e.dst_name_hint
           JOIN files cf ON cf.id = s.file_id
          WHERE e.dst_symbol_id IS NULL AND e.source = 'ast' AND e.receiver_hint IS NULL
            AND (SELECT COUNT(*) FROM symbols s2 WHERE s2.name = e.dst_name_hint) BETWEEN 2 AND 15{scope}
          ORDER BY e.id, s.id",
        scoped,
    );
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            Candidate {
                sym_id: r.get(3)?,
                file_id: r.get(4)?,
                path: r.get(5)?,
                arity: r.get(6)?,
                is_public: r.get::<_, String>(7)? == "public",
            },
        ))
    })?;

    // Stream rows ordered by `edge_id`, processing one group at a time so we never buffer
    // every ambiguous edge and up to 15 candidates (with cloned path strings) in memory at once.
    let flush_group = |edge_id: i64,
                       src_path: String,
                       call_arity: Option<i64>,
                       cands: Vec<Candidate>,
                       ins_cand: &mut rusqlite::Statement<'_>,
                       ins_pick: &mut rusqlite::Statement<'_>|
     -> rusqlite::Result<()> {
        // PRD §5.4 ordering: common directory prefix depth, then arity match, then public.
        let mut ranked: Vec<((usize, u8, u8), Candidate)> = cands
            .into_iter()
            .map(|c| {
                let arity_match =
                    matches!((call_arity, c.arity), (Some(a), Some(b)) if a == b) as u8;
                let key = (
                    common_dir_depth(&src_path, &c.path),
                    arity_match,
                    c.is_public as u8,
                );
                (key, c)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.sym_id.cmp(&b.1.sym_id)));

        // Record the top 3 so ambiguity stays inspectable downstream.
        for (i, (key, c)) in ranked.iter().take(3).enumerate() {
            ins_cand.execute(params![
                edge_id,
                i as i64 + 1,
                c.sym_id,
                key.0 as i64,
                key.1 as i64,
                key.2 as i64
            ])?;
        }

        let dominated = match (ranked.first(), ranked.get(1)) {
            (Some((top_key, _)), Some((next_key, _))) => top_key > next_key,
            // L5 only sees 2..=15 by name, but the count predates receiver filtering.
            (Some(_), None) => true,
            (None, _) => false,
        };
        if dominated {
            let top = &ranked[0].1;
            ins_pick.execute(params![edge_id, top.sym_id, top.file_id])?;
        }
        Ok(())
    };

    let mut ins_cand = tx.prepare_cached(
        "INSERT OR REPLACE INTO edge_candidates
             (edge_id, rank, symbol_id, dir_depth, arity_match, is_public)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut ins_pick = tx.prepare_cached(
        "INSERT OR REPLACE INTO _l5_pick(edge_id, sym_id, file_id) VALUES (?1, ?2, ?3)",
    )?;
    let mut current: Option<(i64, String, Option<i64>, Vec<Candidate>)> = None;
    for row in rows {
        let (edge_id, src_path, call_arity, cand) = row?;
        match current.as_mut() {
            Some((id, _, _, list)) if *id == edge_id => list.push(cand),
            Some(_) => {
                let (prev_id, prev_path, prev_arity, prev_cands) = current
                    .replace((edge_id, src_path, call_arity, vec![cand]))
                    .unwrap_or((0, String::new(), None, Vec::new()));
                flush_group(
                    prev_id,
                    prev_path,
                    prev_arity,
                    prev_cands,
                    &mut ins_cand,
                    &mut ins_pick,
                )?;
            }
            None => current = Some((edge_id, src_path, call_arity, vec![cand])),
        }
    }
    if let Some((prev_id, prev_path, prev_arity, prev_cands)) = current {
        flush_group(
            prev_id,
            prev_path,
            prev_arity,
            prev_cands,
            &mut ins_cand,
            &mut ins_pick,
        )?;
    }
    drop(ins_cand);
    drop(ins_pick);
    drop(stmt);

    let resolved = tx.execute(
        "UPDATE edges SET
             dst_symbol_id = m.sym_id,
             dst_file_id   = m.file_id,
             confidence    = 0.40
         FROM _l5_pick m
         WHERE edges.id = m.edge_id AND edges.dst_symbol_id IS NULL",
        [],
    )?;

    tx.execute_batch("DELETE FROM _l5_pick;")?;
    Ok(resolved)
}

/// Number of leading path segments two repo-relative files share. `src/a/x.rs` and
/// `src/a/y.rs` share 2 (`src`, `a`).
fn common_dir_depth(a: &str, b: &str) -> usize {
    let sa: Vec<&str> = a.split('/').collect();
    let sb: Vec<&str> = b.split('/').collect();
    // Exclude the file name itself from both sides.
    let n = sa.len().saturating_sub(1).min(sb.len().saturating_sub(1));
    sa.iter()
        .take(n)
        .zip(sb.iter())
        .take_while(|(x, y)| x == y)
        .count()
}
