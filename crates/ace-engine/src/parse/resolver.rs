use crate::parse::import_maps::ImportMaps;
use rusqlite::{params, Transaction};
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
    resolve_edges_in_tx_scoped(tx, false, None)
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
///
/// `workspace_root` feeds the config-file import maps (tsconfig/Cargo.toml/go.mod, PRD
/// §5.19): `None` skips that layer, which is what the in-memory test databases do.
pub fn resolve_edges_in_tx_scoped(
    tx: &Transaction,
    scoped: bool,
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
    // resolvable.
    resolve_imports(tx, workspace_root)?;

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
    for (conf, sql) in [
        (0.95f64, L1_SQL),
        (0.90f64, L2_SQL),
        (0.85f64, L3_SQL),
        (0.75f64, L4_SQL),
    ] {
        total += apply_level(tx, conf, &with_scope(sql, scoped))?;
        if conf == 0.90 {
            // Level 2 also covers the caller's package (same directory in Go/Java/Python).
            // This has to run before level 4, otherwise the global-unique rule resolves the
            // same edge first and the package match can never be reached.
            total += apply_l2_package_scope(tx, scoped)?;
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
fn apply_reexport_chains(tx: &Transaction, scoped: bool) -> rusqlite::Result<usize> {
    const MAX_HOPS: usize = 3;

    // The pending set comes first: this function loads every import and every symbol into
    // memory, which is only worth paying for when there is at least one unresolved bare call.
    // A scoped pass usually has none, and then the maps are pure overhead.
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

    // (file_id, local_alias) -> (imported_name, resolved_file_id)
    let mut aliases: HashMap<(i64, String), (String, i64)> = HashMap::new();
    // (file_id, exported_name) -> (target_file_id, upstream_name) for named re-exports
    let mut reexports: HashMap<(i64, String), (i64, String)> = HashMap::new();
    // file_id -> target_file_ids for wildcard re-exports (`export * from ...`)
    let mut star_reexports: HashMap<i64, Vec<i64>> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT file_id, local_alias, imported_name, resolved_file_id, is_reexport
               FROM imports
              WHERE resolved_file_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)? == 1,
            ))
        })?;
        for row in rows {
            let (file_id, alias, imported, target, is_reexport) = row?;
            if alias.is_empty() || imported.is_empty() {
                continue;
            }
            if is_reexport && alias == "*" && imported == "*" {
                star_reexports.entry(file_id).or_default().push(target);
                continue;
            }
            aliases.insert((file_id, alias.clone()), (imported.clone(), target));
            if is_reexport {
                // `pub use inner::orig as other` exposes `other` and resolves to `orig` in `target`.
                reexports.insert((file_id, alias), (target, imported));
            }
        }
    }

    let mut symbols: HashMap<(i64, String), (i64, i64)> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT file_id, name, id FROM symbols")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (file_id, name, sym_id) = row?;
            symbols.entry((file_id, name)).or_insert((sym_id, file_id));
        }
    }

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
            if let Some(sym) = symbols.get(&(file, name.clone())) {
                found = Some(*sym);
                break;
            }
            if hop + 1 >= MAX_HOPS {
                continue;
            }
            if let Some((next_file, next_name)) = reexports.get(&(file, name.clone())) {
                if visited.insert((*next_file, next_name.clone())) {
                    queue.push_back((*next_file, next_name.clone(), hop + 1));
                }
            }
            if let Some(targets) = star_reexports.get(&file) {
                for &next_file in targets {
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
/// 1. It *is* the type -- `SqliteStore::new()`, `AceError::Storage(..)`. This is what the
///    level used to match, and it is the minority of real calls.
/// 2. It is a *variable* whose declared type is known -- `store.fts_search()`, where the
///    enclosing function takes `store: &mut SqliteStore`. `symbol_locals` carries the
///    parameter types, so the join can go through them.
///
/// Without (2) the level resolved 9.6% of method calls: receivers are almost always
/// variables (`store`, `tx`, `stmt`, `out`, `row`), never type names.
const L3_SQL: &str = r#"
SELECT edge_id, sym_id, file_id, 0.85 FROM (
    SELECT e.id      AS edge_id,
           s.id      AS sym_id,
           s.file_id AS file_id,
           ROW_NUMBER() OVER (
               PARTITION BY e.id
               ORDER BY CASE WHEN e.call_arity IS NOT NULL AND s.arity = e.call_arity THEN 0 ELSE 1 END,
                        CASE WHEN L.type_name IS NOT NULL THEN 0 ELSE 1 END,
                        s.id
           ) AS rn
    FROM edges e
    JOIN symbols s
      ON s.name = e.dst_name_hint
     AND (
            LOWER(s.qualified_name) = LOWER(e.receiver_hint) || '::' || LOWER(e.dst_name_hint)
         OR LOWER(s.qualified_name) LIKE '%::' || LOWER(e.receiver_hint) || '::' || LOWER(e.dst_name_hint)
         OR EXISTS (
                SELECT 1 FROM symbol_locals L
                WHERE L.symbol_id = e.src_symbol_id
                  AND L.name = e.receiver_hint
                  AND (
                      LOWER(s.qualified_name) = LOWER(L.type_name) || '::' || LOWER(e.dst_name_hint)
                   OR LOWER(s.qualified_name) LIKE '%::' || LOWER(L.type_name) || '::' || LOWER(e.dst_name_hint)
                  )
            )
         )
    LEFT JOIN symbol_locals L
      ON L.symbol_id = e.src_symbol_id AND L.name = e.receiver_hint
    WHERE e.dst_symbol_id IS NULL AND e.source = 'ast' AND e.receiver_hint IS NOT NULL
      -- A receiver call that resolves to its own enclosing symbol is a mismatched receiver,
      -- not recursion (`self.foo()` has no receiver by the time it reaches here).
      AND (e.src_symbol_id IS NULL OR s.id <> e.src_symbol_id){scope}
) WHERE rn = 1
"#;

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
const L4_SQL: &str = r#"
SELECT e.id, s.id, s.file_id, 0.75
FROM edges e
JOIN symbols s ON s.name = e.dst_name_hint
WHERE e.dst_symbol_id IS NULL AND e.source = 'ast'
  AND s.visibility <> 'private'
  AND (SELECT COUNT(*) FROM symbols s2 WHERE s2.name = e.dst_name_hint
         AND s2.visibility <> 'private') = 1
  -- See L3: a receiver call cannot be a self-call, because `self.x()` arrives with no receiver.
  AND (e.receiver_hint IS NULL OR e.src_symbol_id IS NULL OR s.id <> e.src_symbol_id){scope}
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

    // Rows arrive ordered by edge id, so a running group keeps each edge's candidates together.
    let mut grouped: Vec<(i64, String, Option<i64>, Vec<Candidate>)> = Vec::new();
    for row in rows {
        let (edge_id, src_path, call_arity, cand) = row?;
        match grouped.last_mut() {
            Some((id, _, _, list)) if *id == edge_id => list.push(cand),
            _ => grouped.push((edge_id, src_path, call_arity, vec![cand])),
        }
    }
    drop(stmt);

    let mut resolved = 0usize;
    for (edge_id, src_path, call_arity, cands) in grouped {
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
            tx.execute(
                "INSERT OR REPLACE INTO edge_candidates
                     (edge_id, rank, symbol_id, dir_depth, arity_match, is_public)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    edge_id,
                    i as i64 + 1,
                    c.sym_id,
                    key.0 as i64,
                    key.1 as i64,
                    key.2 as i64
                ],
            )?;
        }

        let dominated = match (ranked.first(), ranked.get(1)) {
            (Some((top_key, _)), Some((next_key, _))) => top_key > next_key,
            // L5 only sees 2..=15 by name, but the count predates receiver filtering.
            (Some(_), None) => true,
            (None, _) => false,
        };
        if !dominated {
            continue;
        }
        let top = &ranked[0].1;
        tx.execute(
            "INSERT OR REPLACE INTO _l5_pick(edge_id, sym_id, file_id) VALUES (?1, ?2, ?3)",
            params![edge_id, top.sym_id, top.file_id],
        )?;
    }

    resolved += tx.execute(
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

/// Resolves `imports.resolved_file_id` by turning a module specifier into a repo-relative path.
fn resolve_imports(
    tx: &Transaction,
    workspace_root: Option<&Path>,
) -> rusqlite::Result<usize> {
    let mut stmt = tx.prepare(
        "SELECT i.id, i.raw_specifier, i.imported_name, f.rel_path
           FROM imports i
           JOIN files f ON f.id = i.file_id
          WHERE i.resolved_file_id IS NULL",
    )?;
    let pending: Vec<(i64, String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .flatten()
        .collect();
    drop(stmt);

    if pending.is_empty() {
        return Ok(0);
    }

    let mut fstmt = tx.prepare("SELECT rel_path FROM files WHERE status = 'ready'")?;
    let files: Vec<String> = fstmt.query_map([], |r| r.get(0))?.flatten().collect();
    drop(fstmt);

    let layout = CrateLayout::build(&files);
    let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
    // PRD §5.19: tsconfig/Cargo.toml/go.mod mappings are consulted before the layout
    // heuristic; both live under the same "exists in the index" constraint, so a config
    // hit can never point outside the indexed files.
    let mut maps = workspace_root.map(ImportMaps::new);

    let mut resolved = 0usize;
    for (id, raw, imported, importer) in pending {
        let target = maps
            .as_mut()
            .and_then(|m| m.resolve(&importer, &raw, &existing))
            .or_else(|| layout.resolve(&importer, &raw, &imported, &existing));
        let Some(target) = target else {
            continue;
        };
        let fid: Option<i64> = tx
            .query_row("SELECT id FROM files WHERE rel_path = ?1", params![target], |r| r.get(0))
            .ok();
        if let Some(fid) = fid {
            tx.execute(
                "UPDATE imports SET resolved_file_id = ?1 WHERE id = ?2",
                params![fid, id],
            )?;
            resolved += 1;
        }
    }
    Ok(resolved)
}

pub(crate) fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// Maps crate/package names to source directories so cross-crate imports
/// (`ace_engine::storage::sqlite::SqliteStore`) resolve to `crates/ace-engine/src/...`.
struct CrateLayout {
    roots: HashMap<String, String>,
}

impl CrateLayout {
    fn build(files: &[String]) -> Self {
        let mut roots: HashMap<String, String> = HashMap::new();
        for rel in files {
            if let Some(idx) = rel.find("/src/") {
                let prefix = &rel[..idx];
                let name = prefix.rsplit('/').next().unwrap_or(prefix);
                let key = normalize_crate_name(name);
                roots.entry(key).or_insert_with(|| format!("{}/src", prefix));
            } else if rel.starts_with("src/") {
                roots.entry(String::new()).or_insert_with(|| "src".to_string());
            }
        }
        Self { roots }
    }

    fn src_dir_of(&self, importer: &str) -> String {
        if let Some(idx) = importer.find("/src/") {
            format!("{}/src", &importer[..idx])
        } else if importer.starts_with("src/") {
            "src".to_string()
        } else {
            String::new()
        }
    }

    fn resolve(
        &self,
        importer: &str,
        raw: &str,
        imported: &str,
        existing: &HashSet<&str>,
    ) -> Option<String> {
        let spec = raw.trim().trim_end_matches(';').trim();
        let spec = spec.trim_start_matches("pub ").trim();
        if spec.is_empty() || spec == "*" || spec.starts_with('<') {
            return None;
        }

        // A C/C++ `#include` specifier carries its own extension ("engine/store.h"), so it is
        // a repo path, not a module name. No other language we parse produces a dotted last
        // segment (JS/TS specs are extensionless, Rust uses `::`, Python dots sit between
        // package names), so this branch is include-only without a language flag.
        if spec.rsplit('/').next().is_some_and(|seg| seg.contains('.')) {
            return resolve_include_path(importer, spec, existing);
        }

        let mut bases: Vec<String> = Vec::new();
        let rest: String;

        if let Some(r) = spec.strip_prefix("crate::") {
            bases.push(self.src_dir_of(importer));
            rest = r.to_string();
        } else if spec.starts_with("super::") || spec.starts_with("self::") {
            let mut dir = parent_dir(importer);
            let mut r = spec;
            while let Some(x) = r.strip_prefix("super::") {
                dir = parent_dir(&dir);
                r = x;
            }
            let r = r.strip_prefix("self::").unwrap_or(r);
            bases.push(dir);
            rest = r.to_string();
        } else {
            let first_end = spec
                .find("::")
                .or_else(|| spec.find('/'))
                .or_else(|| spec.find('.'));
            let (first, remainder) = match first_end {
                Some(i) => (&spec[..i], spec[i..].trim_start_matches([':', '/', '.'])),
                None => (spec, ""),
            };
            if let Some(root) = self.roots.get(&normalize_crate_name(first)) {
                bases.push(root.clone());
                rest = remainder.to_string();
            } else {
                let root = self.roots.get("")?;
                bases.push(root.clone());
                rest = spec.to_string();
            }
        }

        if rest.is_empty() {
            return None;
        }

        let segments: Vec<String> = rest
            .split([':', '/', '.'])
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        if segments.is_empty() {
            return None;
        }

        let mut segment_variants: Vec<Vec<String>> = vec![segments.clone()];
        if segments.len() > 1 {
            let mut trimmed = segments.clone();
            trimmed.pop();
            if !segment_variants.contains(&trimmed) {
                segment_variants.push(trimmed);
            }
        }
        // Python-style `from pkg.sub import module`: the imported name may itself be the
        // module file, so try it as an extra path segment. Only for lowercase names --
        // uppercase names are types/symbols, and treating them as files yields false edges.
        let looks_like_module = !imported.is_empty()
            && !imported.contains([':', '/', '.'])
            && imported.chars().next().is_some_and(|c| c.is_lowercase())
            && segments.last().map(|s| s.as_str()) != Some(imported);
        if looks_like_module {
            let mut with_imported = segments.clone();
            with_imported.push(imported.to_string());
            if !segment_variants.contains(&with_imported) {
                segment_variants.push(with_imported);
            }
        }

        let mut prefix_variants = bases.clone();
        prefix_variants.push(String::new());

        for prefix in &prefix_variants {
            for segs in &segment_variants {
                for cand in module_candidates(prefix, segs) {
                    if existing.contains(cand.as_str()) {
                        return Some(cand);
                    }
                }
            }
        }
        // Fallback: suffix match (Python/JS projects whose root is not `src/`).
        for prefix in &prefix_variants {
            for segs in &segment_variants {
                if segs.len() < 2 {
                    continue;
                }
                for cand in module_candidates(prefix, segs) {
                    let suffix = format!("/{}", cand.trim_start_matches('/'));
                    if let Some(hit) = existing.iter().find(|rel| rel.ends_with(&suffix)) {
                        return Some((*hit).to_string());
                    }
                }
            }
        }
        None
    }
}

pub(crate) fn normalize_crate_name(name: &str) -> String {
    name.replace('-', "_").to_ascii_lowercase()
}

/// Resolves an `#include` specifier to a repo-relative file.
///
/// A quoted include is searched against the including file's directory first -- that is the
/// compiler's actual lookup order -- then the repo root and the two conventional include
/// roots. System includes (`<...>`) lose the bracket at extraction and simply miss the
/// earlier bases, which is also the compiler's order. The trailing suffix match covers repos
/// whose headers sit deeper than either base (`cpp/include/...` while sources live in
/// `cpp/src/...`).
fn resolve_include_path(
    importer: &str,
    spec: &str,
    existing: &HashSet<&str>,
) -> Option<String> {
    let importer_dir = parent_dir(importer);
    for base in [importer_dir.as_str(), "", "include", "src"] {
        let joined = if base.is_empty() {
            spec.to_string()
        } else {
            format!("{}/{}", base, spec)
        };
        let Some(cand) = normalize_repo_path(&joined) else {
            continue;
        };
        if existing.contains(cand.as_str()) {
            return Some(cand);
        }
    }
    let suffix = format!("/{}", spec);
    existing
        .iter()
        .find(|rel| rel.ends_with(&suffix))
        .map(|rel| (*rel).to_string())
}

/// Collapses `.` and `..` segments: `src/app/../engine/store.h` compares equal to the
/// walker's normalised `src/engine/store.h`. `..` past the root escapes the workspace, which
/// can never match an indexed path, so it yields `None` rather than a `-prefixed guess.
fn normalize_repo_path(path: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            _ => out.push(seg),
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("/"))
    }
}

