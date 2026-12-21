use crate::parse::import_maps::ImportMaps;
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Resolves `imports.resolved_file_id` by turning a module specifier into a repo-relative path.
///
/// Returns the number of imports resolved plus the *file ids* whose imports were resolved in
/// this pass. The ids feed `sync_import_edges`: a file whose import became resolvable gains a
/// new valid (file, target, kind) group, so its file-level edge has to be created even though
/// the file itself never changed.
pub(super) fn resolve_imports(
    tx: &Transaction,
    workspace_root: Option<&Path>,
) -> rusqlite::Result<(usize, Vec<i64>)> {
    let mut stmt = tx.prepare(
        "SELECT i.id, i.file_id, i.raw_specifier, i.imported_name, f.rel_path
           FROM imports i
           JOIN files f ON f.id = i.file_id
          WHERE i.resolved_file_id IS NULL",
    )?;
    let pending: Vec<(i64, i64, String, String, String)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    if pending.is_empty() {
        return Ok((0, Vec::new()));
    }

    let mut fstmt = tx.prepare("SELECT rel_path FROM files WHERE status = 'ready'")?;
    let files: Vec<String> = fstmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(fstmt);

    let layout = CrateLayout::build(files.iter().map(|s| s.as_str()));
    let existing: HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
    // PRD §5.19: tsconfig/Cargo.toml/go.mod mappings are consulted before the layout
    // heuristic; both live under the same "exists in the index" constraint, so a config
    // hit can never point outside the indexed files.
    let mut maps = workspace_root.map(ImportMaps::new);

    let mut resolved = 0usize;
    let mut touched_files: Vec<i64> = Vec::new();
    for (id, file_id, raw, imported, importer) in pending {
        let target = if is_relative_js_spec(&importer, &raw) {
            // Node resolves a relative specifier only against the importing directory. The
            // layout heuristic below anchors it at a crate root instead, which would bind a
            // missing `./util` to some unrelated same-named file elsewhere in the repo.
            resolve_relative_js(&importer, &raw, &existing)
        } else {
            maps.as_mut()
                .and_then(|m| m.resolve(&importer, &raw, &existing))
                .or_else(|| layout.resolve(&importer, &raw, &imported, &existing))
        };
        let Some(target) = target else {
            continue;
        };
        let fid: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE rel_path = ?1",
                params![target],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(fid) = fid {
            tx.execute(
                "UPDATE imports SET resolved_file_id = ?1 WHERE id = ?2",
                params![fid, id],
            )?;
            resolved += 1;
            touched_files.push(file_id);
        }
    }
    Ok((resolved, touched_files))
}

