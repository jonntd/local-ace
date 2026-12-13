use crate::parse::import_maps::ImportMaps;
use rusqlite::{params, Transaction};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Resolves `imports.resolved_file_id` by turning a module specifier into a repo-relative path.
pub(super) fn resolve_imports(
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
pub(super) struct CrateLayout {
    pub(super) roots: HashMap<String, String>,
}

impl CrateLayout {
    pub(super) fn build(files: &[String]) -> Self {
        let mut roots: HashMap<String, String> = HashMap::new();
        for rel in files {
            if let Some(idx) = rel.find("/src/") {
                let prefix = &rel[..idx];
                let name = prefix.rsplit('/').next().unwrap_or(prefix);
                let key = normalize_crate_name(name);
                roots
                    .entry(key)
                    .or_insert_with(|| format!("{}/src", prefix));
            } else if rel.starts_with("src/") {
                roots
                    .entry(String::new())
                    .or_insert_with(|| "src".to_string());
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
fn resolve_include_path(importer: &str, spec: &str, existing: &HashSet<&str>) -> Option<String> {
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
