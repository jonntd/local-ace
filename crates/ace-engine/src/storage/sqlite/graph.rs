use super::{EdgeSnapshot, SqliteStore, NEIGHBOUR_QUERY_LIMIT};
use ace_core::error::{AceError, AceResult};
use ace_core::model::{ChunkRecord, EdgeRecord, GitDecisionRecord};
use rusqlite::params;
use std::collections::HashMap;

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
                // 1.0, which is the `calls` weight. `reexports` and `imports` have no writer
                // yet; if one is added, its weight has to be added here in the same commit,
                // otherwise it silently ranks like a call.
                "SELECT sf.rel_path, df.rel_path,
                        SUM(e.confidence * CASE e.edge_kind
                            WHEN 'implements'   THEN 1.4
                            WHEN 'extends'      THEN 1.4
                            WHEN 'instantiates' THEN 1.0
                            WHEN 'references'   THEN 0.6
                            ELSE 1.0 END)
                 FROM edges e
                 JOIN files sf ON sf.id = e.src_file_id
                 JOIN files df ON df.id = e.dst_file_id
                 WHERE e.src_file_id != e.dst_file_id
                 GROUP BY sf.rel_path, df.rel_path",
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
        let mut stmt = self
            .conn
            .prepare(&format!(
                // `edge_kind = 'calls'` keeps this tool reporting call sites, which is what its
                // output promises. Subtype edges (`extends` / `implements` / `instantiates` /
                // `references`) exist for the PageRank coupling graph; presenting a subclass as
                // a "caller" would be a different claim, and changing the rendered output is a
                // separate decision from enriching the graph.
                "SELECT sf.rel_path, ss.name, df.rel_path, e.dst_name_hint,
                        e.edge_kind, e.call_line, e.confidence, e.source
                 FROM edges e
                 JOIN files sf ON sf.id = e.src_file_id
                 LEFT JOIN symbols ss ON ss.id = e.src_symbol_id
                 LEFT JOIN files df ON df.id = e.dst_file_id
                 LEFT JOIN symbols ds ON ds.id = e.dst_symbol_id
                 WHERE e.edge_kind = 'calls'
                   AND (e.dst_name_hint = ?1 OR ds.name = ?1 OR ds.qualified_name = ?1)
                   AND (?2 IS NULL OR df.rel_path = ?2)
                 ORDER BY e.confidence DESC, sf.rel_path ASC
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
                 ORDER BY e.confidence DESC, e.call_line ASC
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

    pub fn get_git_decisions_for_files(
        &self,
        paths: &[String],
        limit: usize,
    ) -> AceResult<Vec<GitDecisionRecord>> {
        if paths.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT d.commit_hash, d.author_time, d.decision_type, d.subject, f.rel_path
                 FROM git_decisions d
                 JOIN git_decision_files f ON f.commit_hash = d.commit_hash
                 WHERE f.rel_path = ?1
                 ORDER BY d.author_time DESC
                 LIMIT ?2",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        for p in paths {
            let rows = stmt
                .query_map(params![p, limit as i64], |r| {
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
                out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }
}