/// Projects resolved `imports` rows into file-to-file `edges` so the file graph sees the
/// full PRD §7.3 edge domain: `imports` weigh 0.7, `reexports` 1.2. The edges are derived
/// data, so this is a repair, not a rewrite: a pair whose import stopped resolving loses
/// its edge, and a pair without an edge gains one. One edge per (file, target, kind) —
/// ten `use` statements against the same file are one coupling, not a 7.0 weight.
///
/// `source = 'import'` keeps these rows out of every L1–L5 binding query, which all filter
/// `source = 'ast'`: a module specifier must never be matched against symbol names, and a
/// file-level edge has no symbol to bind.
///
/// `scoped` restricts the repair to `changed` (rewritten or deleted files) plus
/// `reimported` (files whose imports `resolve_imports` resolved this pass). An import edge
/// can only gain or lose validity through an `imports` row of its *own* file, and those
/// rows change exactly there, so repairing the rest is a no-op by construction. The
/// unscoped variant is kept for full reconciles: `edges` carries no index on `source`, so
/// an unfiltered repair scans the whole table — measured at ~60% of a single-file
/// reconcile on a 3.9M-edge corpus (30k files), all of it spent re-verifying untouched
/// edges.
pub(super) fn sync_import_edges(
    tx: &Transaction,
    scoped: bool,
    changed: &[i64],
    reimported: &[i64],
) -> rusqlite::Result<usize> {
    if scoped {
        // Drive the repair through a temp table rather than an IN-list: a full reconcile's
        // scope can name every file in the repo, which walks past SQLite's bound-parameter
        // limit, and the table keeps the planner on `idx_edges_src_file` instead of a scan.
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _sync_files(file_id INTEGER PRIMARY KEY);
             DELETE FROM _sync_files;",
        )?;
        let mut stmt = tx.prepare("INSERT OR IGNORE INTO _sync_files(file_id) VALUES (?1)")?;
        for id in changed.iter().chain(reimported) {
            stmt.execute(params![id])?;
        }
        drop(stmt);
        tx.execute(
            "DELETE FROM edges
              WHERE rowid IN (
                  SELECT e.rowid
                    FROM _sync_files s
                    JOIN edges e ON e.src_file_id = s.file_id
                   WHERE e.source = 'import'
                     AND NOT EXISTS (
                         SELECT 1 FROM imports i
                          WHERE i.file_id = e.src_file_id
                            AND i.resolved_file_id = e.dst_file_id
                            AND i.is_reexport = (e.edge_kind = 'reexports')))",
            [],
        )?;
        // A target file that was deleted nulls `dst_file_id` through the FK cascade, but
        // the importer's own file did not change and its import may not resolve anywhere
        // else, so that file never enters `_sync_files` above. Without this pass the edge
        // stays as an orphan row forever and an incremental index stops matching a cold
        // one (a valid import edge always has a target, so NULL means exactly this case).
        tx.execute(
            "DELETE FROM edges WHERE source = 'import' AND dst_file_id IS NULL",
            [],
        )?;
        let inserted = tx.execute(
            "INSERT INTO edges(src_file_id, dst_file_id, dst_name_hint, edge_kind, call_line, confidence, source)
             SELECT g.file_id, g.target, g.spec, g.kind, g.line, 1.0, 'import'
               FROM (
                    SELECT i.file_id AS file_id,
                           i.resolved_file_id AS target,
                           CASE WHEN i.is_reexport = 1 THEN 'reexports' ELSE 'imports' END AS kind,
                           MIN(i.raw_specifier) AS spec,
                           MIN(i.line) AS line
                      FROM imports i
                      JOIN _sync_files s ON s.file_id = i.file_id
                     WHERE i.resolved_file_id IS NOT NULL
                       AND i.file_id <> i.resolved_file_id
                     GROUP BY 1, 2, 3
               ) g
              WHERE NOT EXISTS (
                    SELECT 1 FROM edges e
                     WHERE e.source = 'import'
                       AND e.src_file_id = g.file_id
                       AND e.dst_file_id = g.target
                       AND e.edge_kind = g.kind)",
            [],
        )?;
        tx.execute_batch("DELETE FROM _sync_files;")?;
        Ok(inserted)
    } else {
        tx.execute(
            "DELETE FROM edges
              WHERE source = 'import'
                AND NOT EXISTS (
                    SELECT 1 FROM imports i
                     WHERE i.file_id = edges.src_file_id
                       AND i.resolved_file_id = edges.dst_file_id
                       AND i.is_reexport = (edges.edge_kind = 'reexports'))",
            [],
        )?;
        let inserted = tx.execute(
            "INSERT INTO edges(src_file_id, dst_file_id, dst_name_hint, edge_kind, call_line, confidence, source)
             SELECT g.file_id, g.target, g.spec, g.kind, g.line, 1.0, 'import'
               FROM (
                    SELECT i.file_id AS file_id,
                           i.resolved_file_id AS target,
                           CASE WHEN i.is_reexport = 1 THEN 'reexports' ELSE 'imports' END AS kind,
                           MIN(i.raw_specifier) AS spec,
                           MIN(i.line) AS line
                      FROM imports i
                     WHERE i.resolved_file_id IS NOT NULL
                       AND i.file_id <> i.resolved_file_id
                     GROUP BY 1, 2, 3
               ) g
              WHERE NOT EXISTS (
                    SELECT 1 FROM edges e
                     WHERE e.source = 'import'
                       AND e.src_file_id = g.file_id
                       AND e.dst_file_id = g.target
                       AND e.edge_kind = g.kind)",
            [],
        )?;
        Ok(inserted)
    }
}

pub(crate) fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// True for the Rust files whose module *is* their directory: children of
/// `a/b/mod.rs` (and a crate's `lib.rs`/`main.rs`) are declared in the same
/// directory as the file, while children of a leaf `a/b.rs` live in `a/b/`.
fn is_mod_layout_file(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(""),
        "mod.rs" | "lib.rs" | "main.rs"
    )
}

