use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;

const DEFAULT_TOP: usize = 10;

#[derive(Debug, Clone, Serialize)]
pub struct HubFile {
    pub path: String,
    pub in_weight: f64,
    pub out_weight: f64,
    pub total_weight: f64,
    pub neighbors: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoupledPair {
    pub from: String,
    pub to: String,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoReport {
    pub total_files: usize,
    pub total_symbols: usize,
    pub total_chunks: usize,
    pub total_edges: usize,
    pub edges_resolved: usize,
    pub hub_files: Vec<HubFile>,
    pub top_pairs: Vec<CoupledPair>,
}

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

pub fn build_repo_report(
    store: &SqliteStore,
    workspace_root: &str,
    embedding_provider: &str,
    top: usize,
) -> Result<RepoReport> {
    let stats = store.stats(workspace_root, embedding_provider, 0)?;
    let edges = store.load_weighted_file_graph()?;
    let (hub_files, top_pairs) = summarize_graph(&edges, top);

    Ok(RepoReport {
        total_files: stats.total_files,
        total_symbols: stats.total_symbols,
        total_chunks: stats.total_chunks,
        total_edges: stats.total_edges,
        edges_resolved: stats.edges_resolved,
        hub_files,
        top_pairs,
    })
}

fn summarize_graph(
    edges: &[(String, String, f64)],
    top: usize,
) -> (Vec<HubFile>, Vec<CoupledPair>) {
    let mut in_w: HashMap<&str, f64> = HashMap::new();
    let mut out_w: HashMap<&str, f64> = HashMap::new();
    let mut neighbors: HashMap<&str, std::collections::HashSet<&str>> = HashMap::new();
    let mut pairs: Vec<CoupledPair> = Vec::new();

    for (from, to, w) in edges {
        if !w.is_finite() || *w <= 0.0 || from == to {
            continue;
        }
        *out_w.entry(from.as_str()).or_insert(0.0) += *w;
        *in_w.entry(to.as_str()).or_insert(0.0) += *w;
        neighbors
            .entry(from.as_str())
            .or_default()
            .insert(to.as_str());
        neighbors
            .entry(to.as_str())
            .or_default()
            .insert(from.as_str());
        pairs.push(CoupledPair {
            from: from.clone(),
            to: to.clone(),
            weight: *w,
        });
    }

    let mut hub_files: Vec<HubFile> = neighbors
        .into_iter()
        .map(|(path, nbrs)| {
            let iw = in_w.get(path).copied().unwrap_or(0.0);
            let ow = out_w.get(path).copied().unwrap_or(0.0);
            HubFile {
                path: path.to_string(),
                in_weight: iw,
                out_weight: ow,
                total_weight: iw + ow,
                neighbors: nbrs.len(),
            }
        })
        .collect();
    hub_files.sort_by(|a, b| {
        b.total_weight
            .total_cmp(&a.total_weight)
            .then_with(|| b.neighbors.cmp(&a.neighbors))
            .then_with(|| a.path.cmp(&b.path))
    });
    hub_files.truncate(top);

    pairs.sort_by(|a, b| {
        b.weight
            .total_cmp(&a.weight)
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
    });
    pairs.truncate(top);

    (hub_files, pairs)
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
    fn test_summarize_graph_ranks_hubs_and_filters_invalid_edges() {
        let edges = vec![
            ("a.rs".to_string(), "core.rs".to_string(), 3.0),
            ("b.rs".to_string(), "core.rs".to_string(), 2.0),
            ("a.rs".to_string(), "b.rs".to_string(), 1.0),
            ("self.rs".to_string(), "self.rs".to_string(), 99.0),
            ("bad.rs".to_string(), "core.rs".to_string(), f64::NAN),
            ("zero.rs".to_string(), "core.rs".to_string(), 0.0),
        ];

        let (hubs, pairs) = summarize_graph(&edges, 2);
        assert_eq!(hubs.len(), 2);
        assert_eq!(hubs[0].path, "core.rs");
        assert!((hubs[0].in_weight - 5.0).abs() < 1e-9);
        assert!((hubs[0].out_weight - 0.0).abs() < 1e-9);
        assert_eq!(hubs[0].neighbors, 2);
        assert_eq!(hubs[1].path, "a.rs");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].from, "a.rs");
        assert_eq!(pairs[0].to, "core.rs");
    }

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
