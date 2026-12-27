use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::graph::report::{build_repo_report, RepoReport};
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use std::path::Path;

const DEFAULT_TOP: usize = 10;

pub struct ReportArgs<'a> {
    pub root: &'a Path,
    pub allow_unmarked_root: bool,
    pub top: usize,
    pub out: Option<&'a Path>,
    pub json: bool,
}

pub fn run_report(args: ReportArgs<'_>) -> Result<()> {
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

    let top = if args.top == 0 {
        DEFAULT_TOP
    } else {
        args.top.min(100)
    };
    let report = build_repo_report(&store, &ws.to_string_lossy(), &cfg.embedding.provider, top)?;
    let rendered = if args.json {
        serde_json::to_string_pretty(&report)?
    } else {
        format_markdown(&report)
    };

    if let Some(out_path) = args.out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(out_path, &rendered)
            .with_context(|| format!("failed to write report to {}", out_path.display()))?;
        println!("Wrote repository report to {}", out_path.display());
    } else {
        print!("{}", rendered);
        if !rendered.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

pub fn format_markdown(report: &RepoReport) -> String {
    let pct = if report.total_edges == 0 {
        0.0
    } else {
        100.0 * report.edges_resolved as f64 / report.total_edges as f64
    };
    let mut out = String::new();
    out.push_str("# Repository Architecture Report\n\n");
    out.push_str("## Overview\n\n");
    out.push_str(&format!("- Files: {}\n", report.total_files));
    out.push_str(&format!("- Symbols: {}\n", report.total_symbols));
    out.push_str(&format!("- Chunks: {}\n", report.total_chunks));
    out.push_str(&format!(
        "- Edges: {} ({} resolved, {:.1}%)\n",
        report.total_edges, report.edges_resolved, pct
    ));

    out.push_str("\n## Hub Files\n\n");
    if report.hub_files.is_empty() {
        out.push_str("_No inter-file edges found._\n");
    } else {
        out.push_str("| File | Total | In | Out | Neighbors |\n");
        out.push_str("|---|---:|---:|---:|---:|\n");
        for h in &report.hub_files {
            out.push_str(&format!(
                "| `{}` | {:.2} | {:.2} | {:.2} | {} |\n",
                h.path, h.total_weight, h.in_weight, h.out_weight, h.neighbors
            ));
        }
    }

    out.push_str("\n## Strongest Coupled Pairs\n\n");
    if report.top_pairs.is_empty() {
        out.push_str("_No coupled file pairs found._\n");
    } else {
        out.push_str("| From | To | Weight |\n");
        out.push_str("|---|---|---:|\n");
        for p in &report.top_pairs {
            out.push_str(&format!(
                "| `{}` | `{}` | {:.2} |\n",
                p.from, p.to, p.weight
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_markdown_renders_tables_and_handles_empty_graph() {
        let empty = RepoReport {
            total_files: 0,
            total_symbols: 0,
            total_chunks: 0,
            total_edges: 0,
            edges_resolved: 0,
            hub_files: Vec::new(),
            top_pairs: Vec::new(),
        };
        let md = format_markdown(&empty);
        assert!(md.contains("0.0%"));
        assert!(md.contains("_No inter-file edges found._"));
        assert!(md.contains("_No coupled file pairs found._"));
    }
}