/// Directory holding the importing module's child modules. Leaf file
/// `a/b/c.rs` (module `a::b::c`) declares children in `a/b/c/`; the module
/// root `a/b/mod.rs` declares them in `a/b/`.
fn children_dir(importer: &str) -> String {
    if is_mod_layout_file(importer) {
        return parent_dir(importer);
    }
    let file = importer.rsplit('/').next().unwrap_or(importer);
    let stem = file.strip_suffix(".rs").unwrap_or(file);
    let parent = parent_dir(importer);
    if parent.is_empty() {
        stem.to_string()
    } else {
        format!("{}/{}", parent, stem)
    }
}

/// Exact probe (no suffix fallback) of one base with the full segment path and
/// its trimmed variant -- shared by the uniform-path pass; the last segment is
/// the imported item, so the module file is the path without it.
fn probe_exact(base: &str, segments: &[String], existing: &HashSet<&str>) -> Option<String> {
    let mut variants: Vec<Vec<String>> = vec![segments.to_vec()];
    if segments.len() > 1 {
        let mut trimmed = segments.to_vec();
        trimmed.pop();
        variants.push(trimmed);
    }
    for segs in &variants {
        for cand in module_candidates(base, segs) {
            if existing.contains(cand.as_str()) {
                return Some(cand);
            }
        }
    }
    None
}

/// True for C/C++ source and header files -- the only importers whose specifiers are
/// include paths (`#include "engine/store.h"`). See `CrateLayout::resolve` for why the
/// include branch is gated on this.
pub(crate) fn is_c_cpp_file(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp"
    )
}

/// Picks the deterministic winner among files sharing a suffix. `HashSet` iteration
/// order is randomized per process, so a bare `find(ends_with(..))` picked a different
/// target between runs and the resolved import edges moved with it. Prefer the shortest
/// path (fewest components = closest to the repo root), ties broken lexicographically.
///
/// The lookup is a hash probe, not a scan: every caller passes a suffix with a leading
/// `/` (see the two call sites below), so `rel.ends_with(suffix)` holds exactly when the
/// suffix was cut from `rel` at a `/` boundary. `CrateLayout::build` precomputes the
/// winner for every such cut -- scanning all indexed files per probe was ~2 s of pure
/// `ends_with` at 30k files once a few thousand permanently-unresolvable imports (std,
/// npm) retried on every reconcile.
fn pick_by_suffix<'a>(winners: &HashMap<&'a str, &'a str>, suffix: &str) -> Option<&'a str> {
    winners.get(suffix).copied()
}

/// Maps crate/package names to source directories so cross-crate imports
/// (`ace_engine::storage::sqlite::SqliteStore`) resolve to `crates/ace-engine/src/...`.
pub(super) struct CrateLayout<'a> {
    pub(super) roots: HashMap<String, String>,
    /// Winner per '/'-anchored path suffix, feeding `pick_by_suffix`. Built from the
    /// same file list as `roots`, so the two views can never disagree.
    suffix_winners: HashMap<&'a str, &'a str>,
}

