use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::process::Command;

const DEFAULT_MAX_DEPTH: usize = 2;
const HARD_MAX_DEPTH: usize = 6;
const MAX_IMPACT_EDGES: usize = 500;
const MAX_SEED_SYMBOLS: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub struct ImpactSeed {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactHit {
    pub depth: usize,
    pub caller_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_symbol: Option<String>,
    pub call_line: u32,
    pub target_symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    pub confidence: f32,
    pub weakest_confidence: f32,
    pub source: String,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactReport {
    pub depth: usize,
    pub seeds: Vec<ImpactSeed>,
    pub seed_files: Vec<String>,
    pub affected_code_files: Vec<String>,
    pub affected_test_files: Vec<String>,
    pub hits: Vec<ImpactHit>,
    pub truncated: bool,
}

pub struct ImpactArgs<'a> {
    pub root: &'a Path,
    pub allow_unmarked_root: bool,
    pub symbols: &'a [String],
    pub files: &'a [String],
    pub base: Option<&'a str>,
    pub depth: usize,
    pub json: bool,
}

pub fn run_impact(args: ImpactArgs<'_>) -> Result<()> {
    let ws = validate_workspace_root(args.root, args.allow_unmarked_root)?;
    let cfg = load_config(&ws);
    let (db_path, _) = resolve_index_paths(&ws, &cfg);
    if !db_path.exists() {
        bail!(
            "[ERR_INDEX_MISSING] {} does not exist; run `local-ace index --root {}` first.",
            db_path.display(),
            ws.display()
        );
    }

    let store = SqliteStore::open_readonly(&db_path)
        .with_context(|| format!("failed to open index read-only at {}", db_path.display()))?;

    let mut seed_files: Vec<String> = args.files.iter().map(|f| normalize_rel_path(f)).collect();
    let use_git = args.base.is_some() || (args.symbols.is_empty() && seed_files.is_empty());
    if use_git {
        let changed = git_changed_files(&ws, args.base)?;
        seed_files.extend(changed);
    }
    seed_files.sort();
    seed_files.dedup();

    let depth = if args.depth == 0 {
        DEFAULT_MAX_DEPTH
    } else {
        args.depth.min(HARD_MAX_DEPTH)
    };

    let report = compute_impact(&store, args.symbols, &seed_files, depth)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

pub fn compute_impact(
    store: &SqliteStore,
    symbols: &[String],
    files: &[String],
    max_depth: usize,
) -> Result<ImpactReport> {
    let mut seeds: Vec<ImpactSeed> = Vec::new();
    let mut seen_seeds: HashSet<(String, Option<String>)> = HashSet::new();
    let mut seed_file_set: HashSet<String> = HashSet::new();
    let mut truncated = false;

    for sym in symbols {
        let name = sym.trim();
        if name.is_empty() {
            continue;
        }
        let key = (name.to_string(), None);
        if !seen_seeds.contains(&key) {
            if seeds.len() >= MAX_SEED_SYMBOLS {
                truncated = true;
                break;
            }
            seen_seeds.insert(key);
            seeds.push(ImpactSeed {
                symbol: name.to_string(),
                file: None,
            });
        }
    }

    for f in files {
        let rel = normalize_rel_path(f);
        if rel.is_empty() {
            continue;
        }
        seed_file_set.insert(rel.clone());
        let file_syms = store.get_symbols_by_path(&rel)?;
        for sym in file_syms {
            if sym.rel_path != rel {
                continue;
            }
            if seeds.len() >= MAX_SEED_SYMBOLS {
                truncated = true;
                break;
            }
            let key = (sym.name.clone(), Some(sym.rel_path.clone()));
            if seen_seeds.insert(key) {
                seeds.push(ImpactSeed {
                    symbol: sym.name,
                    file: Some(sym.rel_path),
                });
            }
        }
        if truncated {
            break;
        }
    }

    let (hits, bfs_truncated) = reverse_bfs(store, &seeds, &seed_file_set, max_depth)?;
    truncated |= bfs_truncated;

    let mut code_files: BTreeSet<String> = BTreeSet::new();
    let mut test_files: BTreeSet<String> = BTreeSet::new();
    for hit in &hits {
        if hit.is_test {
            test_files.insert(hit.caller_file.clone());
        } else {
            code_files.insert(hit.caller_file.clone());
        }
    }

    let mut seed_files_out: Vec<String> = seed_file_set.into_iter().collect();
    seed_files_out.sort();

    Ok(ImpactReport {
        depth: max_depth,
        seeds,
        seed_files: seed_files_out,
        affected_code_files: code_files.into_iter().collect(),
        affected_test_files: test_files.into_iter().collect(),
        hits,
        truncated,
    })
}

#[derive(Hash, PartialEq, Eq)]
struct HitKey {
    caller_file: String,
    caller_symbol: Option<String>,
    call_line: u32,
    target_symbol: String,
    target_file: Option<String>,
    source: String,
}

fn reverse_bfs(
    store: &SqliteStore,
    seeds: &[ImpactSeed],
    seed_files: &HashSet<String>,
    max_depth: usize,
) -> Result<(Vec<ImpactHit>, bool)> {
    // Queue entries: (symbol_name, optional_file_hint, hop_depth, weakest_confidence_so_far).
    let mut queue: VecDeque<(String, Option<String>, usize, f32)> = VecDeque::new();
    let mut visited_nodes: HashSet<(String, Option<String>)> = HashSet::new();
    let mut seen_hits: HashSet<HitKey> = HashSet::new();
    let mut hits: Vec<ImpactHit> = Vec::new();
    let mut truncated = false;

    for seed in seeds {
        let key = (seed.symbol.clone(), seed.file.clone());
        if visited_nodes.insert(key) {
            queue.push_back((seed.symbol.clone(), seed.file.clone(), 0, 1.0));
        }
    }

    while let Some((sym_name, file_hint, depth, weakest)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let callers = store.find_callers(&sym_name, file_hint.as_deref())?;
        for edge in callers {
            let next_depth = depth + 1;
            let edge_weakest = weakest.min(edge.confidence);
            let hit_key = HitKey {
                caller_file: edge.src_file_path.clone(),
                caller_symbol: edge.src_symbol_name.clone(),
                call_line: edge.call_line,
                target_symbol: edge.dst_symbol_name.clone(),
                target_file: edge.dst_file_path.clone(),
                source: edge.source.clone(),
            };
            if !seen_hits.insert(hit_key) {
                continue;
            }
            // Skip self-edges within changed seed files unless the caller is a test file.
            let is_test = is_test_file(&edge.src_file_path);
            let is_seed_file = seed_files.contains(&edge.src_file_path);
            if !(is_seed_file && !is_test && next_depth == 1) {
                hits.push(ImpactHit {
                    depth: next_depth,
                    caller_file: edge.src_file_path.clone(),
                    caller_symbol: edge.src_symbol_name.clone(),
                    call_line: edge.call_line,
                    target_symbol: edge.dst_symbol_name.clone(),
                    target_file: edge.dst_file_path.clone(),
                    confidence: edge.confidence,
                    weakest_confidence: edge_weakest,
                    source: edge.source.clone(),
                    is_test,
                });
                if hits.len() >= MAX_IMPACT_EDGES {
                    truncated = true;
                    break;
                }
            }
            if next_depth < max_depth {
                if let Some(ref caller_sym) = edge.src_symbol_name {
                    let node_key = (caller_sym.clone(), Some(edge.src_file_path.clone()));
                    if visited_nodes.insert(node_key) {
                        queue.push_back((
                            caller_sym.clone(),
                            Some(edge.src_file_path),
                            next_depth,
                            edge_weakest,
                        ));
                    }
                }
            }
        }
        if truncated {
            break;
        }
    }

    hits.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.is_test.cmp(&b.is_test))
            .then_with(|| a.caller_file.cmp(&b.caller_file))
            .then_with(|| a.call_line.cmp(&b.call_line))
            .then_with(|| a.target_symbol.cmp(&b.target_symbol))
            .then_with(|| a.caller_symbol.cmp(&b.caller_symbol))
            .then_with(|| a.target_file.cmp(&b.target_file))
            .then_with(|| a.source.cmp(&b.source))
    });
    Ok((hits, truncated))
}

