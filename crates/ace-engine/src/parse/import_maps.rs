//! Config-file import maps (PRD §5.19): tsconfig.json `paths`, Cargo.toml crate names and
//! go.mod module prefixes, consulted BEFORE the directory-layout heuristic in `resolver.rs`.
//!
//! Every failure mode is silent on purpose (PRD A6: 解析失败或文件不存在 → 静默回退
//! `CrateLayout`): a hand-edited tsconfig with a trailing comma, a `go.mod` dialect we do
//! not model, or a missing file must degrade to the pre-A6 behavior instead of failing the
//! index run. Nothing here panics and nothing here writes; the only I/O is reading the
//! config files themselves, cached per directory so the per-import cost after the first
//! lookup in a directory is a hash hit.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use crate::parse::resolver::{module_candidates, normalize_crate_name, parent_dir, probe_js_path};

/// (alias pattern, target patterns); either side may contain at most one `*`.
type TsEntries = Vec<(String, Vec<String>)>;

/// One tsconfig/jsconfig alias table: `compilerOptions.paths` anchored at `baseUrl` or, in
/// its absence, at the directory of the file that declared the paths (the TS 4.1+ rule).
struct TsPaths {
    /// Repo-relative path prefix every target is resolved against.
    anchor: String,
    /// Whether `baseUrl` was set; bare non-relative specifiers only resolve against the
    /// anchor when it is a real baseUrl, never against the tsconfig's own directory.
    has_base_url: bool,
    /// (alias pattern, target patterns); either side may contain at most one `*`.
    entries: TsEntries,
}

/// The crate names and workspace members one Cargo.toml contributes.
struct CargoDoc {
    /// Normalized (`-` → `_`) `[lib] name`, falling back to `[package] name`.
    names: Vec<String>,
    /// Raw `[workspace].members` entries; plain paths or a `crates/*` style glob.
    members: Vec<String>,
}

pub struct ImportMaps {
    root: std::path::PathBuf,
    /// Config dir → parsed tsconfig (`None` caches "missing or unparseable here").
    ts_by_dir: HashMap<String, Option<Arc<TsPaths>>>,
    /// Importer dir → the nearest ancestor tsconfig that applies to it.
    ts_choice: HashMap<String, Option<Arc<TsPaths>>>,
    /// Config dir → parsed Cargo.toml.
    cargo_by_dir: HashMap<String, Option<Arc<CargoDoc>>>,
    /// Importer dir → crate name → src dir, workspace members included.
    cargo_names: HashMap<String, Arc<HashMap<String, String>>>,
    /// Config dir → go.mod module prefix.
    go_by_dir: HashMap<String, Option<Arc<String>>>,
    /// Importer dir → nearest go.mod as (module prefix, module dir), both repo-relative.
    go_nearest: HashMap<String, Option<Arc<(String, String)>>>,
    /// Go package dir → the file picked to represent it (first query wins, cached).
    go_pkg_file: HashMap<String, Option<String>>,
}

