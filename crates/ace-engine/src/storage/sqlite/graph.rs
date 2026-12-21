use super::{EdgeSnapshot, SqliteStore, NEIGHBOUR_QUERY_LIMIT};
use ace_core::error::{AceError, AceResult};
use ace_core::model::{ChunkRecord, EdgeRecord, GitDecisionRecord};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

impl SqliteStore {
    /// Weighted inter-file coupling graph combining AST/SCIP edges and Git co-change pairs.
    pub fn load_weighted_file_graph(&self) -> AceResult<Vec<(String, String, f64)>> {
        let mut edges_vec: Vec<(String, String, f64)> = Vec::new();
        let mut stmt = self
            .conn
            .prepare(
                // PRD §7.3 gives each edge kind its own weight: implements/extends 1.4,
                // reexports 1.2, calls 1.0, imports 0.7, references 0.6. Only the kinds the
                // writers actually emit are listed here -- an unlisted kind falls through to
                // 1.0, which is the `calls` weight. Every kind in the PRD §5.8 domain now has
                // a writer; a future kind has to land here in the same commit, otherwise it
                // silently ranks like a call.
                "SELECT sf.rel_path, df.rel_path, g.weight
                 FROM (
                     SELECT src_file_id, dst_file_id,
                            SUM(confidence * CASE edge_kind
                                WHEN 'implements'   THEN 1.4
                                WHEN 'extends'      THEN 1.4
                                WHEN 'reexports'    THEN 1.2
                                WHEN 'instantiates' THEN 1.0
                                WHEN 'references'   THEN 0.6
                                WHEN 'imports'      THEN 0.7
                                ELSE 1.0 END) AS weight
                     FROM edges
                     WHERE dst_file_id IS NOT NULL AND src_file_id != dst_file_id
                     GROUP BY src_file_id, dst_file_id
                 ) g
                 JOIN files sf ON sf.id = g.src_file_id
                 JOIN files df ON df.id = g.dst_file_id",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for r in rows {
            edges_vec.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }

        let mut co_stmt = self
            .conn
            .prepare("SELECT file_a, file_b, weight FROM git_cochange")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let co_rows: Vec<(String, String, f64)> = co_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| AceError::Storage(e.to_string()))?;
        // PRD §7.3: the co-change weight enters *normalised*, with coefficient 0.35. The
        // stored value is a decayed commit count with no upper bound, so a pair touched by
        // 200 commits used to weigh 70 against structural edges that sit around 1.0-2.0 and
        // owned the whole walk. Dividing by the larger endpoint's total co-change mass maps
        // every pair into (0, 1] and keeps the relation symmetric (the pagerank walks each
        // edge in both directions), which also caps each file's outgoing co-change pull at
        // 0.35. A per-destination sum alone would not do that: a hub co-changed only with
        // single-partner leaves would push 100 * 0.35 out of its own node. A global maximum
        // instead of per-endpoint sums would zero every weight in a cold repository whose
        // history holds a single pair.
        let mut cochange_mass: HashMap<String, f64> = HashMap::new();
        for (a, b, w) in &co_rows {
            *cochange_mass.entry(a.clone()).or_insert(0.0) += *w;
            *cochange_mass.entry(b.clone()).or_insert(0.0) += *w;
        }
        for (a, b, w) in co_rows {
            let denom = cochange_mass
                .get(&a)
                .copied()
                .unwrap_or(0.0)
                .max(cochange_mass.get(&b).copied().unwrap_or(0.0));
            if denom > 0.0 {
                edges_vec.push((a, b, (w / denom) * 0.35));
            }
        }
        Ok(edges_vec)
    }

    /// Snapshot of every edge for incremental-vs-cold equivalence verification.
    pub fn dump_edge_snapshots(&self) -> AceResult<Vec<EdgeSnapshot>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT sf.rel_path, e.dst_name_hint, e.call_line,
                        COALESCE(tf.rel_path, ''), COALESCE(ts.qualified_name, ''),
                        e.confidence
                 FROM edges e
                 JOIN files sf ON sf.id = e.src_file_id
                 LEFT JOIN files tf ON tf.id = e.dst_file_id
                 LEFT JOIN symbols ts ON ts.id = e.dst_symbol_id",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, u32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    (r.get::<_, f64>(5)? * 1000.0).round() as i64,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Resolved `(src_path, call_line, dst_name_hint)` tuples for SCIP precision/recall evaluation.
    pub fn dump_resolved_edge_keys(&self) -> AceResult<Vec<(String, u32, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT sf.rel_path, e.call_line, e.dst_name_hint
                 FROM edges e JOIN files sf ON sf.id = e.src_file_id
                 WHERE e.dst_symbol_id IS NOT NULL",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, u32>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// One-hop graph neighbors of `seeds`, as their definition chunks.
    ///
    /// Both directions count as one hop: a callee (`A` calls `B`) and a caller
    /// (`C` calls `A`) are each adjacent to `A`. Rows carry the edge confidence
    /// and the seed they connect to, so the caller can decay each neighbor by
    /// its own parent's score instead of the whole set's best. `MAX(conf)` per
    /// (chunk, seed) stands in for "strongest edge" when several edges connect
    /// the same pair -- the neighbor channel only needs one number.
    ///
    /// Ordered by confidence then chunk id so the per-query cap that the caller
    /// applies downstream keeps a deterministic set. Both predicates ride
    /// `idx_edges_src_sym` / `idx_edges_dst_sym`.
    pub fn neighbor_chunks(
        &self,
        seeds: &[i64],
        limit: usize,
    ) -> AceResult<Vec<(ChunkRecord, f64, i64)>> {
        if seeds.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", seeds.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT chunk_id, MAX(conf) AS conf, seed FROM (
                 SELECT c.id AS chunk_id, e.confidence AS conf, e.src_symbol_id AS seed
                 FROM edges e JOIN chunks c ON c.primary_symbol_id = e.dst_symbol_id
                 WHERE e.src_symbol_id IN ({ph}) AND e.dst_symbol_id IS NOT NULL
                 UNION ALL
                 SELECT c.id AS chunk_id, e.confidence AS conf, e.dst_symbol_id AS seed
                 FROM edges e JOIN chunks c ON c.primary_symbol_id = e.src_symbol_id
                 WHERE e.dst_symbol_id IN ({ph}) AND e.src_symbol_id IS NOT NULL
             )
             GROUP BY chunk_id, seed
             ORDER BY conf DESC, chunk_id ASC
             LIMIT ?",
            ph = placeholders
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(
                    seeds
                        .iter()
                        .chain(seeds.iter())
                        .copied()
                        .chain(std::iter::once(limit as i64)),
                ),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut ranked: Vec<(i64, f64, i64)> = Vec::new();
        for r in rows {
            ranked.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        if ranked.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = ranked.iter().map(|(id, _, _)| *id).collect();
        let chunks = self.get_chunks_by_ids(&ids)?;
        let mut out = Vec::with_capacity(ranked.len());
        for (id, conf, seed) in ranked {
            // Cloned rather than removed: the same chunk can legitimately appear
            // once per adjacent seed, and the caller picks the better-scoring
            // pair. A chunk deleted between the two statements is dropped.
            if let Some(chunk) = chunks.get(&id) {
                out.push((chunk.clone(), conf, seed));
            }
        }
        Ok(out)
    }

    /// Callers of `symbol_name`. When `file_hint` is given, only callers of the definition
    /// that lives in that file are returned -- without it, a name defined in several files
    /// merges every definition's call sites into one indistinguishable list.
    pub fn find_callers(
        &self,
        symbol_name: &str,
        file_hint: Option<&str>,
    ) -> AceResult<Vec<EdgeRecord>> {
        // Split into a UNION of two indexed lookups instead of a single `OR` across `edges`
        // and `LEFT JOIN symbols`: SQLite cannot use either `idx_edges_dst_sym` or
        // `idx_edges_unresolved` under that `OR`, so it scanned all 818k edges on ZCodium
        // (403.8 ms -> 0.46 ms, 881x faster, identical rows).
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT src_rel, src_name, dst_rel, dst_hint,
                        edge_kind, call_line, confidence, source
                 FROM (
                     SELECT e.id AS eid, sf.rel_path AS src_rel, ss.name AS src_name,
                            df.rel_path AS dst_rel, e.dst_name_hint AS dst_hint,
                            e.edge_kind AS edge_kind, e.call_line AS call_line,
                            e.confidence AS confidence, e.source AS source
                     FROM symbols ds
                     JOIN edges e ON e.dst_symbol_id = ds.id
                     JOIN files sf ON sf.id = e.src_file_id
                     LEFT JOIN symbols ss ON ss.id = e.src_symbol_id
                     LEFT JOIN files df ON df.id = e.dst_file_id
                     WHERE (ds.name = ?1 OR ds.qualified_name = ?1)
                       AND e.edge_kind = 'calls'
                       AND (?2 IS NULL OR df.rel_path = ?2)
                     UNION
                     SELECT e.id AS eid, sf.rel_path AS src_rel, ss.name AS src_name,
                            df.rel_path AS dst_rel, e.dst_name_hint AS dst_hint,
                            e.edge_kind AS edge_kind, e.call_line AS call_line,
                            e.confidence AS confidence, e.source AS source
                     FROM edges e
                     JOIN files sf ON sf.id = e.src_file_id
                     LEFT JOIN symbols ss ON ss.id = e.src_symbol_id
                     LEFT JOIN files df ON df.id = e.dst_file_id
                     WHERE e.dst_symbol_id IS NULL
                       AND e.dst_name_hint = ?1
                       AND e.edge_kind = 'calls'
                       AND (?2 IS NULL OR df.rel_path = ?2)
                 )
                 ORDER BY confidence DESC, src_rel ASC, call_line ASC, eid ASC
                 LIMIT {}",
                NEIGHBOUR_QUERY_LIMIT
            ))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![symbol_name, file_hint], |row| {
                Ok(EdgeRecord {
                    src_file_path: row.get(0)?,
                    src_symbol_name: row.get(1)?,
                    dst_file_path: row.get(2)?,
                    dst_symbol_name: row.get(3)?,
                    edge_kind: row.get(4)?,
                    call_line: row.get(5)?,
                    confidence: row.get(6)?,
                    source: row.get(7)?,
                })
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Callees of `symbol_name`. `file_hint` restricts to the definition in that file.
    pub fn find_callees(
        &self,
        symbol_name: &str,
        file_hint: Option<&str>,
    ) -> AceResult<Vec<EdgeRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                // Mirrors `find_callers`: call sites only, for the same reason.
                "SELECT sf.rel_path, ss.name, df.rel_path, e.dst_name_hint,
                        e.edge_kind, e.call_line, e.confidence, e.source
                 FROM edges e
                 JOIN files sf ON sf.id = e.src_file_id
                 JOIN symbols ss ON ss.id = e.src_symbol_id
                 LEFT JOIN files df ON df.id = e.dst_file_id
                 WHERE e.edge_kind = 'calls'
                   AND (ss.name = ?1 OR ss.qualified_name = ?1)
                   AND (?2 IS NULL OR sf.rel_path = ?2)
                 ORDER BY e.confidence DESC, e.call_line ASC, sf.rel_path ASC,
                          e.dst_name_hint ASC, e.id ASC
                 LIMIT {}",
                NEIGHBOUR_QUERY_LIMIT
            ))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![symbol_name, file_hint], |row| {
                Ok(EdgeRecord {
                    src_file_path: row.get(0)?,
                    src_symbol_name: row.get(1)?,
                    dst_file_path: row.get(2)?,
                    dst_symbol_name: row.get(3)?,
                    edge_kind: row.get(4)?,
                    call_line: row.get(5)?,
                    confidence: row.get(6)?,
                    source: row.get(7)?,
                })
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Git decisions touching any of `paths`, newest first, capped at `limit` rows.
    ///
    /// The caller's list is not a set: `ace_find_references` builds it by pushing
    /// `src_file_path` once per emitted caller edge, so a symbol called forty times from one
    /// file names that path forty times. Querying per occurrence and stopping at `limit` made
    /// the same file's handful of commits fill the whole budget, listed over and over, while
    /// every other file in the list was never reached -- the reply showed duplicate history
    /// and silently hid the rest. Each distinct path is visited once.
    pub fn get_git_decisions_for_files(
        &self,
        paths: &[String],
        limit: usize,
    ) -> AceResult<Vec<GitDecisionRecord>> {
        if paths.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        const MAX_PARAMS: usize = 500;
        let mut unique: Vec<&str> = Vec::with_capacity(paths.len());
        let mut visited: HashSet<&str> = HashSet::with_capacity(paths.len());
        for p in paths {
            if visited.insert(p.as_str()) {
                unique.push(p.as_str());
            }
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut by_commit: std::collections::HashMap<String, GitDecisionRecord> =
            std::collections::HashMap::new();
        for batch in unique.chunks(MAX_PARAMS) {
            let placeholders = (1..=batch.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT d.commit_hash, d.author_time, d.decision_type, d.subject, MIN(f.rel_path)
                 FROM git_decisions d
                 JOIN git_decision_files f ON f.commit_hash = d.commit_hash
                 WHERE f.rel_path IN ({placeholders})
                 GROUP BY d.commit_hash
                 ORDER BY d.author_time DESC, d.commit_hash DESC
                 LIMIT ?{}",
                batch.len() + 1
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let mut bind_vals: Vec<rusqlite::types::Value> = batch
                .iter()
                .map(|s| rusqlite::types::Value::Text((*s).to_string()))
                .collect();
            bind_vals.push(rusqlite::types::Value::Integer(lim));
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                    Ok(GitDecisionRecord {
                        commit_hash: r.get(0)?,
                        author_time: r.get(1)?,
                        decision_type: r.get(2)?,
                        subject: r.get(3)?,
                        rel_path: r.get(4)?,
                    })
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let rec = r.map_err(|e| AceError::Storage(e.to_string()))?;
                by_commit
                    .entry(rec.commit_hash.clone())
                    .and_modify(|existing| {
                        if rec.rel_path < existing.rel_path {
                            existing.rel_path = rec.rel_path.clone();
                        }
                    })
                    .or_insert(rec);
            }
        }
        let mut out: Vec<GitDecisionRecord> = by_commit.into_values().collect();
        out.sort_by(|a, b| {
            b.author_time
                .cmp(&a.author_time)
                .then_with(|| b.commit_hash.cmp(&a.commit_hash))
        });
        out.truncate(limit);
        Ok(out)
    }
}
