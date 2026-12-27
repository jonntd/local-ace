use crate::storage::sqlite::SqliteStore;
use ace_core::error::AceResult;
use serde::Serialize;
use std::collections::HashMap;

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

pub fn build_repo_report(
    store: &SqliteStore,
    workspace_root: &str,
    embedding_provider: &str,
    top: usize,
) -> AceResult<RepoReport> {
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
}