impl ImportMaps {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            ts_by_dir: HashMap::new(),
            ts_choice: HashMap::new(),
            cargo_by_dir: HashMap::new(),
            cargo_names: HashMap::new(),
            go_by_dir: HashMap::new(),
            go_nearest: HashMap::new(),
            go_pkg_file: HashMap::new(),
        }
    }

    /// Resolves one import specifier via the config files; `None` means "not mine" and the
    /// caller falls back to the `CrateLayout` heuristic.
    pub fn resolve(
        &mut self,
        importer: &str,
        raw: &str,
        existing: &HashSet<&str>,
    ) -> Option<String> {
        let spec = raw.trim().trim_end_matches(';').trim();
        let spec = spec.trim_matches(['"', '\'']);
        if spec.is_empty() || spec == "*" || spec.starts_with('<') {
            return None;
        }
        let dir = parent_dir(importer);
        match importer.rsplit('.').next().unwrap_or("") {
            "go" => self.resolve_go(&dir, spec, existing),
            "rs" => self.resolve_rust(&dir, spec, existing),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => self.resolve_ts(&dir, spec, existing),
            _ => None,
        }
    }

    fn resolve_ts(
        &mut self,
        importer_dir: &str,
        spec: &str,
        existing: &HashSet<&str>,
    ) -> Option<String> {
        // Relative specifiers are layout territory: tsconfig `paths` never applies to them.
        if spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/') {
            return None;
        }
        let cfg = self.tsconfig_for(importer_dir)?;
        for (alias, targets) in &cfg.entries {
            for target in targets {
                let Some(mapped) = apply_alias(alias, target, spec) else {
                    continue;
                };
                // Targets are written as "./packages/*/src" as often as "src/*"; the repo
                // path has no leading "./", so normalize before probing the index.
                let joined = normalize_rel(&join_rel(&cfg.anchor, &mapped));
                if let Some(hit) = probe_js_path(&joined, existing) {
                    return Some(hit);
                }
            }
        }
        // Classic `baseUrl` behavior: a bare non-relative specifier resolves against it.
        if cfg.has_base_url {
            let joined = normalize_rel(&join_rel(&cfg.anchor, spec));
            if let Some(hit) = probe_js_path(&joined, existing) {
                return Some(hit);
            }
        }
        None
    }

    fn resolve_rust(
        &mut self,
        importer_dir: &str,
        spec: &str,
        existing: &HashSet<&str>,
    ) -> Option<String> {
        // Positional paths carry no crate name for the Cargo manifest to confirm.
        if spec.starts_with("crate::") || spec.starts_with("self::") || spec.starts_with("super::")
        {
            return None;
        }
        // A bare crate name carries no module path; the pre-A6 resolver leaves those
        // unresolved and this layer must not start inventing crate-root answers.
        let (first, rest) = spec.split_once("::")?;
        let names = self.cargo_names_for(importer_dir);
        let src = names.get(&normalize_crate_name(first))?;
        let segs: Vec<String> = rest
            .split("::")
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if segs.is_empty() {
            return None;
        }
        let mut variants = vec![segs.clone()];
        if segs.len() > 1 {
            variants.push(segs[..segs.len() - 1].to_vec());
        }
        for segs in &variants {
            for cand in module_candidates(src, segs) {
                if existing.contains(cand.as_str()) {
                    return Some(cand);
                }
            }
        }
        None
    }

    fn resolve_go(
        &mut self,
        importer_dir: &str,
        spec: &str,
        existing: &HashSet<&str>,
    ) -> Option<String> {
        let module = self.go_module_for(importer_dir)?;
        let (prefix, mod_dir) = module.as_ref();
        let pkg_dir = if let Some(rest) = spec.strip_prefix(&format!("{}/", prefix.as_str())) {
            join_rel(mod_dir, rest)
        } else if spec == prefix.as_str() {
            mod_dir.clone()
        } else {
            // Std or a foreign module: not this workspace's to map.
            return None;
        };
        self.go_package_file(&pkg_dir, existing)
    }

    fn tsconfig_for(&mut self, importer_dir: &str) -> Option<Arc<TsPaths>> {
        if let Some(v) = self.ts_choice.get(importer_dir) {
            return v.clone();
        }
        let mut found = None;
        for anc in ancestor_dirs(importer_dir) {
            if let Some(cfg) = self.read_tsconfig(&anc) {
                found = Some(cfg);
                break;
            }
        }
        self.ts_choice
            .insert(importer_dir.to_string(), found.clone());
        found
    }

    fn read_tsconfig(&mut self, dir: &str) -> Option<Arc<TsPaths>> {
        if let Some(v) = self.ts_by_dir.get(dir) {
            return v.clone();
        }
        let mut parsed = None;
        for name in ["tsconfig.json", "jsconfig.json"] {
            let path = self.root.join(join_rel(dir, name));
            if path.is_file() {
                parsed = self.parse_tsconfig_file(&path, dir, 0).map(Arc::new);
                if parsed.is_some() {
                    break;
                }
            }
        }
        self.ts_by_dir.insert(dir.to_string(), parsed.clone());
        parsed
    }

    /// Reads one tsconfig/jsconfig file, following `extends` (relative refs only, depth
    /// capped so a cyclic chain cannot loop) and merging with child-takes-precedence.
    fn parse_tsconfig_file(
        &self,
        path: &Path,
        declaring_dir: &str,
        depth: usize,
    ) -> Option<TsPaths> {
        if depth > 8 {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
        let co = v.get("compilerOptions");

        let mut base_url: Option<(String, String)> = co
            .and_then(|c| c.get("baseUrl"))
            .and_then(|b| b.as_str())
            .map(|b| (b.to_string(), declaring_dir.to_string()));
        let mut paths: Option<(TsEntries, String)> = co
            .and_then(|c| c.get("paths"))
            .and_then(parse_ts_paths)
            .map(|entries| (entries, declaring_dir.to_string()));

        if let Some(ext) = v
            .get("extends")
            .and_then(json_str_or_first)
            .filter(|e| e.starts_with('.'))
        {
            let rel = normalize_rel(&join_rel(declaring_dir, &ext));
            let rel = if rel.ends_with(".json") {
                rel
            } else {
                format!("{}.json", rel)
            };
            let parent_dir_of = parent_dir(&rel);
            if let Some(parent) =
                self.parse_tsconfig_file(&self.root.join(&rel), &parent_dir_of, depth + 1)
            {
                if base_url.is_none() && parent.has_base_url {
                    // The parent's anchor is already resolved repo-relative; reuse it as
                    // the merged baseUrl.
                    base_url = Some((parent.anchor.clone(), String::new()));
                }
                if paths.is_none() {
                    // Preserve the parent's resolved anchor across multi-level `extends` chains;
                    // replacing it with `parent_dir_of` shifts grandparent `paths` into the
                    // intermediate config's directory.
                    paths = Some((parent.entries.clone(), parent.anchor.clone()));
                }
            }
        }

        let has_base_url = base_url.is_some();
        let anchor = match &base_url {
            Some((b, d)) => normalize_rel(&join_rel(d, b)),
            None => paths.as_ref().map(|(_, d)| d.clone())?,
        };
        let entries = paths.map(|(e, _)| e).unwrap_or_default();
        if entries.is_empty() && !has_base_url {
            return None;
        }
        Some(TsPaths {
            anchor,
            has_base_url,
            entries,
        })
    }

    fn cargo_names_for(&mut self, importer_dir: &str) -> Arc<HashMap<String, String>> {
        if let Some(m) = self.cargo_names.get(importer_dir) {
            return m.clone();
        }
        let mut map: HashMap<String, String> = HashMap::new();
        for anc in ancestor_dirs(importer_dir) {
            let Some(doc) = self.read_cargo_toml(&anc) else {
                continue;
            };
            // Nearest manifest wins: ancestors are walked upward and `entry` keeps the
            // first inserter, so a same-named local crate shadows a workspace sibling.
            for n in &doc.names {
                map.entry(n.clone())
                    .or_insert_with(|| join_rel(&anc, "src"));
            }
            for member in &doc.members {
                for member_dir in expand_member_globs(&self.root, member) {
                    if let Some(mdoc) = self.read_cargo_toml(&member_dir) {
                        for n in &mdoc.names {
                            map.entry(n.clone())
                                .or_insert_with(|| join_rel(&member_dir, "src"));
                        }
                    }
                }
            }
        }
        let arc = Arc::new(map);
        self.cargo_names
            .insert(importer_dir.to_string(), arc.clone());
        arc
    }

    fn read_cargo_toml(&mut self, dir: &str) -> Option<Arc<CargoDoc>> {
        if let Some(v) = self.cargo_by_dir.get(dir) {
            return v.clone();
        }
        let parsed = (|| {
            let text = std::fs::read_to_string(self.root.join(join_rel(dir, "Cargo.toml"))).ok()?;
            let v: toml::Value = text.parse().ok()?;
            let lib_name = v
                .get("lib")
                .and_then(|l| l.get("name"))
                .and_then(|n| n.as_str());
            let pkg_name = v
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str());
            let members: Vec<String> = v
                .get("workspace")
                .and_then(|w| w.get("members"))
                .and_then(|m| m.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let names = lib_name
                .or(pkg_name)
                .map(|n| vec![normalize_crate_name(n)])
                .unwrap_or_default();
            // A workspace-only manifest (our own root) carries members but no name.
            if names.is_empty() && members.is_empty() {
                return None;
            }
            Some(CargoDoc { names, members })
        })()
        .map(Arc::new);
        self.cargo_by_dir.insert(dir.to_string(), parsed.clone());
        parsed
    }

    fn go_module_for(&mut self, importer_dir: &str) -> Option<Arc<(String, String)>> {
        if let Some(v) = self.go_nearest.get(importer_dir) {
            return v.clone();
        }
        let mut found = None;
        for anc in ancestor_dirs(importer_dir) {
            if let Some(prefix) = self.read_go_mod(&anc) {
                found = Some(Arc::new((prefix.as_ref().clone(), anc)));
                break;
            }
        }
        self.go_nearest
            .insert(importer_dir.to_string(), found.clone());
        found
    }

    fn read_go_mod(&mut self, dir: &str) -> Option<Arc<String>> {
        if let Some(v) = self.go_by_dir.get(dir) {
            return v.clone();
        }
        let parsed = std::fs::read_to_string(self.root.join(join_rel(dir, "go.mod")))
            .ok()
            .and_then(|t| parse_go_module(&t))
            .map(Arc::new);
        self.go_by_dir.insert(dir.to_string(), parsed.clone());
        parsed
    }

    /// Picks the file that represents a Go package in the import table: the conventional
    /// `<dir>/<stem>.go` first, then the lexicographically first `.go` file in the dir.
    /// A Go import binds to a package (a directory), not a file; every file of the package
    /// carries its symbols, so the choice only has to be deterministic, not canonical.
    fn go_package_file(&mut self, pkg_dir: &str, existing: &HashSet<&str>) -> Option<String> {
        if let Some(v) = self.go_pkg_file.get(pkg_dir) {
            return v.clone();
        }
        let found = (|| {
            if pkg_dir.is_empty() {
                // The module root package lives directly beside go.mod. `min()`, not `find()`:
                // `HashSet` iteration order is seeded per process, so `find()` picked a
                // different file from one run to the next and the index was not reproducible.
                return existing
                    .iter()
                    .filter(|f| !f.contains('/') && f.ends_with(".go"))
                    .min()
                    .map(|f| f.to_string());
            }
            let stem = pkg_dir.rsplit('/').next().unwrap_or("");
            let preferred = format!("{}/{}.go", pkg_dir, stem);
            if existing.contains(preferred.as_str()) {
                return Some(preferred);
            }
            let prefix = format!("{}/", pkg_dir);
            let mut best: Option<&str> = None;
            for f in existing {
                if f.starts_with(&prefix)
                    && !f[prefix.len()..].contains('/')
                    && f.ends_with(".go")
                    && best.is_none_or(|b| *f < b)
                {
                    best = Some(f);
                }
            }
            best.map(|f| f.to_string())
        })();
        self.go_pkg_file.insert(pkg_dir.to_string(), found.clone());
        found
    }
}