fn git_changed_files(root: &Path, base: Option<&str>) -> Result<Vec<String>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(["diff", "--name-only", "--diff-filter=ACMRT"]);
    match base {
        Some(r) => {
            cmd.arg(r);
        }
        None => {
            cmd.arg("HEAD");
        }
    }
    let output = cmd
        .output()
        .context("failed to run `git diff --name-only`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "[ERR_GIT_DIFF] `git diff` failed: {} (pass `--symbol` or `--file` directly if this is not a git repo)",
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(normalize_rel_path)
        .filter(|s| !s.is_empty())
        .collect())
}

fn normalize_rel_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

pub(crate) fn is_test_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.starts_with("__tests__/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/")
        || filename.starts_with("test_")
        || filename.starts_with("tests_")
        || filename == "tests.rs"
        || filename == "tests.py"
        || filename == "tests.ts"
        || filename == "tests.js"
        || filename.ends_with("_test.rs")
        || filename.ends_with("_test.go")
        || filename.ends_with("_test.py")
        || filename.ends_with("_test.ts")
        || filename.ends_with("_test.js")
        || filename.ends_with(".test.ts")
        || filename.ends_with(".test.tsx")
        || filename.ends_with(".test.js")
        || filename.ends_with(".test.jsx")
        || filename.ends_with(".spec.ts")
        || filename.ends_with(".spec.tsx")
        || filename.ends_with(".spec.js")
        || filename.ends_with(".spec.jsx")
        || filename.ends_with("_spec.rb")
}

