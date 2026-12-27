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
        //
        // `bm25()` is an FTS5 auxiliary function: it is only callable where the FTS table is
        // the primary FROM. The per-file cap therefore cannot ride the same statement
        // without either joining `chunks` into the scoring pass or a window over it.
        //
        // The prefix path keeps that join: the path filter selects which rows are *eligible*
        // for the pool, so it has to run before the pool is cut. The non-prefix path must
        // not pay the same price. Joining `chunks` made the cost proportional to the number
        // of matched rows rather than to the pool size -- a broad three-term query matches
        // ~46k of a 164k-chunk corpus, and each match was a B-tree seek into the wide
        // `chunks` table (~25 ms CPU) that also evicted the FTS and docsize pages from the
        // 2 MiB reader cache, so every following query re-read them. The pool's top rows by
        // (rank, rowid) do not depend on any `chunks` column, so the non-prefix path scores
        // in pure FTS space, fetches `file_id` only for the surviving pool, and applies the
        // cap in Rust with the window's exact semantics (pool order, at most three per
        // file, first `limit` survivors).
        //
        // The `LIMIT` on the scoring pass bounds the rows that *leave* scoring, not the
        // scoring work itself: `ORDER BY rank` forces bm25 over every match. That cost is
        // intrinsic to FTS5 (verified: `ORDER BY rank LIMIT 200` is no cheaper than the
        // explicit `bm25()` call, and `columnsize=0` would make bm25 *tokenize the content
        // table* per row instead of reading docsize).
        const MAX_CHUNKS_PER_FILE: usize = 3;
        const POOL_SCAN_LIMIT: i64 = 200;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut ranked: Vec<(i64, f64)> = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let sql = "SELECT id, rank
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
             LIMIT ?3";
            let mut stmt = self
                .conn
                .prepare_cached(sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(
                    params![
                        fts_query,
                        exact,
                        limit as i64,
                        MAX_CHUNKS_PER_FILE as i64,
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
            // Phase 1: pure FTS. No join, no window -- the pool is the top
            // `POOL_SCAN_LIMIT` rows by (rank, rowid), which is join-independent.
            let sql = "SELECT rowid, bm25(chunks_fts, 2.0, 3.0, 1.0) AS rank
             FROM chunks_fts
             WHERE chunks_fts MATCH ?1
             ORDER BY rank ASC, rowid ASC
             LIMIT ?2";
            let mut stmt = self
                .conn
                .prepare_cached(sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![fts_query, POOL_SCAN_LIMIT], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                ranked.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
            if ranked.is_empty() {
                return Ok(Vec::new());
            }
            // Phase 2: `file_id` for the pool only. A chunk deleted by a concurrent
            // reconcile between the two statements is a miss, not an error.
            let file_ids =
                self.chunk_file_ids(&ranked.iter().map(|(id, _)| *id).collect::<Vec<_>>())?;
            // The window's semantics, restated: iterate the pool in (rank, rowid)
            // order, keep at most `MAX_CHUNKS_PER_FILE` per file, take the first
            // `limit` survivors.
            let mut per_file: HashMap<i64, usize> = HashMap::with_capacity(64);
            let mut capped: Vec<(i64, f64)> = Vec::with_capacity(ranked.len().min(limit));
            for (id, rank) in ranked {
                let Some(file_id) = file_ids.get(&id) else {
                    continue;
                };
                let count = per_file.entry(*file_id).or_insert(0);
                if *count >= MAX_CHUNKS_PER_FILE {
                    continue;
                }
                *count += 1;
                capped.push((id, rank));
                if capped.len() >= limit {
                    break;
                }
            }
            ranked = capped;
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

    /// `file_id` for a batch of chunk ids -- the slim companion of
    /// [`Self::get_chunks_by_ids`] that reads no wide column. Used where only the
    /// per-file grouping key is needed (the FTS pool cap); fetching full records for
    /// hundreds of pool rows pulled ~200 KB of text to use a single integer each.
    fn chunk_file_ids(&self, ids: &[i64]) -> AceResult<HashMap<i64, i64>> {
        let mut out: HashMap<i64, i64> = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(out);
        }
        const MAX_PARAMS: usize = 500;
        for batch in ids.chunks(MAX_PARAMS) {
            let placeholders = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT id, file_id FROM chunks WHERE id IN ({placeholders})");
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(batch.iter().copied()), |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let (id, file_id) = r.map_err(|e| AceError::Storage(e.to_string()))?;
                out.insert(id, file_id);
            }
        }
        Ok(out)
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
                    c.start_line, c.end_line, c.non_ws_chars, c.content
             FROM symbols s
             JOIN chunks c ON c.primary_symbol_id = s.id
             WHERE s.name IN (?1, ?2, ?3)
               AND (c.rel_path = ?4 OR c.rel_path LIKE ?5 ESCAPE '\\')
             ORDER BY c.id ASC
             LIMIT ?6"
        } else {
            "SELECT c.id, c.file_id, c.primary_symbol_id, c.rel_path, c.symbol_name,
                    c.start_line, c.end_line, c.non_ws_chars, c.content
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
                pretokenized: String::new(),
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

        // Fast exact pre-filter: when the regex guarantees at least one whole ASCII word
        // token (bounded by `\b` or literal non-word delimiters outside groups/alternation),
        // let FTS5 narrow the candidate set before running `re.is_match` on `content`.
        if let Some(fts_q) = regex_fts_prefilter_query(pattern) {
            let candidate_ids: Vec<i64> = if let Some(prefix) = path_prefix {
                let (exact, dir_like) = path_prefix_filters(prefix);
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT c.id FROM chunks_fts f
                         JOIN chunks c ON c.id = f.rowid
                         WHERE chunks_fts MATCH ?1
                           AND (c.rel_path = ?2 OR c.rel_path LIKE ?3 ESCAPE '\\')
                         ORDER BY c.rel_path ASC, c.start_line ASC, c.id ASC",
                    )
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map(params![fts_q, exact, dir_like], |r| r.get::<_, i64>(0))
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| AceError::Storage(e.to_string()))?
            } else {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT c.id FROM chunks_fts f
                         JOIN chunks c ON c.id = f.rowid
                         WHERE chunks_fts MATCH ?1
                         ORDER BY c.rel_path ASC, c.start_line ASC, c.id ASC",
                    )
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map(params![fts_q], |r| r.get::<_, i64>(0))
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| AceError::Storage(e.to_string()))?
            };
            let by_id = self.get_chunks_by_ids(&candidate_ids)?;
            let mut out = Vec::new();
            for id in candidate_ids {
                if let Some(c) = by_id.get(&id) {
                    if re.is_match(&c.content) {
                        out.push(c.clone());
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            return Ok(out);
        }

        // Fallback scan: fetch only `(id, content)` while filtering so non-matching chunks
        // never pay to copy `pretokenized` or materialize full `ChunkRecord` structs.
        let sql = if path_prefix.is_some() {
            "SELECT id, content FROM chunks
             WHERE rel_path = ?1 OR rel_path LIKE ?2 ESCAPE '\\'
             ORDER BY rel_path ASC, start_line ASC, id ASC"
        } else {
            "SELECT id, content FROM chunks
             ORDER BY rel_path ASC, start_line ASC, id ASC"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| AceError::Storage(e.to_string()))?;

        let mut matched_ids = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let rows = stmt
                .query_map(params![exact, dir_like], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let (id, content) = r.map_err(|e| AceError::Storage(e.to_string()))?;
                if re.is_match(&content) {
                    matched_ids.push(id);
                    if matched_ids.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                let (id, content) = r.map_err(|e| AceError::Storage(e.to_string()))?;
                if re.is_match(&content) {
                    matched_ids.push(id);
                    if matched_ids.len() >= limit {
                        break;
                    }
                }
            }
        }
        let by_id = self.get_chunks_by_ids(&matched_ids)?;
        Ok(matched_ids
            .into_iter()
            .filter_map(|id| by_id.get(&id).cloned())
            .collect())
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
        let map_row = |row: &rusqlite::Row| -> rusqlite::Result<SymbolRecord> {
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
        };
        // Fast exact-file path: a `rel_path = ? OR rel_path LIKE ?` filter across `files`
        // forces SQLite to scan all symbols; hitting `files.rel_path` (UNIQUE) and then
        // `idx_symbols_file` turns a 23 ms scan into a 0.33 ms lookup on ZCodium.
        let exact_file_id: Option<i64> = {
            use rusqlite::OptionalExtension;
            self.conn
                .query_row(
                    "SELECT id FROM files WHERE rel_path = ?1",
                    params![exact],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AceError::Storage(e.to_string()))?
        };
        if let Some(file_id) = exact_file_id {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT s.id, s.file_id, f.rel_path, s.parent_symbol_id, s.name, s.qualified_name,
                            s.kind, s.signature, s.visibility, s.start_line, s.end_line,
                            s.start_byte, s.end_byte, s.arity
                     FROM symbols s
                     JOIN files f ON f.id = s.file_id
                     WHERE s.file_id = ?1
                     ORDER BY s.start_line ASC, s.start_byte ASC, s.id ASC",
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![file_id], map_row)
                .map_err(|e| AceError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
            return Ok(out);
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.file_id, f.rel_path, s.parent_symbol_id, s.name, s.qualified_name,
                        s.kind, s.signature, s.visibility, s.start_line, s.end_line,
                        s.start_byte, s.end_byte, s.arity
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE f.rel_path = ?1 OR f.rel_path LIKE ?2 ESCAPE '\\'
                 ORDER BY f.rel_path ASC, s.start_line ASC, s.start_byte ASC, s.id ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![exact, dir_like], map_row)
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
                        start_line, end_line, non_ws_chars, content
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
                    pretokenized: String::new(),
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
                        start_line, end_line, non_ws_chars, content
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
                        pretokenized: String::new(),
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
                        start_line, end_line, non_ws_chars, content
                 FROM chunks
                 WHERE file_id = ?1 AND end_line >= ?2 AND start_line <= ?3
                 ORDER BY start_line ASC, end_line ASC, id ASC",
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
                    pretokenized: String::new(),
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

/// Extract guaranteed whole-token FTS5 anchors from a regex pattern.
///
/// Only emits a lowercase ASCII `[A-Za-z0-9_]{2,}` token when:
/// - there is no top-level alternation (`|`),
/// - the token sits at `paren_depth == 0` outside character classes (`[...]`),
/// - both sides are explicit non-word boundaries (`\b`, whitespace, or a literal
///   non-word punctuation byte / escaped punctuation like `\(`), and
/// - neither the token's last character nor its right boundary is made optional by
///   `?`, `*`, or `{0,`.
///
/// Because `tokenize_code_and_cjk` indexes every full ASCII identifier verbatim
/// (lowercased), the resulting `AND` query is a strict superset of all true matches.
fn regex_fts_prefilter_query(pattern: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Token {
        WordChar(u8),
        Boundary,
        Other(u8),
    }

    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut in_class = false;
    let mut tokens: Vec<(Token, usize)> = Vec::with_capacity(bytes.len());

    let is_literal_delim = |b: u8| {
        matches!(
            b,
            b' ' | b'\t'
                | b'\r'
                | b'\n'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'<'
                | b'>'
                | b':'
                | b';'
                | b','
                | b'.'
                | b'='
                | b'!'
                | b'/'
                | b'"'
                | b'\''
                | b'-'
                | b'+'
                | b'&'
                | b'~'
                | b'@'
                | b'#'
                | b'%'
                | b'`'
        )
    };

    while i < bytes.len() {
        let b = bytes[i];
        if in_class {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b']' {
                in_class = false;
            }
            tokens.push((Token::Other(b']'), paren_depth));
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < bytes.len() => {
                let next = bytes[i + 1];
                let tok = match next {
                    b'b' | b's' | b't' | b'n' | b'r' => Token::Boundary,
                    c if is_literal_delim(c) => Token::Boundary,
                    _ => Token::Other(next),
                };
                tokens.push((tok, paren_depth));
                i += 2;
            }
            b'[' => {
                in_class = true;
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                tokens.push((Token::Other(b'('), paren_depth));
                i += 1;
            }
            b')' => {
                tokens.push((Token::Other(b')'), paren_depth));
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'|' if paren_depth == 0 => return None,
            b'?' | b'*' | b'+' | b'{' | b'^' | b'$' => {
                // Quantifiers after a word char or boundary need to stay visible to the check below.
                tokens.push((Token::Other(b), paren_depth));
                i += 1;
            }
            c if c.is_ascii_alphanumeric() || c == b'_' => {
                tokens.push((Token::WordChar(c.to_ascii_lowercase()), paren_depth));
                i += 1;
            }
            b' ' | b'\t' | b'\r' | b'\n' | b':' | b';' | b',' | b'=' | b'<' | b'>' | b'/'
            | b'"' | b'\'' | b'-' | b'&' | b'~' | b'@' | b'#' | b'%' | b'`' | b'!' => {
                tokens.push((Token::Boundary, paren_depth));
                i += 1;
            }
            other => {
                tokens.push((Token::Other(other), paren_depth));
                i += 1;
            }
        }
    }

    let mut anchors: Vec<String> = Vec::new();
    let mut j = 0usize;
    while j < tokens.len() {
        let (tok, depth) = tokens[j];
        if depth != 0 || !matches!(tok, Token::WordChar(_)) {
            j += 1;
            continue;
        }
        let start = j;
        let mut word = String::new();
        while j < tokens.len() {
            match tokens[j] {
                (Token::WordChar(c), 0) => {
                    word.push(c as char);
                    j += 1;
                }
                _ => break,
            }
        }
        let end = j;
        if word.len() < 2 {
            continue;
        }
        let left_ok = start > 0 && matches!(tokens[start - 1], (Token::Boundary, 0));
        let right_ok = end < tokens.len()
            && matches!(tokens[end], (Token::Boundary, 0))
            && !matches!(
                tokens.get(end + 1),
                Some((Token::Other(b'?' | b'*' | b'{'), 0))
            );
        if left_ok && right_ok {
            let quoted = format!("\"{}\"", word);
            if !anchors.contains(&quoted) {
                anchors.push(quoted);
                if anchors.len() >= 8 {
                    break;
                }
            }
        }
    }

    if anchors.is_empty() {
        None
    } else {
        Some(anchors.join(" AND "))
    }
}

#[cfg(test)]
mod regex_prefilter_tests {
    use super::regex_fts_prefilter_query;

    #[test]
    fn test_extracts_safe_whole_token_anchor() {
        assert_eq!(
            regex_fts_prefilter_query(r"function loadPlugin\(").as_deref(),
            Some("\"loadplugin\"")
        );
        assert_eq!(
            regex_fts_prefilter_query(r"\bloadPlugin\b").as_deref(),
            Some("\"loadplugin\"")
        );
    }

    #[test]
    fn test_rejects_unbounded_or_optional_or_alternation_patterns() {
        assert_eq!(regex_fts_prefilter_query(r"loadPlugin"), None);
        assert_eq!(regex_fts_prefilter_query(r"foo|bar"), None);
        assert_eq!(regex_fts_prefilter_query(r" loadPlugin\(?"), None);
        assert_eq!(regex_fts_prefilter_query(r"( loadPlugin )"), None);
    }
}