/// Matches `spec` against one tsconfig `paths` alias and returns the mapped target path.
/// Either side of the mapping may contain a single `*`; a `*` on the alias side captures
/// what it matches and substitutes into the target's `*`.
fn apply_alias(alias: &str, target: &str, spec: &str) -> Option<String> {
    match (alias.split_once('*'), target.split_once('*')) {
        (Some((a_pre, a_suf)), Some((t_pre, t_suf))) => {
            if a_suf.contains('*') || t_suf.contains('*') {
                return None;
            }
            if spec.len() < a_pre.len() + a_suf.len()
                || !spec.starts_with(a_pre)
                || !spec.ends_with(a_suf)
            {
                return None;
            }
            let middle = &spec[a_pre.len()..spec.len() - a_suf.len()];
            Some(format!("{}{}{}", t_pre, middle, t_suf))
        }
        (Some((a_pre, a_suf)), None) => {
            if a_suf.contains('*')
                || spec.len() < a_pre.len() + a_suf.len()
                || !spec.starts_with(a_pre)
                || !spec.ends_with(a_suf)
            {
                return None;
            }
            Some(target.to_string())
        }
        (None, Some((t_pre, t_suf))) => {
            if t_suf.contains('*') || spec != alias {
                return None;
            }
            Some(format!("{}{}", t_pre, t_suf))
        }
        (None, None) => (spec == alias).then(|| target.to_string()),
    }
}