impl<'a> CrateLayout<'a> {
    pub(super) fn build(paths: impl Iterator<Item = &'a str>) -> CrateLayout<'a> {
        let mut roots: HashMap<String, String> = HashMap::new();
        let mut suffix_winners: HashMap<&str, &str> = HashMap::new();
        for rel in paths {
            if let Some(idx) = rel.find("/src/") {
                let prefix = &rel[..idx];
                let name = prefix.rsplit('/').next().unwrap_or(prefix);
                let key = normalize_crate_name(name);
                let root = format!("{}/src", prefix);
                // Two crates can share a directory basename (`a/foo/src`, `z/foo/src`).
                // `or_insert_with` kept whichever path the query yielded first, so a cold
                // build and an incremental reconcile could resolve `foo::...` to different
                // files. Same rule as `suffix_winners`: shortest path, then lexicographic.
                let better = match roots.get(&key) {
                    None => true,
                    Some(cur) => {
                        (root.split('/').count(), root.as_str())
                            < (cur.split('/').count(), cur.as_str())
                    }
                };
                if better {
                    roots.insert(key, root);
                }
            } else if rel.starts_with("src/") {
                roots
                    .entry(String::new())
                    .or_insert_with(|| "src".to_string());
            }
            let comps = rel.split('/').count();
            for (i, c) in rel.char_indices() {
                if c != '/' {
                    continue;
                }
                let suffix = &rel[i..];
                let better = match suffix_winners.get(suffix) {
                    None => true,
                    Some(cur) => (comps, rel) < (cur.split('/').count(), *cur),
                };
                if better {
                    suffix_winners.insert(suffix, rel);
                }
            }
        }
        CrateLayout {
            roots,
            suffix_winners,
        }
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

    pub(super) fn resolve(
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

        // A C/C++ `#include` specifier carries its own extension ("engine/store.h"), so it
        // is a repo path, not a module name. The dotted-last-segment test alone also
        // captured every *other* dotted spec -- Python's `from pkg.sub import x` stores
        // "pkg.sub" -- and routing those into include lookup made them permanently
        // unresolvable: include lookup probes no extensions, so "pkg.sub" can never match
        // a file. Only C/C++ importers take this branch.
        if is_c_cpp_file(importer) && spec.rsplit('/').next().is_some_and(|seg| seg.contains('.')) {
            return resolve_include_path(importer, spec, existing, &self.suffix_winners);
        }

        // Python relative imports (`from .helper import run`, `from ..utils import parse`)
        // are anchored at the importer's directory, not at the crate/repo root.
        if importer.ends_with(".py") && spec.starts_with('.') {
            let dot_count = spec.bytes().take_while(|&b| b == b'.').count();
            let tail = &spec[dot_count..];
            let mut dir = parent_dir(importer);
            for _ in 1..dot_count {
                if dir.is_empty() {
                    return None;
                }
                dir = parent_dir(&dir);
            }
            let mut segs: Vec<String> = tail
                .split('.')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            let mut candidates: Vec<String> = Vec::new();
            if segs.is_empty() && !imported.is_empty() && imported != "*" {
                segs.push(imported.to_string());
            } else if !segs.is_empty()
                && !imported.is_empty()
                && imported != "*"
                && imported.chars().next().is_some_and(|c| c.is_lowercase())
                && segs.last().map(|s| s.as_str()) != Some(imported)
            {
                let mut with_imp = segs.clone();
                with_imp.push(imported.to_string());
                candidates.extend(module_candidates(&dir, &with_imp));
            }
            candidates.extend(module_candidates(&dir, &segs));
            if segs.len() > 1 {
                let mut trimmed = segs;
                trimmed.pop();
                candidates.extend(module_candidates(&dir, &trimmed));
            }
            if candidates.is_empty() && !dir.is_empty() {
                candidates.push(format!("{}/__init__.py", dir));
            }
            for cand in candidates {
                if existing.contains(cand.as_str()) {
                    return Some(cand);
                }
            }
            return None;
        }

        let mut bases: Vec<String> = Vec::new();
        let rest: String;
        // Set only by the `super::` arm: `use super::Sym` names a member of the
        // parent module, which lives in the parent module's *file* -- there is no
        // child directory to probe, so neither the exact nor the suffix pass can
        // find it. Checked last, and only when the rest names no nested module.
        let mut module_file_fallback: Option<String> = None;

        if let Some(r) = spec.strip_prefix("crate::") {
            bases.push(self.src_dir_of(importer));
            rest = r.to_string();
        } else if let Some(r) = spec.strip_prefix("self::") {
            // `self::x` names a child of the importing module itself: its
            // children dir, not the parent dir the old code probed.
            bases.push(children_dir(importer));
            rest = r.to_string();
        } else if let Some(r) = spec.strip_prefix("super::") {
            // `super` names the parent module, whose children live in the
            // parent's children dir. For a leaf importer `a/b/c.rs` that is
            // `a/b` -- plain parent_dir, no walk; for a module root `a/b/mod.rs`
            // it is `a`, one dir further up. The old code walked once per
            // `super::` *including the first*, which for leaf files -- every
            // file in this repo -- probed one directory too high: 0 of 56 such
            // rows ever resolved.
            let mut dir = if is_mod_layout_file(importer) {
                parent_dir(&parent_dir(importer))
            } else {
                parent_dir(importer)
            };
            // The arm's `strip_prefix` above already consumed the first
            // `super::` (walk-free); every iteration here is one *additional*
            // `super::` and walks exactly one level.
            let mut r = r;
            while let Some(x) = r.strip_prefix("super::") {
                dir = parent_dir(&dir);
                r = x;
            }
            let stripped = r.strip_prefix("self::").unwrap_or(r);
            bases.push(dir.clone());
            if !stripped.contains("::") {
                module_file_fallback = Some(format!("{}.rs", dir));
            }
            rest = stripped.to_string();
        } else {
            // Rust 2018 uniform paths: `use imports::x` inside
            // `parse/resolver.rs` names the child module in the importer's own
            // children dir -- a base no other pass tries. An external crate
            // never matches a local file, so the probe is free; JS bare imports
            // are npm packages, never local paths, hence the `.rs` gate.
            if importer.ends_with(".rs") && !spec.contains(['/', '.']) {
                let segs: Vec<String> = spec
                    .split("::")
                    .filter(|s| !s.is_empty() && *s != "*")
                    .map(|s| s.to_string())
                    .collect();
                if !segs.is_empty() {
                    if let Some(hit) = probe_exact(&children_dir(importer), &segs, existing) {
                        return Some(hit);
                    }
                }
            }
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
            } else if let Some(root) = self.roots.get("") {
                bases.push(root.clone());
                rest = spec.to_string();
            } else {
                // No `src/` root in this repo. Returning here used to skip the suffix
                // fallback below -- the very code that exists for "projects whose root
                // is not `src/`" -- so every such import came back unresolved. Fall
                // through with the whole spec; the unprefixed candidates are tried by
                // the exact and suffix passes.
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
                    if let Some(hit) = pick_by_suffix(&self.suffix_winners, &suffix) {
                        return Some(hit.to_string());
                    }
                }
            }
        }
        // `use super::Sym` (any case: `SqliteStore` or `pool_and_normalize`)
        // imports a member of the parent module, whose home is the parent
        // module's FILE (`<dir>.rs`, `<dir>/mod.rs`, or `<dir>/lib.rs`/`main.rs`)
        // -- not a child directory.
        if let Some(module_file) = module_file_fallback {
            if existing.contains(module_file.as_str()) {
                return Some(module_file);
            }
            if let Some(dir) = module_file.strip_suffix(".rs") {
                for suffix in ["mod.rs", "lib.rs", "main.rs"] {
                    let alt = format!("{}/{}", dir, suffix);
                    if existing.contains(alt.as_str()) {
                        return Some(alt);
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
fn resolve_include_path<'a>(
    importer: &str,
    spec: &str,
    existing: &HashSet<&str>,
    winners: &HashMap<&'a str, &'a str>,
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
    pick_by_suffix(winners, &suffix).map(str::to_string)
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

/// Extensions probed for a JS/TS module specifier, in TypeScript's own resolution order.
/// `.cjs`/`.json` complete the CommonJS side (`require('./config.json')`); an exact hit on
/// the specifier itself is checked before any of these.
pub(crate) const JS_EXTS: [&str; 8] = [
    ".ts", ".tsx", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".json",
];
/// Index-file names probed when a specifier names a directory (`require('./lib')`).
pub(crate) const JS_INDEXES: [&str; 7] = [
    "/index.ts",
    "/index.tsx",
    "/index.js",
    "/index.jsx",
    "/index.mjs",
    "/index.cjs",
    "/index.json",
];

/// Probes a repo-relative JS/TS module path: the exact file, each extension, then each
/// index-file name if the path names a directory.
pub(crate) fn probe_js_path(rel: &str, existing: &HashSet<&str>) -> Option<String> {
    if rel.is_empty() {
        return None;
    }
    if existing.contains(rel) {
        return Some(rel.to_string());
    }
    for ext in JS_EXTS {
        let cand = format!("{}{}", rel, ext);
        if existing.contains(cand.as_str()) {
            return Some(cand);
        }
    }
    for index in JS_INDEXES {
        let cand = format!("{}{}", rel, index);
        if existing.contains(cand.as_str()) {
            return Some(cand);
        }
    }
    None
}

/// Resolves a relative JS/TS specifier (`./util`, `../lib`) against the requiring file's
/// directory, which is Node's rule and the one `require('./x')` depends on.
///
/// `CrateLayout` anchors every specifier at a crate root, so a sibling module in a nested
/// directory never resolved -- `require('./util')` from `src/app/main.js` could only match
/// `src/util.*`, never `src/app/util.*`.
pub(super) fn resolve_relative_js(
    importer: &str,
    spec: &str,
    existing: &HashSet<&str>,
) -> Option<String> {
    if !is_relative_js_spec(importer, spec) {
        return None;
    }
    let joined = format!("{}/{}", parent_dir(importer), spec.trim());
    let cand = normalize_repo_path(&joined)?;
    probe_js_path(&cand, existing)
}

/// Whether the specifier is a JS/TS module path relative to the importing file.
fn is_relative_js_spec(importer: &str, spec: &str) -> bool {
    let spec = spec.trim();
    is_js_ts_file(importer) && (spec.starts_with("./") || spec.starts_with("../"))
}

fn is_js_ts_file(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx"
    )
}
