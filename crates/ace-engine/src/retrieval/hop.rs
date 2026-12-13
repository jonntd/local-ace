use std::collections::{HashMap, HashSet};

use ace_core::error::AceResult;
use ace_core::model::SearchHit;

use crate::retrieval::pipeline::sort_hits;
use crate::storage::sqlite::SqliteStore;

/// Decay applied to a one-hop neighbor's score relative to the hit it came from.
const HOP_DECAY: f64 = 0.30;
/// Only the strongest hits seed the expansion. A rank-4 hit is already a weak
/// signal, and every extra seed multiplies the candidates without improving them.
const HOP_PARENT_LIMIT: usize = 3;
/// Hard cap on chunks added by one expansion: a well-connected symbol must not
/// flood the reply with its neighborhood.
const HOP_MAX_ADDED: usize = 8;
/// Neighbor rows scanned before the per-query cap applies.
const HOP_CANDIDATE_SCAN: usize = 40;

/// Expand `hits` with one graph hop from the strongest hits (PRD §2.1 "受控 1-Hop").
///
/// Searching for `A` should surface what `A` calls -- and what calls it -- even
/// when neither body contains the query text; that is the gap between "mentions
/// the word" and "is the thing the word names". Neighbors are scored
/// `parent_score * HOP_DECAY * edge_confidence`, so a hop hit always ranks below
/// its own parent and competes only with weak direct hits. Chunks already present
/// are never re-added: a direct hit is strictly better evidence than a hop to the
/// same chunk, and re-adding would double-count one chunk's relevance.
pub fn expand_one_hop(store: &SqliteStore, hits: &mut Vec<SearchHit>) -> AceResult<()> {
    if hits.is_empty() {
        return Ok(());
    }
    // The parents must be the strongest hits, whatever the caller's order was
    // (the fused map iterates in hash order). Sorting here also means the reply
    // keeps a deterministic order when nothing is added.
    sort_hits(hits);
    let parents: Vec<(i64, f64)> = hits
        .iter()
        .filter_map(|h| h.symbol_id.map(|sid| (sid, h.score)))
        .take(HOP_PARENT_LIMIT)
        .collect();
    if parents.is_empty() {
        return Ok(());
    }
    let parent_score: HashMap<i64, f64> = parents.iter().copied().collect();
    let seeds: Vec<i64> = parents.iter().map(|(sid, _)| *sid).collect();
    let existing: HashSet<i64> = hits.iter().map(|h| h.chunk_id).collect();

    // One chunk can be adjacent to several seeds; keep its best-scoring entry so
    // a neighbor of two parents is not listed twice and does not inherit the
    // weaker parent's decay.
    let mut best: HashMap<i64, (SearchHit, f64)> = HashMap::new();
    for (chunk, confidence, seed) in store.neighbor_chunks(&seeds, HOP_CANDIDATE_SCAN)? {
        if existing.contains(&chunk.id) {
            continue;
        }
        let Some(base) = parent_score.get(&seed) else {
            continue;
        };
        let score = base * HOP_DECAY * confidence;
        let hit = SearchHit {
            chunk_id: chunk.id,
            file_id: chunk.file_id,
            symbol_id: chunk.primary_symbol_id,
            rel_path: chunk.rel_path,
            symbol_name: chunk.symbol_name,
            start_line: chunk.start_line,
            end_line: chunk.end_line,
            content: chunk.content,
            score,
            sources: vec!["hop".into()],
        };
        match best.get(&chunk.id) {
            Some((_, s)) if *s >= score => {}
            _ => {
                best.insert(chunk.id, (hit, score));
            }
        }
    }
    if best.is_empty() {
        return Ok(());
    }

    let mut candidates: Vec<(SearchHit, f64)> = best.into_values().collect();
    // Strongest hop first; ties break by chunk id so the cap keeps a stable set
    // instead of whichever HashMap order won the round.
    candidates.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.chunk_id.cmp(&b.0.chunk_id))
    });
    hits.extend(
        candidates
            .into_iter()
            .take(HOP_MAX_ADDED)
            .map(|(hit, _)| hit),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decay and the cap are the two knobs that keep this "受控": the constants
    /// are asserted here so a tuning change is a visible decision, not a drift. A
    /// violating change fails the build, not just this test.
    #[test]
    fn test_hop_constants_keep_the_expansion_controlled() {
        const {
            assert!(
                HOP_DECAY > 0.0 && HOP_DECAY < 0.5,
                "a hop hit must not rival a direct hit"
            );
        }
        const {
            assert!(
                HOP_MAX_ADDED >= 1 && HOP_MAX_ADDED <= 10,
                "the cap must stay bounded"
            );
        }
        const { assert!(HOP_PARENT_LIMIT == 3, "PRD risk note pins top-3 seeding") };
    }
}