fn parse_ts_paths(v: &serde_json::Value) -> Option<Vec<(String, Vec<String>)>> {
    let obj = v.as_object()?;
    let mut out = Vec::new();
    for (alias, targets) in obj {
        let list: Vec<String> = targets
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_else(|| {
                targets
                    .as_str()
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default()
            });
        if !list.is_empty() {
            out.push((alias.clone(), list));
        }
    }
    if out.is_empty() {
        None
    } else {
        // TypeScript resolves `paths` by exact match first, then the wildcard pattern with the
        // longest prefix before `*`. `serde_json` hands us keys sorted alphabetically, so `@/*`
        // came before `@/lib/*` and stole requests meant for the more specific alias.
        out.sort_by(|(a, _), (b, _)| {
            let specificity = |alias: &str| match alias.split_once('*') {
                Some((prefix, _)) => (1u8, std::cmp::Reverse(prefix.len())),
                None => (0u8, std::cmp::Reverse(alias.len())),
            };
            specificity(a).cmp(&specificity(b)).then_with(|| a.cmp(b))
        });
        Some(out)
    }
}

fn json_str_or_first(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(a) => a.iter().find_map(|x| x.as_str().map(String::from)),
        _ => None,
    }
}

/// Removes `//` and `/* */` comments plus trailing commas from JSONC so `serde_json` can
/// parse a tsconfig that was never valid strict JSON. A comment opener inside a string
/// literal is just text; anything the scanner cannot classify passes through for
/// `serde_json` to reject, which callers treat as "no config".
fn strip_jsonc(text: &str) -> String {
    let mut no_comments = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            no_comments.push(c);
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    no_comments.push(escaped);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                no_comments.push(c);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for n in chars.by_ref() {
                        if n == '\n' {
                            no_comments.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut prev = '\0';
                    for n in chars.by_ref() {
                        if prev == '*' && n == '/' {
                            break;
                        }
                        if n == '\n' {
                            no_comments.push('\n');
                        }
                        prev = n;
                    }
                }
                _ => no_comments.push(c),
            },
            _ => no_comments.push(c),
        }
    }

    // Trailing commas: drop a `,` that only whitespace separates from a closing brace.
    //
    // This pass has to track string state itself: `no_comments` is already comment-free, but
    // a comma can still sit *inside* a string literal, and the first version of this loop
    // treated every `,` the same. `{"glob": "**/*, }"}` had its in-string comma deleted --
    // the glob silently changed meaning, and once the deleted comma was the one before a real
    // closing brace the object no longer parsed at all, dropping the entire config.
    let mut cleaned = String::with_capacity(no_comments.len());
    let mut pending_comma: Option<usize> = None;
    let mut in_string = false;
    let mut escaped = false;
    for c in no_comments.chars() {
        if in_string {
            cleaned.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                pending_comma = None;
                cleaned.push(c);
            }
            ',' => {
                cleaned.push(c);
                pending_comma = Some(cleaned.len() - 1);
            }
            '}' | ']' => {
                if let Some(i) = pending_comma.take() {
                    cleaned.replace_range(i..i + 1, "");
                }
                cleaned.push(c);
            }
            _ => {
                if !c.is_whitespace() {
                    pending_comma = None;
                }
                cleaned.push(c);
            }
        }
    }
    cleaned
}

