use super::{format_chunk_for_embedding_scoped, SqliteStore};
use crate::storage::simd::{decode_f16_bytes_to_u16, encode_f32_to_f16_bytes, MemoryVectorStore};
use ace_core::error::{AceError, AceResult};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::time::{SystemTime, UNIX_EPOCH};

impl SqliteStore {
    pub fn get_unembedded_chunks(&self, model_id: &str) -> AceResult<Vec<(Vec<u8>, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.content_only_hash, c.rel_path, COALESCE(p.qualified_name, ''), c.content
                 FROM chunks c
                 JOIN (
                     SELECT MIN(c2.id) AS rep_id
                     FROM chunks c2
                     LEFT JOIN embedding_cache ec
                       ON ec.content_only_hash = c2.content_only_hash AND ec.model_id = ?1
                     WHERE ec.content_only_hash IS NULL
                     GROUP BY c2.content_only_hash
                 ) rep ON rep.rep_id = c.id
                 -- PRD §5.3 breadcrumb: the primary symbol's parent supplies the Scope. Both
                 -- joins are LEFT so chunks without a symbol (or a top-level one) keep the
                 -- file-only form; an inner join here would silently stop embedding them.
                 LEFT JOIN symbols s ON s.id = c.primary_symbol_id
                 LEFT JOIN symbols p ON p.id = s.parent_symbol_id
                 LEFT JOIN (
                     SELECT dst_file_id AS file_id, COUNT(*) AS in_deg
                     FROM edges
                     WHERE dst_file_id IS NOT NULL
                     GROUP BY dst_file_id
                 ) deg ON deg.file_id = c.file_id
                 -- Embed high-value code first (hub files by inbound edges, then public
                 -- exported symbols, then symbolized chunks) so a long CPU embed run makes
                 -- core APIs semantically searchable right away rather than waiting for an
                 -- arbitrary alphabetical walk to finish.
                 ORDER BY COALESCE(deg.in_deg, 0) DESC,
                          CASE WHEN s.visibility = 'public' THEN 0 ELSE 1 END ASC,
                          CASE WHEN c.primary_symbol_id IS NOT NULL THEN 0 ELSE 1 END ASC,
                          c.id ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![model_id], |r| {
                let hash: Vec<u8> = r.get(0)?;
                let rel_path: String = r.get(1)?;
                let scope: String = r.get(2)?;
                let content: String = r.get(3)?;
                Ok((
                    hash,
                    format_chunk_for_embedding_scoped(&rel_path, &scope, &content),
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn locked_embedding_dim(&self, model_id: &str) -> AceResult<Option<usize>> {
        let key = format!("embedding_dim:{}", model_id);
        match self.get_meta(&key)? {
            Some(v) => v.parse::<usize>().map(Some).map_err(|e| {
                AceError::Storage(format!("Invalid locked embedding_dim {}: {}", v, e))
            }),
            None => Ok(None),
        }
    }

    pub fn insert_embeddings_batch(
        &mut self,
        model_id: &str,
        items: &[(Vec<u8>, Vec<f32>)],
    ) -> AceResult<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let dim_key = format!("embedding_dim:{}", model_id);
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        // Take an IMMEDIATE transaction before reading the locked dimension so two concurrent
        // writers cannot both observe `None` and commit different dimensions for one model.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut locked_dim: Option<usize> = tx
            .query_row(
                "SELECT value FROM meta_state WHERE key = ?1",
                params![&dim_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| AceError::Storage(e.to_string()))?
            .and_then(|s| s.parse::<usize>().ok());
        let mut count = 0usize;
        for (hash, vec) in items {
            // An empty vector is a malformed provider response, not a chunk to quietly
            // skip: skipping left the outbox row in place (its hash never reached the
            // cache), so every later run paid for the same broken chunk again, forever
            // and without a diagnostic.
            if vec.is_empty() {
                return Err(AceError::Storage(format!(
                    "Embedding provider returned an empty vector for model '{}'; refusing to store it. Check the provider response or switch `embedding.model`.",
                    model_id
                )));
            }
            if !vec.iter().all(|x| x.is_finite()) {
                return Err(AceError::Storage(
                    "Refusing to store embedding containing NaN or Inf".into(),
                ));
            }
            let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
            if !norm_sq.is_finite() || norm_sq < 1e-12 {
                return Err(AceError::Storage(
                    "Refusing to store zero-norm or overflowing embedding".into(),
                ));
            }
            let dim = vec.len();
            match locked_dim {
                Some(expected) if expected != dim => {
                    return Err(AceError::Storage(format!(
                        "Embedding dimension mismatch for model '{}': locked at {}, got {}. Switch model or run `local-ace index --force`.",
                        model_id, expected, dim
                    )));
                }
                None => {
                    locked_dim = Some(dim);
                    let dim_str = dim.to_string();
                    tx.execute(
                        "INSERT OR REPLACE INTO meta_state(key, value) VALUES (?1, ?2)",
                        params![dim_key, dim_str],
                    )
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                    tx.execute(
                        "INSERT OR REPLACE INTO meta_state(key, value) VALUES ('embedding_dim', ?1)",
                        params![dim_str],
                    )
                    .map_err(|e| AceError::Storage(e.to_string()))?;
                }
                _ => {}
            }
            let blob = encode_f32_to_f16_bytes(vec);
            tx.execute(
                "INSERT OR REPLACE INTO embedding_cache(content_only_hash, model_id, dim, vector_f16, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![hash.as_slice(), model_id, dim as i64, blob.as_slice(), now_ts],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            count += 1;
        }
        tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(count)
    }

    pub fn load_vector_store(&self, model_id: &str) -> AceResult<MemoryVectorStore> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, ec.dim, ec.vector_f16
                 FROM chunks c
                 JOIN embedding_cache ec
                   ON ec.content_only_hash = c.content_only_hash AND ec.model_id = ?1
                 ORDER BY c.id ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![model_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)? as usize,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;

        let mut store = MemoryVectorStore::new(0);
        for r in rows {
            let (cid, dim, blob) = r.map_err(|e| AceError::Storage(e.to_string()))?;
            if blob.len() != dim.saturating_mul(2) {
                continue;
            }
            let bits = decode_f16_bytes_to_u16(&blob);
            if bits.len() == dim
                && bits
                    .iter()
                    .all(|&b| half::f16::from_bits(b).to_f32().is_finite())
            {
                store.upsert_f16_bits(cid, &bits);
            }
        }
        Ok(store)
    }

    // ---- embedding outbox -------------------------------------------------
    // The outbox is the durable record of "this chunk still needs a vector". Rows are
    // written when a chunk is created and removed once the chunk's content hash is present
    // in `embedding_cache`, so a run that crashes mid-embedding leaves the remaining work
    // queued instead of losing it.

    pub fn outbox_pending_count(&self) -> AceResult<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM outbox_events", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(n as usize)
    }

    /// Next queued chunks: `(chunk_id, content_only_hash, formatted_embedding_input)`.
    ///
    /// One row per `content_only_hash`: identical chunks (same content copied across
    /// files, or re-chunked within one) used to be sent to the provider once per outbox
    /// event in the same request, paying for the same text twice. The vector is keyed by
    /// hash, so embedding it once and letting `clear_embedded_outbox` drop the duplicate
    /// events covers every chunk it belongs to.
    pub fn take_outbox_batch(&self, limit: usize) -> AceResult<Vec<(i64, Vec<u8>, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.content_only_hash, c.rel_path, COALESCE(p.qualified_name, ''), c.content
                   FROM outbox_events o
                   JOIN chunks c ON c.id = o.chunk_id
                   -- Same scope lookup as `get_unembedded_chunks`; the two paths must emit
                   -- identical text or their vectors land in different spaces (§8-5).
                   LEFT JOIN symbols s ON s.id = c.primary_symbol_id
                   LEFT JOIN symbols p ON p.id = s.parent_symbol_id
                  WHERE o.seq = (
                      SELECT MIN(o2.seq) FROM outbox_events o2
                        JOIN chunks c2 ON c2.id = o2.chunk_id
                       WHERE c2.content_only_hash = c.content_only_hash
                  )
                  ORDER BY o.seq ASC
                  LIMIT ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let id: i64 = r.get(0)?;
                let hash: Vec<u8> = r.get(1)?;
                let rel_path: String = r.get(2)?;
                let scope: String = r.get(3)?;
                let content: String = r.get(4)?;
                Ok((
                    id,
                    hash,
                    format_chunk_for_embedding_scoped(&rel_path, &scope, &content),
                ))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Drop events whose chunk has a cached vector for `model_id`. Returns rows removed.
    pub fn clear_embedded_outbox(&self, model_id: &str) -> AceResult<usize> {
        self.conn
            .execute(
                "DELETE FROM outbox_events WHERE chunk_id IN (
                     SELECT c.id FROM chunks c
                     JOIN embedding_cache e ON e.content_only_hash = c.content_only_hash
                     WHERE e.model_id = ?1
                 )",
                params![model_id],
            )
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    /// Drop events whose chunk no longer exists (file deleted or re-chunked).
    pub fn prune_outbox(&self) -> AceResult<usize> {
        self.conn
            .execute(
                "DELETE FROM outbox_events
                  WHERE chunk_id NOT IN (SELECT id FROM chunks)",
                [],
            )
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    /// Empty the queue. For use when no embedding provider is configured.
    ///
    /// `reconcile` already refuses to enqueue work without a provider, but a workspace that
    /// had one and then had it switched off keeps whatever was queued at that moment --
    /// nothing drains it, because both drain paths require a live client. The rows then sit
    /// there forever and `outbox_pending` (surfaced by `ace_workspace_status`) reports work
    /// that will never happen. Measured on this repo: 78 rows survived a provider switch,
    /// 70 of them already carrying a cached vector.
    ///
    /// This does not lose vectors. Queued rows are a "still needs a vector" marker, and the
    /// vectors themselves live in `embedding_cache`; a provider that comes back finds its
    /// work through `get_unembedded_chunks`, which scans `chunks` directly rather than
    /// reading the queue.
    pub fn clear_outbox(&self) -> AceResult<usize> {
        self.conn
            .execute("DELETE FROM outbox_events", [])
            .map_err(|e| AceError::Storage(e.to_string()))
    }
}
