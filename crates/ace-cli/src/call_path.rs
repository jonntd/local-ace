use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::path::Path;

const DEFAULT_MAX_DEPTH: usize = 6;
const HARD_MAX_DEPTH: usize = 12;
const MAX_VISITED_NODES: usize = 2000;

#[derive(Debug, Clone, Serialize)]
pub struct PathStep {
    pub from_symbol: String,
    pub from_file: String,
    pub call_line: u32,
    pub to_symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_file: Option<String>,
    pub confidence: f32,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CallPathReport {
    pub from: String,
    pub to: String,
    pub max_depth: usize,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weakest_confidence: Option<f32>,
    pub steps: Vec<PathStep>,
    pub visited_nodes: usize,
    pub truncated: bool,
}

pub struct CallPathArgs<'a> {
    pub root: &'a Path,
    pub allow_unmarked_root: bool,
    pub from: &'a str,
    pub to: &'a str,
    pub from_file: Option<&'a str>,
    pub depth: usize,
    pub json: bool,
}

pub fn run_call_path(args: CallPathArgs<'_>) -> Result<()> {
    let from = args.from.trim();
    let to = args.to.trim();
    if from.is_empty() || to.is_empty() {
        bail!("[ERR_ARG_EMPTY] `<from>` and `<to>` symbol names must be non-empty.");
    }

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

    let max_depth = if args.depth == 0 {
        DEFAULT_MAX_DEPTH
    } else {
        args.depth.min(HARD_MAX_DEPTH)
    };

    let from_file = args.from_file.map(normalize_rel_path);
    let report = find_shortest_call_path(&store, from, to, from_file.as_deref(), max_depth)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

pub fn find_shortest_call_path(
    store: &SqliteStore,
    from: &str,
    to: &str,
    from_file: Option<&str>,
    max_depth: usize,
) -> Result<CallPathReport> {
    if from == to {
        return Ok(CallPathReport {
            from: from.to_string(),
            to: to.to_string(),
            max_depth,
            found: true,
            weakest_confidence: Some(1.0),
            steps: Vec::new(),
            visited_nodes: 1,
            truncated: false,
        });
    }

    let mut queue: VecDeque<(String, Option<String>, Vec<PathStep>)> = VecDeque::new();
    let mut visited: HashSet<(String, Option<String>)> = HashSet::new();
    let initial_file = from_file.map(|s| s.to_string());
    visited.insert((from.to_string(), initial_file.clone()));
    queue.push_back((from.to_string(), initial_file, Vec::new()));

    let mut truncated = false;
    while let Some((curr_sym, curr_file, path)) = queue.pop_front() {
        if path.len() >= max_depth {
            continue;
        }
        let callees = store.find_callees(&curr_sym, curr_file.as_deref())?;
        for edge in callees {
            let step = PathStep {
                from_symbol: edge
                    .src_symbol_name
                    .clone()
                    .unwrap_or_else(|| curr_sym.clone()),
                from_file: edge.src_file_path.clone(),
                call_line: edge.call_line,
                to_symbol: edge.dst_symbol_name.clone(),
                to_file: edge.dst_file_path.clone(),
                confidence: edge.confidence,
                source: edge.source.clone(),
            };
            let mut next_path = path.clone();
            next_path.push(step);

            if edge.dst_symbol_name == to || matches_qualified_tail(&edge.dst_symbol_name, to) {
                let weakest = next_path
                    .iter()
                    .map(|s| s.confidence)
                    .fold(f32::INFINITY, f32::min);
                return Ok(CallPathReport {
                    from: from.to_string(),
                    to: to.to_string(),
                    max_depth,
                    found: true,
                    weakest_confidence: Some(if weakest.is_finite() { weakest } else { 0.0 }),
                    steps: next_path,
                    visited_nodes: visited.len(),
                    truncated,
                });
            }

            if next_path.len() < max_depth {
                let next_key = (edge.dst_symbol_name.clone(), edge.dst_file_path.clone());
                if visited.insert(next_key) {
                    if visited.len() >= MAX_VISITED_NODES {
                        truncated = true;
                        break;
                    }
                    queue.push_back((edge.dst_symbol_name, edge.dst_file_path, next_path));
                }
            }
        }
        if truncated {
            break;
        }
    }

    Ok(CallPathReport {
        from: from.to_string(),
        to: to.to_string(),
        max_depth,
        found: false,
        weakest_confidence: None,
        steps: Vec::new(),
        visited_nodes: visited.len(),
        truncated,
    })
}

fn matches_qualified_tail(candidate: &str, target: &str) -> bool {
    if target.contains("::") || target.contains('.') {
        return false;
    }
    candidate
        .rsplit_once("::")
        .or_else(|| candidate.rsplit_once('.'))
        .is_some_and(|(_, tail)| tail == target)
}

fn normalize_rel_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

pub fn format_report(report: &CallPathReport) -> String {
    let mut out = String::new();
    if !report.found {
        out.push_str(&format!(
            "No call path found: {} -> {} (depth <= {}, visited {} node(s)){}\n",
            report.from,
            report.to,
            report.max_depth,
            report.visited_nodes,
            if report.truncated { " [truncated]" } else { "" }
        ));
        return out;
    }

    if report.steps.is_empty() {
        out.push_str(&format!("Trivial path: {} == {}\n", report.from, report.to));
        return out;
    }

    let weakest = report.weakest_confidence.unwrap_or(0.0);
    out.push_str(&format!(
        "Call path: {} -> {} ({} hop(s), weakest confidence {:.2})\n",
        report.from,
        report.to,
        report.steps.len(),
        weakest
    ));
    for (i, step) in report.steps.iter().enumerate() {
        out.push_str(&format!(
            "  {}. {}:{} {} -> {} (conf {:.2}, {})\n",
            i + 1,
            step.from_file,
            step.call_line,
            step.from_symbol,
            step.to_symbol,
            step.confidence,
            step.source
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
            "local_ace_path_{}_{}_{}",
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
    fn test_matches_qualified_tail_checks_rust_and_dot_separators() {
        assert!(matches_qualified_tail(
            "SqliteStore::find_callers",
            "find_callers"
        ));
        assert!(matches_qualified_tail("store.find_callers", "find_callers"));
        assert!(!matches_qualified_tail("my_find_callers", "find_callers"));
        assert!(!matches_qualified_tail("a::b::c", "x::c"));
    }

    #[test]
    fn test_shortest_call_path_finds_multi_hop_chain_and_weakest_link() {
        let ws = temp_workspace("multi_hop");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::write(ws.join("src/c.py"), "def leaf():\n    return 42\n").expect("write c.py");
        fs::write(
            ws.join("src/b.py"),
            "from c import leaf\ndef middle():\n    return leaf()\n",
        )
        .expect("write b.py");
        fs::write(
            ws.join("src/a.py"),
            "from b import middle\ndef entry():\n    return middle()\n",
        )
        .expect("write a.py");

        let db = ws.join("index.db");
        let mut store = SqliteStore::open(&db).expect("open db");
        let cfg = ace_core::config::AceConfig::default();
        reconcile_workspace(&mut store, &ws, &cfg).expect("reconcile");

        let report = find_shortest_call_path(&store, "entry", "leaf", None, 4).expect("find path");
        assert!(report.found);
        assert_eq!(report.steps.len(), 2);
        assert_eq!(report.steps[0].to_symbol, "middle");
        assert_eq!(report.steps[1].to_symbol, "leaf");
        let min_step = report
            .steps
            .iter()
            .map(|s| s.confidence)
            .fold(f32::INFINITY, f32::min);
        assert_eq!(report.weakest_confidence, Some(min_step));

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn test_shortest_call_path_returns_not_found_on_cycle() {
        let ws = temp_workspace("cycle");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::write(
            ws.join("src/cycle.py"),
            "def ping():\n    return pong()\ndef pong():\n    return ping()\ndef lonely():\n    return 0\n",
        )
        .expect("write cycle.py");

        let db = ws.join("index.db");
        let mut store = SqliteStore::open(&db).expect("open db");
        let cfg = ace_core::config::AceConfig::default();
        reconcile_workspace(&mut store, &ws, &cfg).expect("reconcile");

        let report = find_shortest_call_path(&store, "ping", "lonely", None, 5).expect("find path");
        assert!(!report.found);
        assert!(report.steps.is_empty());

        let _ = fs::remove_dir_all(&ws);
    }
}