/// Extracts the `module` directive from a go.mod: plain, quoted, or block form. The first
/// path wins, matching the go tool (go.mod allows exactly one module line).
fn parse_go_module(text: &str) -> Option<String> {
    let mut in_block = false;
    for line in text.lines() {
        let l = line.trim();
        if in_block {
            if l.starts_with(')') {
                in_block = false;
            } else if !l.is_empty() && !l.starts_with("//") {
                let clean = l.split("//").next().unwrap_or(l).trim();
                return Some(clean.trim_matches('"').to_string());
            }
            continue;
        }
        if l == "module" {
            continue;
        }
        let Some(rest) = l
            .strip_prefix("module ")
            .or_else(|| l.strip_prefix("module\t"))
        else {
            continue;
        };
        let rest = rest.trim();
        if rest == "(" {
            in_block = true;
        } else if !rest.is_empty() && !rest.starts_with("//") {
            let clean = rest.split("//").next().unwrap_or(rest).trim();
            return Some(clean.trim_matches('"').to_string());
        }
    }
    None
}

/// Expands one `[workspace].members` entry into repo-relative member dirs. A plain entry
/// is taken verbatim; an entry containing `*` lists the directory before the first `*`
/// and yields each immediate subdirectory. Cargo's own globbing is more general, but
/// `crates/*` / `packages/*` cover the layouts in the wild.
fn expand_member_globs(root: &Path, entry: &str) -> Vec<String> {
    let entry = entry.trim().trim_end_matches('/');
    if entry.is_empty() {
        return Vec::new();
    }
    // A workspace member must stay inside the root: `root.join("..")` reads manifests
    // outside the indexed tree, and an absolute entry replaces the join base outright.
    // Any `..` segment is rejected on the raw entry -- including the glob prefix -- so
    // `a/../../x` cannot slip past a normalisation that would saturate it back inside.
    if entry.starts_with('/')
        || entry.contains('\\')
        || Path::new(entry).components().any(|c| {
            matches!(
                c,
                std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::ParentDir
            )
        })
    {
        return Vec::new();
    }
    match entry.split_once('*') {
        Some((pre, post)) => {
            let pre_trimmed = pre.trim_end_matches('/');
            let post_trimmed = post.trim_start_matches('/').trim_end_matches('/');
            let base = if pre_trimmed.is_empty() {
                root.to_path_buf()
            } else {
                root.join(pre_trimmed)
            };
            let mut out = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&base) {
                for e in entries.flatten() {
                    if e.path().is_dir() {
                        let name = e.file_name().to_string_lossy().to_string();
                        let rel = join_rel(pre_trimmed, &name);
                        let rel = if post_trimmed.is_empty() {
                            rel
                        } else {
                            let full = join_rel(&rel, post_trimmed);
                            if !root.join(&full).is_dir() {
                                continue;
                            }
                            full
                        };
                        out.push(rel);
                    }
                }
            }
            out.sort();
            out
        }
        None => vec![entry.to_string()],
    }
}