pub(crate) fn module_candidates(prefix: &str, segments: &[String]) -> Vec<String> {
    let rel = segments.join("/");
    let joined = if prefix.is_empty() {
        rel
    } else {
        format!("{}/{}", prefix.trim_end_matches('/'), rel)
    };
    let mut out = Vec::with_capacity(10);
    for ext in [".rs", ".py", ".ts", ".tsx", ".js", ".mjs"] {
        out.push(format!("{}{}", joined, ext));
    }
    for idx in ["/mod.rs", "/__init__.py", "/index.ts", "/index.js"] {
        out.push(format!("{}{}", joined, idx));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_candidates_cover_module_and_item_forms() {
        let segs = vec!["storage".to_string(), "sqlite".to_string()];
        let cands = module_candidates("crates/ace-engine/src", &segs);
        assert!(cands.contains(&"crates/ace-engine/src/storage/sqlite.rs".to_string()));
        assert!(cands.contains(&"crates/ace-engine/src/storage/sqlite/mod.rs".to_string()));
    }

    #[test]
    fn test_crate_layout_maps_package_names_to_src_dirs() {
        let files = vec![
            "crates/ace-core/src/config.rs".to_string(),
            "crates/ace-engine/src/storage/sqlite.rs".to_string(),
            "src/main.rs".to_string(),
        ];
        let layout = CrateLayout::build(&files);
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
        let files = vec![
            "crates/ace-core/src/config.rs".to_string(),
            "crates/ace-engine/src/storage/sqlite.rs".to_string(),
            "crates/ace-engine/src/parse/ast.rs".to_string(),
        ];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(&files);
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
        let files = vec![
            "crates/ace-engine/src/parse/ast.rs".to_string(),
            "crates/ace-engine/src/parse/tokenizer.rs".to_string(),
        ];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(&files);
        let hit = layout.resolve(
            "crates/ace-engine/src/parse/ast.rs",
            "crate::parse::tokenizer::pretokenize_text",
            "pretokenize_text",
            &existing,
        );
        assert_eq!(hit.as_deref(), Some("crates/ace-engine/src/parse/tokenizer.rs"));
    }

    #[test]
    fn test_resolve_external_crate_is_skipped() {
        let files = vec!["crates/ace-engine/src/parse/ast.rs".to_string()];
        let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
        let layout = CrateLayout::build(&files);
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
    use super::*;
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
        assert_eq!(total, 4, "exactly four edges are resolvable in this fixture");
    }

    #[test]
    fn test_resolution_does_not_reference_outer_columns_in_order_by() {
        // Regression guard for the bundled SQLite limitation: every level's ORDER BY must
        // only reference columns of its own query level. If a statement regresses, this
        // fails with "no such column" instead of silently breaking `index`.
        let mut store = fixture();
        let tx = store.conn_mut().transaction().unwrap();
        // The scoped form joins this temp table; both forms have to prepare.
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS _edge_scope(edge_id INTEGER PRIMARY KEY);")
            .unwrap();
        for (conf, sql) in [
            (0.95, L1_SQL),
            (0.90, L2_SQL),
            (0.85, L3_SQL),
            (0.75, L4_SQL),
        ] {
            for scoped in [false, true] {
                let stmt = format!("EXPLAIN {}", with_scope(sql, scoped));
                tx.prepare(&stmt).unwrap_or_else(|e| {
                    panic!("level {} (scoped={}) failed to prepare: {}", conf, scoped, e)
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
        assert_eq!(common_dir_depth("crates/ace-engine/src/x.rs", "crates/ace-core/src/y.rs"), 1);
        assert_eq!(common_dir_depth("src/x.rs", "lib/y.rs"), 0);
        assert_eq!(common_dir_depth("x.rs", "x.rs"), 0, "file names do not count");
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
        store.conn().execute(
            "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (2,'shared','b::shared','fn','private','private',1,1,0,0)",
            [],
        ).unwrap();
        store.conn().execute(
            "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (3,'shared','c::shared','fn','pub shared','public',1,1,0,0)",
            [],
        ).unwrap();
        // Only a private definition exists.
        store.conn().execute(
            "INSERT INTO symbols(file_id, name, qualified_name, kind, signature, visibility,
                                 start_line, end_line, start_byte, end_byte)
             VALUES (2,'secluded','b::secluded','fn','private','private',1,1,0,0)",
            [],
        ).unwrap();

        let edge = |hint: &str| {
            store.conn().execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (1, NULL, NULL, NULL, ?1, NULL, NULL, 'calls', 1, 0.0, 'ast')",
                params![hint],
            ).unwrap();
        };
        edge("shared");
        edge("secluded");

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let row = store.conn().query_row(
            "SELECT dst_name_hint, confidence FROM edges ORDER BY call_line",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)),
        ).unwrap();
        assert_eq!(row.0, "shared");

        // One public definition between two files: unique, so level 4 binds it...
        assert_eq!(row.1, 0.75, "public + unique -> L4");
        // ...and the second edge, which only had private candidates, stays unresolved.
        let (conf, sym): (f64, Option<String>) = store.conn().query_row(
            "SELECT e.confidence, s.name FROM edges e
               LEFT JOIN symbols s ON s.id = e.dst_symbol_id
              WHERE e.dst_name_hint = 'secluded'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert!(conf == 0.0 && sym.is_none(), "a private-only name must not resolve");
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
            store.conn().execute(
                "INSERT INTO symbols(file_id,
                    name, qualified_name, kind, signature, visibility,
                    start_line, end_line, start_byte, end_byte)
                 VALUES (?1, ?2, ?2, 'fn', ?2, ?3, 1, 1, 0, 0)",
                params![file, name, vis],
            ).unwrap();
        };
        sym(2, "package_local", "unknown");
        sym(3, "other_package", "unknown");
        // A real Rust extractor marks a non-`pub` symbol private, which is exactly why the
        // language gate matters: without `use`, this callee is not reachable.
        sym(5, "rust_needs_use", "private");

        let edge = |file: i64, hint: &str| {
            store.conn().execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                                   dst_name_hint, receiver_hint, call_arity, edge_kind,
                                   call_line, confidence, source)
                 VALUES (?1, NULL, NULL, NULL, ?2, NULL, NULL,
                         'calls', 1, 0.0, 'ast')",
                params![file, hint],
            ).unwrap();
        };
        edge(1, "package_local");
        edge(1, "other_package");
        edge(4, "rust_needs_use");

        let tx = store.conn_mut().transaction().unwrap();
        resolve_edges_in_tx(&tx).unwrap();
        tx.commit().unwrap();

        let (conf, dst_file): (f64, Option<i64>) = store.conn().query_row(
            "SELECT confidence, dst_file_id FROM edges
              WHERE dst_name_hint = 'package_local'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(conf, 0.90, "same-package bare call must resolve at 0.90");
        assert_eq!(dst_file, Some(2), "L2 package match must point dst_file_id at the callee file");

                // A private definition in another file cannot be called, so nothing in the cascade
        // touches it.
        let rust_conf: f64 = store.conn().query_row(
            "SELECT MAX(confidence) FROM edges WHERE dst_name_hint = 'rust_needs_use'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(
            rust_conf, 0.0,
            "a Rust same-directory call without an import must not resolve"
        );

        // A different directory is not the same package, so level 2 does not fire -- the
        // global-unique rule is the only thing left, and that binds at 0.75.
        let other_conf: f64 = store.conn().query_row(
            "SELECT MAX(confidence) FROM edges WHERE dst_name_hint = 'other_package'",
            [],
            |r| r.get(0),
        ).unwrap();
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
            resolve_edges_in_tx_scoped(&tx, false, Some(&ws)).unwrap();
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
}

