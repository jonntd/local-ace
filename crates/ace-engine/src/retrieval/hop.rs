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
    // `hits` is score-sorted, so the first entry for a symbol is its strongest hit. A large
    // symbol can span several chunks and contribute duplicate `symbol_id`s; a plain
    // `collect()` let the weaker duplicate overwrite the stronger parent and lower every
    // neighbor's decay base.
    let mut parent_score: HashMap<i64, f64> = HashMap::new();
    let mut seeds: Vec<i64> = Vec::new();
    for (sid, score) in parents {
        if let std::collections::hash_map::Entry::Vacant(entry) = parent_score.entry(sid) {
            entry.insert(score);
            seeds.push(sid);
        }
    }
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

    /// A large symbol can be split across several chunks, so two hits can share the same
    /// `symbol_id` with different scores. The parent's decay base must be the strongest hit
    /// for that symbol: the weaker duplicate used to overwrite it in the score map, and the
    /// hop neighbor then inherited the weaker parent's score.
    #[test]
    fn test_a_weaker_duplicate_hit_does_not_lower_the_parents_hop_score() {
        let dir = std::env::temp_dir().join(format!(
            "ace_hop_duplicate_parent_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
                   VALUES (1, 'src/a.rs', 'rust', 1, 0, X'01', 'ready', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
                   VALUES (100, 1, 'a', 'a', 'function', 'fn a()', 'public', 1, 4, 0, 40),
                          (101, 1, 'b', 'b', 'function', 'fn b()', 'public', 5, 6, 41, 50);
                 INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 100, 'src/a.rs', 'a', X'02', 1, 2, 4, 'fn a() {', 'fn a'),
                          (11, 1, 101, 'src/a.rs', 'b', X'03', 5, 6, 4, 'fn b() {}', 'fn b'),
                          (12, 1, 100, 'src/a.rs', 'a', X'04', 3, 4, 4, '}', '');
                 INSERT INTO edges(src_file_id, src_symbol_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
                   VALUES (1, 100, 101, 'b', NULL, 0, 'calls', 2, 1.0, 'ast');",
            )
            .unwrap();

        let hit = |chunk_id, score| SearchHit {
            chunk_id,
            file_id: 1,
            symbol_id: Some(100),
            rel_path: "src/a.rs".to_string(),
            symbol_name: "a".to_string(),
            start_line: 1,
            end_line: 2,
            content: "fn a() {}".to_string(),
            score,
            sources: vec!["lex".to_string()],
        };
        let mut hits = vec![hit(10, 10.0), hit(12, 5.0)];

        expand_one_hop(&store, &mut hits).unwrap();

        let hop = hits
            .iter()
            .find(|h| h.chunk_id == 11)
            .expect("the callee chunk must be added by the hop");
        let expected = 10.0 * HOP_DECAY * 1.0;
        assert!(
            (hop.score - expected).abs() < 1e-9,
            "the hop must decay the strongest parent hit ({expected}), got {}",
            hop.score
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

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
