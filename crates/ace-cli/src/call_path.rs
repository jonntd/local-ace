use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::graph::call_path::{find_shortest_call_path, CallPathReport};
use ace_engine::graph::normalize_rel_path;
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use std::path::Path;

const DEFAULT_MAX_DEPTH: usize = 6;
const HARD_MAX_DEPTH: usize = 12;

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
