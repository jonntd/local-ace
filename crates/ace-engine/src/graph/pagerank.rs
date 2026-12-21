use std::collections::HashMap;

pub fn personalized_pagerank(
    edges: &[(String, String, f64)],
    seeds: &[String],
    limit: usize,
) -> Vec<(String, f64)> {
    let mut nodes: HashMap<String, usize> = HashMap::new();
    let mut rev_nodes: Vec<String> = Vec::new();
    let mut get_id = |name: &str| -> usize {
        if let Some(&id) = nodes.get(name) {
            id
        } else {
            let id = rev_nodes.len();
            nodes.insert(name.to_string(), id);
            rev_nodes.push(name.to_string());
            id
        }
    };

    for s in seeds {
        get_id(s);
    }
    let mut adj: Vec<Vec<(usize, f64)>> = Vec::new();
    for (u, v, w) in edges {
        let uid = get_id(u);
        let vid = get_id(v);
        let needed = uid.max(vid) + 1;
        if adj.len() < needed {
            adj.resize_with(needed, Vec::new);
        }
        if w.is_finite() && *w > 0.0 {
            adj[uid].push((vid, *w));
            adj[vid].push((uid, *w * 0.8));
        }
    }
    let n = rev_nodes.len();
    if n == 0 || seeds.is_empty() {
        return Vec::new();
    }
    if adj.len() < n {
        adj.resize_with(n, Vec::new);
    }

    let mut p = vec![0.0f64; n];
    let seed_w = 1.0 / (seeds.len() as f64);
    for s in seeds {
        if let Some(&id) = nodes.get(s) {
            p[id] += seed_w;
        }
    }

    let alpha = 0.85;
    let mut rank = p.clone();
    for _ in 0..20 {
        let mut next = vec![0.0f64; n];
        for i in 0..n {
            next[i] = (1.0 - alpha) * p[i];
        }
        for u in 0..n {
            let out_sum: f64 = adj[u].iter().map(|(_, w)| *w).sum();
            if out_sum.is_finite() && out_sum > 0.0 {
                for &(v, w) in &adj[u] {
                    next[v] += alpha * rank[u] * (w / out_sum);
                }
            }
        }
        rank = next;
    }

    let mut ranked: Vec<(String, f64)> = rank
        .into_iter()
        .enumerate()
        .map(|(i, score)| (rev_nodes[i].clone(), score))
        // A score of zero means the random walk never reached the node -- the seed file is
        // isolated, or its component is disconnected from the rest. Returning those as
        // "related files" gave `ace_related_files` an arbitrary ten entries whenever the seed
        // was a leaf, complete with their exported symbols and git history.
        .filter(|(name, score)| !seeds.contains(name) && *score > 0.0)
        .collect();

    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            // Node ids follow edge order, which comes from unordered SQL rows. Without a
            // path tiebreak, symmetric neighbors swapped places between runs.
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(limit);
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ppr_ranks_direct_neighbor_highest() {
        let edges = vec![
            ("a.rs".into(), "b.rs".into(), 1.0),
            ("b.rs".into(), "c.rs".into(), 0.5),
        ];
        let res = personalized_pagerank(&edges, &["a.rs".into()], 5);
        assert_eq!(res[0].0, "b.rs");
        assert!(res[0].1 > res[1].1);
    }

    /// Equal PPR scores used to keep whatever order the edge slice arrived in, and that
    /// slice comes from unordered SQL rows. Two symmetric neighbors must come back in path
    /// order regardless of which edge was listed first.
    #[test]
    fn test_related_file_ties_break_by_path_not_edge_order() {
        let first = personalized_pagerank(
            &[
                ("c.rs".into(), "a.rs".into(), 1.0),
                ("b.rs".into(), "a.rs".into(), 1.0),
            ],
            &["a.rs".into()],
            5,
        );
        let second = personalized_pagerank(
            &[
                ("b.rs".into(), "a.rs".into(), 1.0),
                ("c.rs".into(), "a.rs".into(), 1.0),
            ],
            &["a.rs".into()],
            5,
        );
        let names =
            |r: &[(String, f64)]| -> Vec<String> { r.iter().map(|(n, _)| n.clone()).collect() };
        assert_eq!(
            names(&first),
            names(&second),
            "ties must not depend on edge order"
        );
        assert_eq!(names(&first), vec!["b.rs".to_string(), "c.rs".to_string()]);
    }

    #[test]
    fn test_infinite_edge_weights_do_not_poison_pagerank_with_nan() {
        let edges = vec![
            ("a.rs".to_string(), "b.rs".to_string(), f64::INFINITY),
            ("a.rs".to_string(), "c.rs".to_string(), 1.0),
        ];
        let ranked = personalized_pagerank(&edges, &["a.rs".to_string()], 10);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, "c.rs");
        assert!(ranked[0].1.is_finite());
    }
}