/// PRD §5.4 (audit 5.7): `#include` is C/C++'s import form, and it is a *star* import -- the
/// whole included file's names enter scope. These tests pin the two halves that were missing
/// before: the specifier resolves to a repo file (with `..` normalised), and the bare call
/// then resolves through L1 instead of falling through to L2/L4/L5 guesses.
#[cfg(test)]
mod include_tests {
    use super::*;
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
            .query_row("SELECT resolved_file_id FROM imports WHERE file_id = 1", [], |r| r.get(0))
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
            .query_row("SELECT confidence FROM edges WHERE id = 1", [], |r| r.get(0))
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
            .query_row("SELECT resolved_file_id FROM imports WHERE file_id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(target, 2, "src/app/util.h outranks include/util.h for a quoted include");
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
            .query_row("SELECT resolved_file_id FROM imports WHERE file_id = 1", [], |r| r.get(0))
            .ok();
        assert_eq!(target, None, "`..` past the root must not match anything");
    }
}

#[cfg(test)]
mod reexport_tests {
    use super::*;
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
        assert!(resolved_loop.is_none(), "a cycle with no definition must stay unresolved");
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
    use super::*;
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
        let conf: f64 = store.conn().query_row(
            "SELECT confidence FROM edges WHERE id = 100",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_ne!(conf, 0.90, "sibling dirs pkg/alpha and pkg/beta must not match at L2");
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
        let dst: Option<i64> = store.conn().query_row(
            "SELECT dst_symbol_id FROM edges WHERE id = 100",
            [],
            |r| r.get(0),
        ).unwrap();
        assert!(dst.is_none(), "receiver 'Store' must not substring-match 'BackupStore::save'");
    }
}
