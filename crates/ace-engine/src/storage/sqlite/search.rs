use super::{path_prefix_filters, SqliteStore};
use ace_core::error::{AceError, AceResult};
use ace_core::model::{ChunkRecord, SymbolRecord};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

impl SqliteStore {
    pub fn fts_search(
        &self,
        fts_query: &str,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> AceResult<Vec<(ChunkRecord, f64)>> {
        if fts_query.trim().is_empty() {
            return Ok(Vec::new());
        }
        // One file may contribute at most a few chunks to the candidate pool.
        //
        // A long prose file is a natural magnet: it repeats the vocabulary of every query
        // about the system, so it used to fill most of the top 40 and starve the rest of the
        // corpus. Capping per file costs nothing for file-level recall -- the right file only
        // needs one chunk in the pool -- and makes the ranking depend on the corpus rather
        // than on whichever document happens to be largest.
        // `bm25()` is an FTS5 auxiliary function: it is only callable where the FTS table is
        // the primary FROM, and not from inside a window's ORDER BY. Hence the extra nesting
        // level -- score first, then rank within each file, then filter.
        //
        // The inner `LIMIT` is a scan bound, not the result size: a broad query can match the
        // whole corpus (a fifteen-term `OR` matched all 12,000 chunks of the scale fixture),
        // and ranking every one of them to return forty is pure waste. Two hundred scored
        // rows still leave enough distinct files after the per-file cap.
        const MAX_CHUNKS_PER_FILE: i64 = 3;
        const POOL_SCAN_LIMIT: i64 = 200;
        // The scan reads up to `POOL_SCAN_LIMIT` rows to return at most `limit`. Selecting
        // `content` and `pretokenized` for all of them pulled ~200 KB of text to use ~40
        // rows' worth: on a 26k-chunk corpus that was 2.4 ms of a 6.7 ms query. The inner
        // query now carries only what ranking and the per-file cap need, and the full
        // records are fetched by id afterwards.
        let sql = if path_prefix.is_some() {
            "SELECT id, rank
             FROM (
                 SELECT scored.*,
                        ROW_NUMBER() OVER (
                            PARTITION BY scored.file_id
                            ORDER BY scored.rank ASC, scored.id ASC
                        ) AS file_rank
                 FROM (
                     SELECT c.id AS id, c.file_id AS file_id,
                            bm25(chunks_fts, 2.0, 3.0, 1.0) AS rank
                     FROM chunks_fts
                     JOIN chunks c ON c.id = chunks_fts.rowid
                     WHERE chunks_fts MATCH ?1 AND (c.rel_path = ?2 OR c.rel_path LIKE ?6 ESCAPE '\\')
                     ORDER BY rank ASC, id ASC
                     LIMIT ?5
                 ) AS scored
             ) WHERE file_rank <= ?4
             ORDER BY rank ASC, id ASC
             LIMIT ?3"
        } else {
            "SELECT id, rank
             FROM (
                 SELECT scored.*,
                        ROW_NUMBER() OVER (
                            PARTITION BY scored.file_id
                            ORDER BY scored.rank ASC, scored.id ASC
                        ) AS file_rank
                 FROM (
                     SELECT c.id AS id, c.file_id AS file_id,
                            bm25(chunks_fts, 2.0, 3.0, 1.0) AS rank
                     FROM chunks_fts
                     JOIN chunks c ON c.id = chunks_fts.rowid
                     WHERE chunks_fts MATCH ?1
                     ORDER BY rank ASC, id ASC
                     LIMIT ?4
                 ) AS scored
             ) WHERE file_rank <= ?3
             ORDER BY rank ASC, id ASC
             LIMIT ?2"
        };

        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut ranked: Vec<(i64, f64)> = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let rows = stmt
                .query_map(
                    params![
                        fts_query,
                        exact,
                        limit as i64,
                        MAX_CHUNKS_PER_FILE,
                        POOL_SCAN_LIMIT,
                        dir_like
                    ],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)),
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                ranked.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map(
                    params![
                        fts_query,
                        limit as i64,
                        MAX_CHUNKS_PER_FILE,
                        POOL_SCAN_LIMIT
                    ],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)),
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                ranked.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
        }

        if ranked.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
        let mut chunks = self.get_chunks_by_ids(&ids)?;
        let mut results = Vec::with_capacity(ranked.len());
        // Iterating `ranked` rather than the map keeps BM25 order; a chunk deleted between
        // the two statements is simply dropped instead of yielding a hole.
        for (id, rank) in ranked {
            if let Some(chunk) = chunks.remove(&id) {
                results.push((chunk, rank));
            }
        }
        Ok(results)
    }

    /// Definition chunks of every symbol whose name matches the query, independent
    /// of the BM25 pool -- the recall source of the `sym` RRF channel (A3).
    ///
    /// A definition crowded out of the top-40 lexical pool by its own call sites
    /// (forty short `save()` callers outrank the long `fn save` body under BM25
    /// length normalisation) is still returned here. The lookup deliberately
    /// rides `idx_symbols_name` + `idx_chunks_primary_symbol`: matching
    /// `chunks.symbol_name` directly has no index, and a lowercase-equality scan
    /// over every chunk cost milliseconds on a 26k-chunk corpus where this stays
    /// an index hit.
    ///
    /// Name variants tried, in order: the query as typed, its lowercase form,
    /// and its underscore form (`personalized pagerank` -> `personalized_pagerank`).
    /// A mixed-case symbol name queried in different casing misses this channel
    /// (`Save` for query "save"); the fast path still catches such a definition
    /// case-insensitively when the lexical pool already holds it.
    pub fn symbol_search(
        &self,
        query: &str,
        q_lower: &str,
        q_ident: &str,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> AceResult<Vec<ChunkRecord>> {
        // Dedup while preserving order: `IN` with repeated values still probes the
        // index once per value, and a single-word query makes all three identical.
        let mut variants: Vec<&str> = Vec::with_capacity(3);
        for v in [query.trim(), q_lower, q_ident] {
            if !v.is_empty() && !variants.contains(&v) {
                variants.push(v);
            }
        }
        if variants.is_empty() {
            return Ok(Vec::new());
        }
        let v0 = variants[0];
        // Padding with the first variant keeps the statement shape fixed at three
        // name slots; a repeated value matches the same rows, not more rows.
        let v1 = *variants.get(1).unwrap_or(&v0);
        let v2 = *variants.get(2).unwrap_or(&v0);
        let sql = if path_prefix.is_some() {
            "SELECT c.id, c.file_id, c.primary_symbol_id, c.rel_path, c.symbol_name,
                    c.start_line, c.end_line, c.non_ws_chars, c.content, c.pretokenized
             FROM symbols s
             JOIN chunks c ON c.primary_symbol_id = s.id
             WHERE s.name IN (?1, ?2, ?3)
               AND (c.rel_path = ?4 OR c.rel_path LIKE ?5 ESCAPE '\\')
             ORDER BY c.id ASC
             LIMIT ?6"
        } else {
            "SELECT c.id, c.file_id, c.primary_symbol_id, c.rel_path, c.symbol_name,
                    c.start_line, c.end_line, c.non_ws_chars, c.content, c.pretokenized
             FROM symbols s
             JOIN chunks c ON c.primary_symbol_id = s.id
             WHERE s.name IN (?1, ?2, ?3)
             ORDER BY c.id ASC
             LIMIT ?4"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let map_row = |row: &rusqlite::Row| -> rusqlite::Result<ChunkRecord> {
            Ok(ChunkRecord {
                id: row.get(0)?,
                file_id: row.get(1)?,
                primary_symbol_id: row.get(2)?,
                rel_path: row.get(3)?,
                symbol_name: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
                non_ws_chars: row.get::<_, i64>(7)? as usize,
                content: row.get(8)?,
                pretokenized: row.get(9)?,
            })
        };
        let mut out = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let rows = stmt
                .query_map(params![v0, v1, v2, exact, dir_like, limit as i64], map_row)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map(params![v0, v1, v2, limit as i64], map_row)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
        }
        Ok(out)
    }

    pub fn regex_search(
        &self,
        pattern: &str,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> AceResult<Vec<ChunkRecord>> {
        // `limit == 0` must mean zero results. Both loops below push first and then compare
        // `out.len() >= limit`, so a limit of 0 returned exactly one record -- reachable from
        // `retrieval.default_top_k = 0` or an explicit `max_results: 0`.
        if limit == 0 {
            return Ok(Vec::new());
        }
        let re = regex::Regex::new(pattern).map_err(|e| AceError::RegexInvalid(e.to_string()))?;
        let sql = if path_prefix.is_some() {
            "SELECT id, file_id, primary_symbol_id, rel_path, symbol_name,
                    start_line, end_line, non_ws_chars, content, pretokenized
             FROM chunks WHERE rel_path = ?1 OR rel_path LIKE ?2 ESCAPE '\\'"
        } else {
            "SELECT id, file_id, primary_symbol_id, rel_path, symbol_name,
                    start_line, end_line, non_ws_chars, content, pretokenized
             FROM chunks"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let map_row = |row: &rusqlite::Row| -> rusqlite::Result<ChunkRecord> {
            Ok(ChunkRecord {
                id: row.get(0)?,
                file_id: row.get(1)?,
                primary_symbol_id: row.get(2)?,
                rel_path: row.get(3)?,
                symbol_name: row.get(4)?,
                start_line: row.get(5)?,
                end_line: row.get(6)?,
                non_ws_chars: row.get::<_, i64>(7)? as usize,
                content: row.get(8)?,
                pretokenized: row.get(9)?,
            })
        };

        let mut out = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let rows = stmt
                .query_map(params![exact, dir_like], map_row)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let c = r.map_err(|e| AceError::Storage(e.to_string()))?;
                if re.is_match(&c.content) {
                    out.push(c);
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            let rows = stmt
                .query_map([], map_row)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let c = r.map_err(|e| AceError::Storage(e.to_string()))?;
                if re.is_match(&c.content) {
                    out.push(c);
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn get_chunk_ids_by_path_prefix(&self, path_prefix: &str) -> AceResult<HashSet<i64>> {
        let (exact, dir_like) = path_prefix_filters(path_prefix);
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM chunks WHERE rel_path = ?1 OR rel_path LIKE ?2 ESCAPE '\\'")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![exact, dir_like], |r| r.get::<_, i64>(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = HashSet::new();
        for r in rows {
            out.insert(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_symbols_by_path(&self, rel_path_prefix: &str) -> AceResult<Vec<SymbolRecord>> {
        let (exact, dir_like) = path_prefix_filters(rel_path_prefix);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.file_id, f.rel_path, s.parent_symbol_id, s.name, s.qualified_name,
                        s.kind, s.signature, s.visibility, s.start_line, s.end_line,
                        s.start_byte, s.end_byte, s.arity
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE f.rel_path = ?1 OR f.rel_path LIKE ?2 ESCAPE '\\'
                 ORDER BY f.rel_path ASC, s.start_line ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![exact, dir_like], |row| {
                Ok(SymbolRecord {
                    id: row.get(0)?,
                    file_id: row.get(1)?,
                    rel_path: row.get(2)?,
                    parent_symbol_id: row.get(3)?,
                    name: row.get(4)?,
                    qualified_name: row.get(5)?,
                    kind: row.get(6)?,
                    signature: row.get(7)?,
                    visibility: row.get(8)?,
                    start_line: row.get(9)?,
                    end_line: row.get(10)?,
                    start_byte: row.get::<_, i64>(11)? as usize,
                    end_byte: row.get::<_, i64>(12)? as usize,
                    arity: row.get(13)?,
                })
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn get_chunk_by_id(&self, id: i64) -> AceResult<Option<ChunkRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, file_id, primary_symbol_id, rel_path, symbol_name,
                        start_line, end_line, non_ws_chars, content, pretokenized
                 FROM chunks WHERE id = ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut rows = stmt
            .query_map(params![id], |row| {
                Ok(ChunkRecord {
                    id: row.get(0)?,
                    file_id: row.get(1)?,
                    primary_symbol_id: row.get(2)?,
                    rel_path: row.get(3)?,
                    symbol_name: row.get(4)?,
                    start_line: row.get(5)?,
                    end_line: row.get(6)?,
                    non_ws_chars: row.get::<_, i64>(7)? as usize,
                    content: row.get(8)?,
                    pretokenized: row.get(9)?,
                })
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        if let Some(r) = rows.next() {
            Ok(Some(r.map_err(|e| AceError::Storage(e.to_string()))?))
        } else {
            Ok(None)
        }
    }

    /// Fetch many chunks in one round trip.
    ///
    /// The semantic channel used to call [`Self::get_chunk_by_id`] once per vector hit: forty
    /// prepared statements and forty row decodes for a single query, each carrying a full
    /// chunk body. Batching turns that into one statement per 500 ids.
    ///
    /// Ids that no longer exist are simply absent from the map -- a chunk can be deleted by a
    /// concurrent reconcile between the vector search and the row fetch, and that is a miss,
    /// not an error.
    pub fn get_chunks_by_ids(&self, ids: &[i64]) -> AceResult<HashMap<i64, ChunkRecord>> {
        let mut out: HashMap<i64, ChunkRecord> = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(out);
        }
        // Modern SQLite allows 32766 bound variables, but older bundled builds allow 999.
        // 500 keeps this portable and bounds the statement's own size.
        const MAX_PARAMS: usize = 500;
        for batch in ids.chunks(MAX_PARAMS) {
            let placeholders = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, file_id, primary_symbol_id, rel_path, symbol_name,
                        start_line, end_line, non_ws_chars, content, pretokenized
                 FROM chunks WHERE id IN ({})",
                placeholders
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(batch.iter().copied()), |row| {
                    Ok(ChunkRecord {
                        id: row.get(0)?,
                        file_id: row.get(1)?,
                        primary_symbol_id: row.get(2)?,
                        rel_path: row.get(3)?,
                        symbol_name: row.get(4)?,
                        start_line: row.get(5)?,
                        end_line: row.get(6)?,
                        non_ws_chars: row.get::<_, i64>(7)? as usize,
                        content: row.get(8)?,
                        pretokenized: row.get(9)?,
                    })
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for row in rows {
                let chunk = row.map_err(|e| AceError::Storage(e.to_string()))?;
                out.insert(chunk.id, chunk);
            }
        }
        Ok(out)
    }

    /// Symbols by id, for `ace_symbol_outline(symbol_ids=[...])`.
    pub fn get_symbols_by_ids(&self, ids: &[i64]) -> AceResult<HashMap<i64, SymbolRecord>> {
        let mut out: HashMap<i64, SymbolRecord> = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(out);
        }
        const MAX_PARAMS: usize = 500;
        for batch in ids.chunks(MAX_PARAMS) {
            let placeholders = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT s.id, s.file_id, f.rel_path, s.parent_symbol_id, s.name, s.qualified_name,
                        s.kind, s.signature, s.visibility, s.start_line, s.end_line,
                        s.start_byte, s.end_byte, s.arity
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE s.id IN ({})",
                placeholders
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(batch.iter().copied()), |row| {
                    Ok(SymbolRecord {
                        id: row.get(0)?,
                        file_id: row.get(1)?,
                        rel_path: row.get(2)?,
                        parent_symbol_id: row.get(3)?,
                        name: row.get(4)?,
                        qualified_name: row.get(5)?,
                        kind: row.get(6)?,
                        signature: row.get(7)?,
                        visibility: row.get(8)?,
                        start_line: row.get(9)?,
                        end_line: row.get(10)?,
                        start_byte: row.get::<_, i64>(11)? as usize,
                        end_byte: row.get::<_, i64>(12)? as usize,
                        arity: row.get(13)?,
                    })
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for row in rows {
                let symbol = row.map_err(|e| AceError::Storage(e.to_string()))?;
                out.insert(symbol.id, symbol);
            }
        }
        Ok(out)
    }

    /// Chunks of `file_id` whose line span overlaps `[start_line, end_line]`.
    ///
    /// Used as the `[STALE FALLBACK]` source when the on-disk file no longer matches the
    /// byte offsets recorded at index time: the cached chunk text is stale, but it is the
    /// text the index was actually built from, which is what the caller asked about.
    pub fn get_chunks_for_file_range(
        &self,
        file_id: i64,
        start_line: u32,
        end_line: u32,
    ) -> AceResult<Vec<ChunkRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, file_id, primary_symbol_id, rel_path, symbol_name,
                        start_line, end_line, non_ws_chars, content, pretokenized
                 FROM chunks
                 WHERE file_id = ?1 AND end_line >= ?2 AND start_line <= ?3
                 ORDER BY start_line ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![file_id, start_line, end_line], |row| {
                Ok(ChunkRecord {
                    id: row.get(0)?,
                    file_id: row.get(1)?,
                    primary_symbol_id: row.get(2)?,
                    rel_path: row.get(3)?,
                    symbol_name: row.get(4)?,
                    start_line: row.get(5)?,
                    end_line: row.get(6)?,
                    non_ws_chars: row.get::<_, i64>(7)? as usize,
                    content: row.get(8)?,
                    pretokenized: row.get(9)?,
                })
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }
}