/// `a/b` → `["a/b", "a", ""]`; `""` → `[""]`. Nearest first, root last.
fn ancestor_dirs(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !dir.is_empty() {
        out.push(dir.to_string());
        let mut cur = dir;
        while let Some(i) = cur.rfind('/') {
            cur = &cur[..i];
            out.push(cur.to_string());
        }
    }
    out.push(String::new());
    out
}

fn join_rel(base: &str, rel: &str) -> String {
    if base.is_empty() {
        rel.to_string()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), rel)
    }
}

/// Lexically resolves `.` and `..` segments in a repo-relative path. Popping past the root
/// saturates, which is safe: the resulting path simply will not exist on disk.
fn normalize_rel(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(seg),
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp workspace dir named after the test, cleaned up at the end. Only the config
    /// files are written to disk -- source files live purely in the `existing` set, which
    /// is all the resolver consults.
    fn workspace(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ace_import_maps_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn existing<'a>(files: &[&'a str]) -> HashSet<&'a str> {
        files.iter().copied().collect()
    }

    #[test]
    fn test_tsconfig_star_alias_resolves_to_a_repo_relative_file() {
        let root = workspace("ts_star");
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": { "@/*": ["src/*"] }
                }
            }"#,
        )
        .unwrap();
        let files = ["packages/app/src/foo.ts", "src/lib/util.ts"];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve("packages/app/src/foo.ts", "@/lib/util", &existing(&files));
        assert_eq!(hit.as_deref(), Some("src/lib/util.ts"));
    }

    /// The trailing-comma pass must not touch a comma that sits inside a string literal.
    /// It ran over the comment-stripped text without tracking string state, so
    /// `{"glob": "**/*, }"}` had its in-string comma deleted, turning a legal glob into a
    /// different one -- and `serde_json` then failed on the now-malformed object, silently
    /// dropping the whole config.
    #[test]
    fn test_strip_jsonc_keeps_a_comma_inside_a_string() {
        let src = r#"{"glob": "**/*, }"}"#;
        let stripped = strip_jsonc(src);
        let parsed: serde_json::Value = serde_json::from_str(&stripped)
            .unwrap_or_else(|e| panic!("stripped output must stay valid JSON ({e}): {stripped}"));
        assert_eq!(
            parsed["glob"], "**/*, }",
            "the in-string comma must survive: {stripped}"
        );
    }

    #[test]
    fn test_tsconfig_jsonc_comments_and_trailing_commas_are_tolerated() {
        let root = workspace("ts_jsonc");
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                // monorepo aliases
                "compilerOptions": {
                    "paths": {
                        "@app/*": ["packages/app/src/*",],
                    }, /* trailing comma above */
                },
            }"#,
        )
        .unwrap();
        let files = ["packages/app/src/a.ts", "other/app/src/a.ts"];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve("packages/web/src/x.ts", "@app/a", &existing(&files));
        assert_eq!(hit.as_deref(), Some("packages/app/src/a.ts"));
    }

    #[test]
    fn test_tsconfig_paths_anchor_to_the_declaring_file_without_base_url() {
        let root = workspace("ts_anchor");
        std::fs::create_dir_all(root.join("packages/web")).unwrap();
        std::fs::write(
            root.join("packages/web/tsconfig.json"),
            r#"{"compilerOptions": {"paths": {"@/*": ["src/*"]}}}"#,
        )
        .unwrap();
        let files = ["packages/web/src/lib.ts", "src/lib.ts"];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve("packages/web/src/app.ts", "@/lib", &existing(&files));
        // Without baseUrl the target anchors at the tsconfig's own directory (TS 4.1+),
        // not at the workspace root.
        assert_eq!(hit.as_deref(), Some("packages/web/src/lib.ts"));
    }

    #[test]
    fn test_tsconfig_extends_inherits_paths_from_the_base_config() {
        let root = workspace("ts_extends");
        std::fs::create_dir_all(root.join("packages/app")).unwrap();
        std::fs::write(
            root.join("tsconfig.base.json"),
            r#"{"compilerOptions": {"baseUrl": ".", "paths": {"@/*": ["src/*"]}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("packages/app/tsconfig.json"),
            r#"{"extends": "../../tsconfig.base.json"}"#,
        )
        .unwrap();
        let files = ["src/lib/util.ts", "packages/app/src/lib/util.ts"];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve("packages/app/src/a.ts", "@/lib/util", &existing(&files));
        // The base config lives at the workspace root, so its paths anchor there.
        assert_eq!(hit.as_deref(), Some("src/lib/util.ts"));
    }

    #[test]
    fn test_a_relative_specifier_is_left_to_the_layout_heuristic() {
        let root = workspace("ts_relative");
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": "src", "paths": {"@/*": ["*"]}}}"#,
        )
        .unwrap();
        let files = ["src/lib.ts"];
        let mut maps = ImportMaps::new(&root);
        assert!(maps
            .resolve("src/a.ts", "./lib", &existing(&files))
            .is_none());
        assert!(maps
            .resolve("src/a.ts", "../lib", &existing(&files))
            .is_none());
    }

    /// TypeScript resolves `paths` by exact match first, then the wildcard pattern with the
    /// longest prefix before `*`. Entries came out of `serde_json`'s sorted map, so `@/*` was
    /// always tried before `@/lib/*` and captured requests meant for the more specific alias.
    #[test]
    fn test_the_most_specific_tsconfig_alias_wins_regardless_of_key_order() {
        let root = workspace("ts_specificity");
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@/*": ["src/*"],
                        "@/lib/*": ["special/*"],
                        "@/lib": ["exact/lib.ts"]
                    }
                }
            }"#,
        )
        .unwrap();
        let files = [
            "src/lib/util.ts",
            "special/util.ts",
            "src/lib.ts",
            "exact/lib.ts",
        ];
        let mut maps = ImportMaps::new(&root);
        assert_eq!(
            maps.resolve("src/a.ts", "@/lib/util", &existing(&files))
                .as_deref(),
            Some("special/util.ts"),
            "the longer wildcard prefix must win over `@/*`"
        );
        assert_eq!(
            maps.resolve("src/a.ts", "@/lib", &existing(&files))
                .as_deref(),
            Some("exact/lib.ts"),
            "an exact alias must win over a wildcard pattern"
        );
    }

    #[test]
    fn test_a_broken_tsconfig_falls_back_to_none_without_panicking() {
        let root = workspace("ts_broken");
        std::fs::write(root.join("tsconfig.json"), "{ not json at all").unwrap();
        let files = ["src/lib.ts"];
        let mut maps = ImportMaps::new(&root);
        assert!(maps
            .resolve("src/a.ts", "@/lib", &existing(&files))
            .is_none());
    }

    #[test]
    fn test_go_mod_module_prefix_maps_the_import_to_its_package_dir() {
        let root = workspace("go_module");
        std::fs::write(root.join("go.mod"), "module example.com/mod\n\ngo 1.22\n").unwrap();
        let files = [
            "internal/auth/auth.go",
            "internal/bytesconv/bytesconv.go",
            "gin.go",
        ];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve(
            "internal/auth/auth.go",
            "example.com/mod/internal/bytesconv",
            &existing(&files),
        );
        assert_eq!(hit.as_deref(), Some("internal/bytesconv/bytesconv.go"));
        // The module root package maps to the .go files beside go.mod.
        let root_hit = maps.resolve(
            "internal/auth/auth.go",
            "example.com/mod",
            &existing(&files),
        );
        assert_eq!(root_hit.as_deref(), Some("gin.go"));
    }

    #[test]
    fn test_go_std_and_foreign_imports_stay_unmapped() {
        let root = workspace("go_foreign");
        std::fs::write(root.join("go.mod"), "module example.com/mod\n").unwrap();
        let files = ["internal/bytesconv/bytesconv.go"];
        let mut maps = ImportMaps::new(&root);
        assert!(maps
            .resolve("internal/auth/auth.go", "fmt", &existing(&files))
            .is_none());
        assert!(maps
            .resolve(
                "internal/auth/auth.go",
                "github.com/other/repo/pkg",
                &existing(&files)
            )
            .is_none());
    }

    #[test]
    fn test_go_mod_block_and_quoted_module_forms_are_parsed() {
        assert_eq!(
            parse_go_module("module (\n\t// comment\n\t\"example.com/m\"\n)\n").as_deref(),
            Some("example.com/m")
        );
        assert_eq!(
            parse_go_module("module \"quoted.com/m\"\n").as_deref(),
            Some("quoted.com/m")
        );
        assert!(parse_go_module("go 1.22\n").is_none());
    }

    #[test]
    fn test_cargo_lib_name_resolves_a_specifier_the_dir_name_cannot() {
        let root = workspace("cargo_lib");
        std::fs::create_dir_all(root.join("crates/engine")).unwrap();
        std::fs::write(
            root.join("crates/engine/Cargo.toml"),
            "[package]\nname = \"my-engine\"\n[lib]\nname = \"x\"\n",
        )
        .unwrap();
        let files = ["crates/engine/src/lib.rs", "crates/engine/src/helper.rs"];
        let mut maps = ImportMaps::new(&root);
        // `[lib] name` wins over the package name, and neither matches the dir `engine`.
        let hit = maps.resolve(
            "crates/engine/tests/integration.rs",
            "x::helper",
            &existing(&files),
        );
        assert_eq!(hit.as_deref(), Some("crates/engine/src/helper.rs"));
        // The `[lib] name` rename means the lib crate IS `x`: `use my_engine::` no longer
        // compiles against it, so the package name must not also map.
        let pkg_hit = maps.resolve(
            "crates/engine/tests/integration.rs",
            "my_engine::helper",
            &existing(&files),
        );
        assert_eq!(pkg_hit, None);
    }

    #[test]
    fn test_workspace_members_glob_expands_to_every_member_crate() {
        let root = workspace("cargo_members");
        for d in ["crates/a", "crates/b"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"alpha\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/b/Cargo.toml"),
            "[package]\nname = \"beta\"\n",
        )
        .unwrap();
        let files = ["crates/a/src/lib.rs", "crates/b/src/deep/mod.rs"];
        let mut maps = ImportMaps::new(&root);
        let hit = maps.resolve("crates/a/src/main.rs", "beta::deep", &existing(&files));
        assert_eq!(hit.as_deref(), Some("crates/b/src/deep/mod.rs"));
    }

    #[test]
    fn test_crate_self_and_super_paths_are_left_to_the_layout_heuristic() {
        let root = workspace("rust_positional");
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let files = ["src/lib.rs"];
        let mut maps = ImportMaps::new(&root);
        assert!(maps
            .resolve("src/lib.rs", "crate::foo", &existing(&files))
            .is_none());
        assert!(maps
            .resolve("src/lib.rs", "self::foo", &existing(&files))
            .is_none());
        assert!(maps
            .resolve("src/lib.rs", "super::foo", &existing(&files))
            .is_none());
        // A bare crate name carried no module path before A6 and still must not resolve.
        assert!(maps
            .resolve("src/lib.rs", "demo", &existing(&files))
            .is_none());
    }

    /// `..`-escaping and absolute workspace members must not be followed: the first reads
    /// manifests outside the indexed tree via `root.join("..")`, the second replaces the
    /// join base outright. Both stay unmapped, and a sibling crate named like the escape
    /// target keeps resolving normally.
    #[test]
    fn test_an_escaping_workspace_member_is_refused() {
        let root = workspace("cargo_escape");
        std::fs::create_dir_all(root.join("crates/inside")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"../outside\", \"/abs\", \"crates/inside\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/inside/Cargo.toml"),
            "[package]\nname = \"keeper\"\n",
        )
        .unwrap();
        let files = ["crates/inside/src/lib.rs"];
        let mut maps = ImportMaps::new(&root);
        // The legitimate member still maps.
        assert_eq!(
            maps.resolve(
                "src/main.rs",
                "keeper::util",
                &existing(&["crates/inside/src/util.rs"])
            )
            .as_deref(),
            Some("crates/inside/src/util.rs")
        );
        // Nothing outside the root was consulted, so no mapping can point at it.
        assert!(maps
            .resolve("src/main.rs", "outside::util", &existing(&files))
            .is_none());
    }

    #[test]
    fn test_a_missing_config_directory_yields_no_mappings() {
        let root = workspace("empty");
        let files = ["src/lib.ts", "src/lib.rs", "internal/x/x.go"];
        let mut maps = ImportMaps::new(&root);
        assert!(maps
            .resolve("src/a.ts", "@/lib", &existing(&files))
            .is_none());
        assert!(maps
            .resolve("src/a.rs", "demo::foo", &existing(&files))
            .is_none());
        assert!(maps
            .resolve(
                "internal/y/y.go",
                "example.com/m/internal/x",
                &existing(&files)
            )
            .is_none());
    }

    #[test]
    fn test_go_package_file_ignores_nested_subpackages() {
        let root = workspace("go_nested_subpkg");
        std::fs::write(root.join("go.mod"), "module example.com/m\n").unwrap();
        let files = ["go.mod", "internal/z.go", "internal/auth/a.go"];
        let mut maps = ImportMaps::new(&root);
        assert_eq!(
            maps.resolve("main.go", "example.com/m/internal", &existing(&files))
                .as_deref(),
            Some("internal/z.go")
        );
    }

    #[test]
    fn test_parse_go_module_strips_inline_comment() {
        assert_eq!(
            parse_go_module("module example.com/m // main module\n").as_deref(),
            Some("example.com/m")
        );
    }
}