pub fn format_report(report: &ImpactReport) -> String {
    let mut out = String::new();
    if report.seeds.is_empty() && report.seed_files.is_empty() {
        out.push_str(
            "No changed files or seed symbols found. Pass `--symbol <name>`, `--file <path>`, or `--base <git-ref>`.\n",
        );
        return out;
    }

    out.push_str(&format!(
        "Impact report (depth <= {}, seeds: {} symbol(s), {} file(s))\n",
        report.depth,
        report.seeds.len(),
        report.seed_files.len()
    ));
    if !report.seed_files.is_empty() {
        out.push_str(&format!("  seed files: {}\n", report.seed_files.join(", ")));
    }
    if report.hits.is_empty() {
        out.push_str("\nNo callers found within the requested depth.\n");
        return out;
    }

    out.push_str(&format!(
        "\nAffected code files ({}):\n",
        report.affected_code_files.len()
    ));
    if report.affected_code_files.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for f in &report.affected_code_files {
            out.push_str(&format!("  - {}\n", f));
        }
    }

    out.push_str(&format!(
        "\nLikely tests to run ({}):\n",
        report.affected_test_files.len()
    ));
    if report.affected_test_files.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for f in &report.affected_test_files {
            out.push_str(&format!("  - {}\n", f));
        }
    }

    out.push_str(&format!("\nCall chain ({} hit(s)):\n", report.hits.len()));
    for hit in &report.hits {
        let caller = hit.caller_symbol.as_deref().unwrap_or("<file>");
        let tag = if hit.is_test { " [test]" } else { "" };
        out.push_str(&format!(
            "  [d={}] {}:{} {} -> {} (conf {:.2}, weakest {:.2}, {}){}\n",
            hit.depth,
            hit.caller_file,
            hit.call_line,
            caller,
            hit.target_symbol,
            hit.confidence,
            hit.weakest_confidence,
            hit.source,
            tag
        ));
    }

    if report.truncated {
        out.push_str(&format!(
            "\nNote: output truncated at cap (max {} seed symbols / {} edges).\n",
            MAX_SEED_SYMBOLS, MAX_IMPACT_EDGES
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ace_engine::storage::sqlite::SqliteStore;
    use ace_engine::sync::reconcile::reconcile_workspace;
    use std::fs;

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "local_ace_impact_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    #[test]
    fn test_is_test_file_recognizes_common_test_layouts() {
        assert!(is_test_file("tests/foo.rs"));
        assert!(is_test_file("crates/cli/tests/mcp_surface.rs"));
        assert!(is_test_file(
            "crates/ace-engine/src/storage/sqlite/tests.rs"
        ));
        assert!(is_test_file(
            "crates/ace-engine/src/parse/resolver/tests_cascade.rs"
        ));
        assert!(is_test_file("src/auth/login.test.ts"));
        assert!(is_test_file("pkg/store/sqlite_test.go"));
        assert!(is_test_file("app/test_parser.py"));
        assert!(!is_test_file("src/auth/login.ts"));
        assert!(!is_test_file("crates/ace-cli/src/main.rs"));
    }

    #[test]
    fn test_normalize_rel_path_cleans_dot_slash_and_backslashes() {
        assert_eq!(normalize_rel_path("./src\\main.rs"), "src/main.rs");
        assert_eq!(normalize_rel_path("  lib/a.py  "), "lib/a.py");
    }

    #[test]
    fn test_reverse_bfs_finds_transitive_callers_and_test_files() {
        let ws = temp_workspace("bfs");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::create_dir_all(ws.join("tests")).expect("mkdir tests");
        fs::write(ws.join("src/core.py"), "def leaf():\n    return 1\n").expect("write core.py");
        fs::write(
            ws.join("src/mid.py"),
            "from core import leaf\ndef middle():\n    return leaf()\n",
        )
        .expect("write mid.py");
        fs::write(
            ws.join("tests/test_mid.py"),
            "from mid import middle\ndef test_flow():\n    assert middle() == 1\n",
        )
        .expect("write test_mid.py");

        let db = ws.join("index.db");
        let mut store = SqliteStore::open(&db).expect("open db");
        let cfg = ace_core::config::AceConfig::default();
        reconcile_workspace(&mut store, &ws, &cfg).expect("reconcile");

        let report = compute_impact(&store, &["leaf".to_string()], &[], 2).expect("compute impact");
        assert!(report.affected_code_files.iter().any(|p| p == "src/mid.py"));
        assert!(report
            .affected_test_files
            .iter()
            .any(|p| p == "tests/test_mid.py"));
        let d1 = report.hits.iter().find(|h| h.caller_file == "src/mid.py");
        let d2 = report
            .hits
            .iter()
            .find(|h| h.caller_file == "tests/test_mid.py");
        assert_eq!(d1.map(|h| h.depth), Some(1));
        assert_eq!(d2.map(|h| h.depth), Some(2));
        assert!(d2.is_some_and(|h| h.is_test));
        assert!(d2.is_some_and(|h| h.weakest_confidence <= h.confidence));

        let _ = fs::remove_dir_all(&ws);
    }

    /// Two different callers written on the same line (`fn first() { target() } fn second()
    /// { target() }`) share `call_line` and the target symbol; the dedupe key omitted the
    /// caller symbol and silently dropped the second call site.
    #[test]
    fn test_two_callers_on_the_same_line_are_both_reported() {
        let ws = temp_workspace("same_line");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::write(
            ws.join("src/one_line.rs"),
            "pub fn target() -> i32 { 1 }\npub fn first() -> i32 { target() } pub fn second() -> i32 { target() }\n",
        )
        .expect("write one_line.rs");

        let db = ws.join("index.db");
        let mut store = SqliteStore::open(&db).expect("open db");
        let cfg = ace_core::config::AceConfig::default();
        reconcile_workspace(&mut store, &ws, &cfg).expect("reconcile");

        let report =
            compute_impact(&store, &["target".to_string()], &[], 2).expect("compute impact");
        let callers: Vec<&str> = report
            .hits
            .iter()
            .filter_map(|h| h.caller_symbol.as_deref())
            .collect();
        assert!(callers.contains(&"first"), "got {callers:?}");
        assert!(callers.contains(&"second"), "got {callers:?}");

        let _ = fs::remove_dir_all(&ws);
    }

    /// The seed cap is documented in the truncation note and enforced for file-derived
    /// seeds; symbol seeds passed with `--symbol` bypassed it entirely.
    #[test]
    fn test_more_symbol_seeds_than_the_cap_are_truncated() {
        let ws = temp_workspace("seed_cap");
        let db = ws.join("index.db");
        let store = SqliteStore::open(&db).expect("open db");
        let symbols: Vec<String> = (0..MAX_SEED_SYMBOLS + 5)
            .map(|i| format!("sym_{i}"))
            .collect();

        let report = compute_impact(&store, &symbols, &[], 1).expect("compute impact");
        assert_eq!(report.seeds.len(), MAX_SEED_SYMBOLS);
        assert!(report.truncated);

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn test_reverse_bfs_terminates_on_mutual_recursion() {
        let ws = temp_workspace("cycle");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::write(
            ws.join("src/cycle.py"),
            "def ping():\n    return pong()\ndef pong():\n    return ping()\n",
        )
        .expect("write cycle.py");

        let db = ws.join("index.db");
        let mut store = SqliteStore::open(&db).expect("open db");
        let cfg = ace_core::config::AceConfig::default();
        reconcile_workspace(&mut store, &ws, &cfg).expect("reconcile");

        let report = compute_impact(&store, &["ping".to_string()], &[], 4).expect("compute impact");
        assert!(!report.hits.is_empty());
        assert!(!report.truncated);

        let _ = fs::remove_dir_all(&ws);
    }
}
