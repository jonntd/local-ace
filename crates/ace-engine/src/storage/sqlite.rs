use crate::storage::simd::{decode_f16_bytes_to_u16, encode_f32_to_f16_bytes, MemoryVectorStore};
use ace_core::error::{AceError, AceResult};
use ace_core::model::{ChunkRecord, EdgeRecord, GitDecisionRecord, SymbolRecord, WorkspaceStats};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_DDL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
-- Both are from PRD §4.1. They matter more here than in a typical schema: resolution builds
-- several temp tables per pass (`_edge_match`, `_edge_scope`, `_l5_pick`), and the default
-- `temp_store` is FILE, so every one of those was written to disk and read back. `cache_size`
-- is negative to mean KiB rather than pages, i.e. 16 MiB of page cache instead of the 2 MiB
-- default.
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -16000;

CREATE TABLE IF NOT EXISTS meta_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rel_path TEXT NOT NULL UNIQUE,
    language TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    content_hash BLOB NOT NULL,
    status TEXT NOT NULL DEFAULT 'ready',
    indexed_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_status ON files(status);

CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    parent_symbol_id INTEGER REFERENCES symbols(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    signature TEXT NOT NULL,
    visibility TEXT NOT NULL DEFAULT 'unknown',
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    arity INTEGER
);
CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS idx_symbols_qname ON symbols(qualified_name);
-- Both columns are foreign keys that point *at* a symbol, so SQLite needs them indexed to
-- honour the cascade. Without an index, deleting one symbol scans all of `symbols` (for
-- children) and all of `chunks` (for `ON DELETE SET NULL`) -- and `chunks.content` makes that
-- a multi-megabyte scan per symbol. Editing a single file then cost 1.8 s of pure scanning.
CREATE INDEX IF NOT EXISTS idx_symbols_parent ON symbols(parent_symbol_id)
    WHERE parent_symbol_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    primary_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    rel_path TEXT NOT NULL,
    symbol_name TEXT NOT NULL DEFAULT '',
    content_only_hash BLOB NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    non_ws_chars INTEGER NOT NULL,
    content TEXT NOT NULL,
    pretokenized TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file_id);
CREATE INDEX IF NOT EXISTS idx_chunks_content_hash ON chunks(content_only_hash);
-- `primary_symbol_id` is an `ON DELETE SET NULL` foreign key, so SQLite looks up every chunk
-- that points at a symbol being deleted. Unindexed, that is a full scan of `chunks` -- the
-- widest table in the schema -- once per deleted symbol.
CREATE INDEX IF NOT EXISTS idx_chunks_primary_symbol ON chunks(primary_symbol_id)
    WHERE primary_symbol_id IS NOT NULL;

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    rel_path,
    symbol_name,
    pretokenized,
    content='chunks',
    content_rowid='id',
    tokenize='unicode61 tokenchars ''_'''
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, rel_path, symbol_name, pretokenized)
    VALUES (new.id, new.rel_path, new.symbol_name, new.pretokenized);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, rel_path, symbol_name, pretokenized)
    VALUES ('delete', old.id, old.rel_path, old.symbol_name, old.pretokenized);
END;

CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, rel_path, symbol_name, pretokenized)
    VALUES ('delete', old.id, old.rel_path, old.symbol_name, old.pretokenized);
    INSERT INTO chunks_fts(rowid, rel_path, symbol_name, pretokenized)
    VALUES (new.id, new.rel_path, new.symbol_name, new.pretokenized);
END;

CREATE TABLE IF NOT EXISTS embedding_cache (
    content_only_hash BLOB NOT NULL,
    model_id TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vector_f16 BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (content_only_hash, model_id)
);

CREATE TABLE IF NOT EXISTS imports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    raw_specifier TEXT NOT NULL,
    resolved_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    imported_name TEXT NOT NULL,
    local_alias TEXT NOT NULL,
    is_reexport INTEGER NOT NULL DEFAULT 0,
    line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_id);
CREATE INDEX IF NOT EXISTS idx_imports_alias ON imports(file_id, local_alias);
CREATE INDEX IF NOT EXISTS idx_imports_resolved ON imports(resolved_file_id) WHERE resolved_file_id IS NULL;

CREATE TABLE IF NOT EXISTS edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    src_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    src_symbol_id INTEGER REFERENCES symbols(id) ON DELETE CASCADE,
    dst_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    dst_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    dst_name_hint TEXT NOT NULL,
    receiver_hint TEXT,
    call_arity INTEGER,
    edge_kind TEXT NOT NULL,
    call_line INTEGER NOT NULL,
    confidence REAL NOT NULL,
    source TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_edges_src_sym ON edges(src_symbol_id);
CREATE INDEX IF NOT EXISTS idx_edges_dst_sym ON edges(dst_symbol_id);
CREATE INDEX IF NOT EXISTS idx_edges_src_file ON edges(src_file_id);
CREATE INDEX IF NOT EXISTS idx_edges_dst_file ON edges(dst_file_id);
-- Every resolution pass starts from the unresolved tail; without this the cascade
-- scans the whole edge table once per level.
CREATE INDEX IF NOT EXISTS idx_edges_unresolved ON edges(dst_name_hint)
    WHERE dst_symbol_id IS NULL;

CREATE TABLE IF NOT EXISTS git_decisions (
    commit_hash TEXT PRIMARY KEY,
    author_time INTEGER NOT NULL,
    decision_type TEXT NOT NULL,
    subject TEXT NOT NULL,
    body_excerpt TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS git_decision_files (
    commit_hash TEXT NOT NULL REFERENCES git_decisions(commit_hash) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    PRIMARY KEY (commit_hash, rel_path)
);

CREATE TABLE IF NOT EXISTS git_cochange (
    file_a TEXT NOT NULL,
    file_b TEXT NOT NULL,
    cochange_count INTEGER NOT NULL,
    weight REAL NOT NULL,
    PRIMARY KEY (file_a, file_b)
);

CREATE TABLE IF NOT EXISTS outbox_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chunk_id INTEGER NOT NULL,
    op TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- Top-3 candidate set for every L5 (0.40) decision, so an ambiguous call is inspectable
-- instead of collapsing silently onto one arbitrary definition.
CREATE TABLE IF NOT EXISTS edge_candidates (
    edge_id INTEGER NOT NULL REFERENCES edges(id) ON DELETE CASCADE,
    rank INTEGER NOT NULL,
    symbol_id INTEGER NOT NULL REFERENCES symbols(id) ON DELETE CASCADE,
    dir_depth INTEGER NOT NULL,
    arity_match INTEGER NOT NULL,
    is_public INTEGER NOT NULL,
    PRIMARY KEY (edge_id, rank)
);

-- Parameter types, keyed by the function that declares them. A receiver call arrives as
-- `store.fts_search()`, where `store` is a variable; without this table the type level can
-- only match receivers that happen to be spelled like a type name.
CREATE TABLE IF NOT EXISTS symbol_locals (
    symbol_id INTEGER NOT NULL REFERENCES symbols(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    type_name TEXT NOT NULL,
    PRIMARY KEY (symbol_id, name)
);
"#;

fn escape_like_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Returns `(exact_path, dir_like_pattern)` for a normalized repo-relative prefix.
///
/// Matches either the exact file `prefix` or any file inside the directory `prefix/`.
/// Wildcards (`%`, `_`, `\`) are escaped so paths containing underscores match literally.
fn path_prefix_filters(prefix: &str) -> (String, String) {
    // Normalise the spellings a caller plausibly supplies. `./src/main.rs` and `/src/main.rs`
    // used to be compared verbatim against `rel_path`, which never carries either prefix, so
    // both matched nothing: an ordinary request returned an empty result with no explanation.
    // Only leading/trailing separators are touched -- a `..` inside a file name is legitimate
    // and the callers that care reject `..` as a path component separately.
    let mut normalised = prefix.replace('\\', "/");
    while normalised.starts_with("./") {
        normalised.replace_range(..2, "");
    }
    let trimmed = normalised
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string();
    let dir_like = if trimmed.is_empty() {
        "%".to_string()
    } else {
        format!("{}/%", escape_like_pattern(&trimmed))
    };
    (trimmed, dir_like)
}

/// Bumped to 3 when five columns that were written but never read were dropped:
/// `files.line_count`, `symbols.scip_symbol` (plus its index), `chunks.chunk_hash`,
/// `chunks.start_byte` and `chunks.end_byte`. `CREATE TABLE IF NOT EXISTS` cannot remove
/// columns from an existing file, so a version-2 index keeps them and every statement that
/// names them would still work -- which is exactly why the version has to move: without it a
/// stale index would look current while carrying a shape this build no longer describes.
pub const CURRENT_SCHEMA_VERSION: u32 = 3;

/// Row cap for one `find_callers` / `find_callees` query.
///
/// Exposed so the caller can say "there may be more" instead of presenting a silently
/// truncated list as complete. A widely used symbol hits this constantly -- `new`, `len`,
/// `fmt` -- and the reply used to stop at 50 with nothing to indicate it had.
pub const NEIGHBOUR_QUERY_LIMIT: usize = 50;

/// One row of [`SqliteStore::dump_edge_snapshots`], the comparable form used by the
/// incremental-vs-cold equivalence check:
/// `(src_path, dst_name_hint, call_line, dst_file_path, dst_symbol, confidence_milli)`.
/// `confidence_milli` is `confidence * 1000` rounded, so snapshots compare exactly as integers
/// instead of drifting on float formatting.
pub type EdgeSnapshot = (String, String, u32, String, String, i64);

/// Canonical text representation fed into embedding models for both cold indexing and
/// incremental outbox draining, so vectors from both paths live in the exact same space.
pub fn format_chunk_for_embedding(rel_path: &str, symbol_name: &str, content: &str) -> String {
    format!("{}::{}\n{}", rel_path, symbol_name, content)
}

pub struct SqliteStore {
    conn: Connection,
    /// `(fingerprint, stats)` for [`Self::stats`]. `status` is called on every client poll and
    /// its seven `COUNT(*)` passes over `edges` cost ~55 ms on a 36k-chunk repository, all to
    /// recompute numbers that only change when the index does. The fingerprint is four O(1)
    /// lookups, so a hit costs ~0.3 ms.
    stats_cache: std::cell::RefCell<Option<(String, WorkspaceStats)>>,
}

impl SqliteStore {
    pub fn open(db_path: &Path) -> AceResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path).map_err(|e| AceError::Storage(e.to_string()))?;
        conn.execute_batch(SCHEMA_DDL)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let store = Self {
            conn,
            stats_cache: std::cell::RefCell::new(None),
        };
        store.ensure_schema_version()?;
        Ok(store)
    }

    pub fn open_readonly(db_path: &Path) -> AceResult<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| AceError::Storage(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;",
        )
        .map_err(|e| AceError::Storage(e.to_string()))?;
        let store = Self {
            conn,
            stats_cache: std::cell::RefCell::new(None),
        };
        store.check_schema_version()?;
        Ok(store)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Run SQLite `PRAGMA integrity_check` and return the database health string (`"ok"` when clean).
    pub fn check_integrity(&self) -> AceResult<String> {
        self.conn
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    pub fn chunk_count(&self) -> AceResult<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(n as usize)
    }

    pub fn cached_embedding_count(&self) -> AceResult<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM embedding_cache", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(n as usize)
    }

    /// Return the first repo-relative file path that defines a symbol with `symbol_name`.
    pub fn find_symbol_file(&self, symbol_name: &str) -> AceResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT f.rel_path FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 LIMIT 1",
                params![symbol_name],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    pub fn list_chunk_ids(&self, limit: usize) -> AceResult<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM chunks ORDER BY id LIMIT ?1")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| r.get::<_, i64>(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn list_distinct_chunk_symbol_names(&self, limit: usize) -> AceResult<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT symbol_name FROM chunks
                  WHERE primary_symbol_id IS NOT NULL AND symbol_name <> ''
                  LIMIT ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| r.get::<_, String>(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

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
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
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

    pub fn set_meta(&self, key: &str, value: &str) -> AceResult<()> {
        self.conn
            .execute(
                "INSERT INTO meta_state(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> AceResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM meta_state WHERE key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    /// Read-only half of [`Self::ensure_schema_version`]: reports a missing or mismatched
    /// schema instead of stamping one. `open_readonly` has to use this -- a reader cannot
    /// write, and reading a database from another schema generation produces answers that look
    /// fine while being wrong (`compute_stats` swallows the missing-column error with
    /// `unwrap_or(0)` and prints an all-zero report that reads as healthy).
    fn check_schema_version(&self) -> AceResult<()> {
        let raw = self.get_meta("schema_version")?.ok_or_else(|| {
            AceError::Storage(format!(
                "Index has no schema_version (this build expects {}); run `local-ace index --force` to rebuild.",
                CURRENT_SCHEMA_VERSION
            ))
        })?;
        let found = raw.trim().parse::<u32>().map_err(|_| {
            AceError::Storage(format!(
                "Invalid schema_version {:?} in meta_state; run `local-ace index --force` to rebuild.",
                raw
            ))
        })?;
        if found == CURRENT_SCHEMA_VERSION {
            Ok(())
        } else if found > CURRENT_SCHEMA_VERSION {
            Err(AceError::Storage(format!(
                "Index schema_version {} is newer than supported version {}; upgrade local-ace or run `local-ace index --force`.",
                found, CURRENT_SCHEMA_VERSION
            )))
        } else {
            Err(AceError::Storage(format!(
                "Index schema_version {} is older than required version {}; run `local-ace index --force` to rebuild.",
                found, CURRENT_SCHEMA_VERSION
            )))
        }
    }

    fn ensure_schema_version(&self) -> AceResult<()> {
        if self.get_meta("schema_version")?.is_none() {
            return self.set_meta("schema_version", &CURRENT_SCHEMA_VERSION.to_string());
        }
        self.check_schema_version()
    }

    pub fn get_unembedded_chunks(&self, model_id: &str) -> AceResult<Vec<(Vec<u8>, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.content_only_hash, c.rel_path, c.symbol_name, c.content
                 FROM chunks c
                 JOIN (
                     SELECT MIN(c2.id) AS rep_id
                     FROM chunks c2
                     LEFT JOIN embedding_cache ec
                       ON ec.content_only_hash = c2.content_only_hash AND ec.model_id = ?1
                     WHERE ec.content_only_hash IS NULL
                     GROUP BY c2.content_only_hash
                 ) rep ON rep.rep_id = c.id
                 ORDER BY c.id ASC",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![model_id], |r| {
                let hash: Vec<u8> = r.get(0)?;
                let rel_path: String = r.get(1)?;
                let symbol_name: String = r.get(2)?;
                let content: String = r.get(3)?;
                Ok((hash, format_chunk_for_embedding(&rel_path, &symbol_name, &content)))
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
            Some(v) => v
                .parse::<usize>()
                .map(Some)
                .map_err(|e| AceError::Storage(format!("Invalid locked embedding_dim {}: {}", v, e))),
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
        let mut locked_dim = self.locked_embedding_dim(model_id)?;
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let tx = self
            .conn
            .transaction()
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let mut count = 0usize;
        for (hash, vec) in items {
            if vec.is_empty() {
                continue;
            }
            if !vec.iter().all(|x| x.is_finite()) {
                return Err(AceError::Storage(
                    "Refusing to store embedding containing NaN or Inf".into(),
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
                   ON ec.content_only_hash = c.content_only_hash AND ec.model_id = ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![model_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize, r.get::<_, Vec<u8>>(2)?))
            })
            .map_err(|e| AceError::Storage(e.to_string()))?;

        let mut store = MemoryVectorStore::new(0);
        for r in rows {
            let (cid, dim, blob) = r.map_err(|e| AceError::Storage(e.to_string()))?;
            let bits = decode_f16_bytes_to_u16(&blob);
            if bits.len() == dim {
                store.upsert_f16_bits(cid, &bits);
            }
        }
        Ok(store)
    }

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

        let mut stmt = self.conn.prepare(sql).map_err(|e| AceError::Storage(e.to_string()))?;
        let mut ranked: Vec<(i64, f64)> = Vec::new();
        if let Some(prefix) = path_prefix {
            let (exact, dir_like) = path_prefix_filters(prefix);
            let rows = stmt
                .query_map(params![fts_query, exact, limit as i64, MAX_CHUNKS_PER_FILE, POOL_SCAN_LIMIT, dir_like], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(|e| AceError::Storage(e.to_string()))?;
            for r in rows {
                ranked.push(r.map_err(|e| AceError::Storage(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map(params![fts_query, limit as i64, MAX_CHUNKS_PER_FILE, POOL_SCAN_LIMIT], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                })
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
        let mut stmt = self.conn.prepare(sql).map_err(|e| AceError::Storage(e.to_string()))?;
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
            .prepare(
                "SELECT id FROM chunks WHERE rel_path = ?1 OR rel_path LIKE ?2 ESCAPE '\\'",
            )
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

    pub fn clear_meta(&self, key: &str) -> AceResult<()> {
        self.conn
            .execute("DELETE FROM meta_state WHERE key = ?1", params![key])
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(())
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
    pub fn take_outbox_batch(&self, limit: usize) -> AceResult<Vec<(i64, Vec<u8>, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.content_only_hash, c.rel_path, c.symbol_name, c.content
                   FROM outbox_events o
                   JOIN chunks c ON c.id = o.chunk_id
                  ORDER BY o.seq ASC
                  LIMIT ?1",
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let id: i64 = r.get(0)?;
                let hash: Vec<u8> = r.get(1)?;
                let rel_path: String = r.get(2)?;
                let symbol_name: String = r.get(3)?;
                let content: String = r.get(4)?;
                Ok((id, hash, format_chunk_for_embedding(&rel_path, &symbol_name, &content)))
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

    /// Callers of `symbol_name`. When `file_hint` is given, only callers of the definition
    /// that lives in that file are returned -- without it, a name defined in several files
    /// merges every definition's call sites into one indistinguishable list.
    pub fn find_callers(&self, symbol_name: &str, file_hint: Option<&str>) -> AceResult<Vec<EdgeRecord>> {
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
    pub fn find_callees(&self, symbol_name: &str, file_hint: Option<&str>) -> AceResult<Vec<EdgeRecord>> {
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

    pub fn get_git_decisions_for_files(&self, paths: &[String], limit: usize) -> AceResult<Vec<GitDecisionRecord>> {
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

    /// True when nothing has been indexed yet.
    ///
    /// `stats()` answers the same question but runs seven counting queries, several of them
    /// full scans of `edges`. It was being called on *every* tool invocation just to ask
    /// "is this empty?", which cost ~124 ms per search on a 450k-edge graph.
    pub fn is_empty(&self) -> AceResult<bool> {
        let has_chunk: Option<i64> = self
            .conn
            .query_row("SELECT 1 FROM chunks LIMIT 1", [], |r| r.get(0))
            .ok();
        Ok(has_chunk.is_none())
    }

    /// Fingerprint of everything [`Self::compute_stats`] reads.
    ///
    /// Four O(1) lookups: the file count and newest `indexed_at` catch a reconcile, the edge
    /// count and newest edge id catch an edge-only change (a SCIP import rewrites `edges`
    /// without touching `files`). Counting `edges` is a covering scan of one integer column,
    /// which is why it is affordable here but not a substitute for the cached answer.
    fn stats_fingerprint(&self) -> AceResult<String> {
        // Every table `compute_stats` counts has to appear here. It used to cover only `files`
        // and `edges`, so draining the outbox -- which fills `embedding_cache` and empties
        // `outbox_events` -- or scanning git history left the fingerprint untouched and
        // `ace_workspace_status` kept reporting the pre-drain numbers until something happened
        // to add a file.
        //
        // `chunks` is in here for a second reason: `MAX(files.indexed_at)` has one-second
        // resolution, so an in-place edit that keeps the file and edge counts the same could
        // land in the same second and go unnoticed. Any rewritten file deletes and reinserts
        // its chunks, which raises `MAX(chunks.id)`.
        //
        // `PRAGMA data_version` catches commits from a *different* connection, which is how the
        // watcher thread writes while a tool call reads.
        //
        // Cost is not a concern: measured on a 25 796-chunk index this is 0.045 ms against
        // 0.042 ms for the old two-table version, versus 0.085 ms for a single `COUNT(*)` in
        // `compute_stats`.
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        self.conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM files) || ':' ||
                        (SELECT COALESCE(MAX(indexed_at), 0) FROM files) || ':' ||
                        (SELECT COUNT(*) FROM edges) || ':' ||
                        (SELECT COALESCE(MAX(id), 0) FROM edges) || ':' ||
                        (SELECT COUNT(*) FROM chunks) || ':' ||
                        (SELECT COALESCE(MAX(id), 0) FROM chunks) || ':' ||
                        (SELECT COUNT(*) FROM embedding_cache) || ':' ||
                        (SELECT COUNT(*) FROM outbox_events) || ':' ||
                        (SELECT COUNT(*) FROM git_decisions) || ':' ||
                        ?1",
                params![data_version],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| AceError::Storage(e.to_string()))
    }

    /// Workspace counters, memoised on [`Self::stats_fingerprint`].
    ///
    /// `status` is a polling tool -- an agent may ask for it after every edit -- and the
    /// underlying seven `COUNT(*)` passes cost ~55 ms on a 36k-chunk repository while the
    /// answer only changes when the index does. The per-call arguments are re-applied on a
    /// hit, so a cached entry never reports another workspace's root or a stale dirty count.
    pub fn stats(&self, workspace_root: &str, embedding_provider: &str, dirty_files: usize) -> AceResult<WorkspaceStats> {
        let fingerprint = self.stats_fingerprint()?;
        if let Some((cached_fingerprint, cached)) = self.stats_cache.borrow().as_ref() {
            if *cached_fingerprint == fingerprint {
                let mut hit = cached.clone();
                hit.workspace_root = workspace_root.to_string();
                hit.embedding_provider = embedding_provider.to_string();
                hit.dirty_files = dirty_files;
                return Ok(hit);
            }
        }
        let computed = self.compute_stats(workspace_root, embedding_provider, dirty_files)?;
        *self.stats_cache.borrow_mut() = Some((fingerprint, computed.clone()));
        Ok(computed)
    }

    fn compute_stats(&self, workspace_root: &str, embedding_provider: &str, dirty_files: usize) -> AceResult<WorkspaceStats> {
        let count = |table: &str| -> usize {
            self.conn
                .query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |r| r.get::<_, i64>(0))
                .unwrap_or(0) as usize
        };
        let scip_edges = self
            .conn
            .query_row("SELECT COUNT(*) FROM edges WHERE source = 'scip'", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize;
        let scalar = |sql: &str| -> usize {
            self.conn
                .query_row(sql, [], |r| r.get::<_, i64>(0))
                .unwrap_or(0) as usize
        };
        // Split by call shape. `to_string()` has no definition in this workspace and never
        // will, so counting it as an unresolved edge understates the graph by a wide
        // margin: on this repo the headline rate is 17% while bare calls -- the ones that
        // *can* resolve locally -- are at 58%.
        let edges_resolved = scalar("SELECT COUNT(*) FROM edges WHERE dst_symbol_id IS NOT NULL");
        let edges_bare = scalar("SELECT COUNT(*) FROM edges WHERE receiver_hint IS NULL");
        let edges_bare_resolvable = scalar(
            "SELECT COUNT(*) FROM edges e WHERE e.receiver_hint IS NULL
             AND EXISTS (SELECT 1 FROM symbols s WHERE s.name = e.dst_name_hint)",
        );
        let edges_bare_resolved = scalar(
            "SELECT COUNT(*) FROM edges WHERE receiver_hint IS NULL AND dst_symbol_id IS NOT NULL",
        );
        let edges_method = scalar("SELECT COUNT(*) FROM edges WHERE receiver_hint IS NOT NULL");
        let edges_method_resolved = scalar(
            "SELECT COUNT(*) FROM edges WHERE receiver_hint IS NOT NULL AND dst_symbol_id IS NOT NULL",
        );
        let total_chunks = count("chunks");
        let tier = if total_chunks >= 20_000 {
            "tier_b_partitioned_ann"
        } else {
            "tier_a_sqlite_simd"
        };
        Ok(WorkspaceStats {
            workspace_root: workspace_root.to_string(),
            storage_tier: tier.to_string(),
            total_files: count("files"),
            total_symbols: count("symbols"),
            total_chunks,
            cached_embeddings: count("embedding_cache"),
            total_edges: count("edges"),
            scip_edges,
            edges_resolved,
            edges_bare,
            edges_bare_resolvable,
            edges_bare_resolved,
            edges_method,
            edges_method_resolved,
            git_decisions: count("git_decisions"),
            embedding_provider: embedding_provider.to_string(),
            dirty_files,
            outbox_pending: count("outbox_events"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (SqliteStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ace_sqlite_{}_{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        (store, dir)
    }

    /// PRD §7.3: each edge kind carries its own weight into the coupling graph.
    ///
    /// Before this, every writer stored `'calls'`, so the weights were unreachable and a
    /// subclass counted exactly as much as a call site. The assertion compares two kinds at
    /// equal confidence, so it fails if the CASE collapses back to a plain sum.
    #[test]
    fn test_file_graph_weights_edges_by_kind() {
        let (store, dir) = temp_store("edge_weights");
        let conn = store.conn();
        for (id, path) in [(1, "a.rs"), (2, "b.rs")] {
            conn.execute(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
                 VALUES (?1, ?2, 'rust', 1, 0, X'00', 'ready', 0)",
                params![id, path],
            )
            .unwrap();
        }
        let insert = |kind: &str, confidence: f64| {
            conn.execute(
                "INSERT INTO edges(src_file_id, dst_file_id, dst_name_hint, edge_kind, call_line, confidence, source)
                 VALUES (1, 2, 'x', ?1, 1, ?2, 'ast')",
                params![kind, confidence],
            )
            .unwrap();
        };
        insert("extends", 0.5);
        let weighted = store
            .load_weighted_file_graph()
            .unwrap()
            .into_iter()
            .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
            .map(|(_, _, w)| w)
            .expect("edge must appear in the graph");
        assert!(
            (weighted - 0.7).abs() < 1e-9,
            "extends at 0.5 confidence must weigh 0.7, got {weighted}"
        );

        // Same confidence, different kind: the weight has to move.
        conn.execute("DELETE FROM edges", []).unwrap();
        insert("references", 0.5);
        let weighted = store
            .load_weighted_file_graph()
            .unwrap()
            .into_iter()
            .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
            .map(|(_, _, w)| w)
            .unwrap();
        assert!(
            (weighted - 0.3).abs() < 1e-9,
            "references at 0.5 confidence must weigh 0.3, got {weighted}"
        );

        // The todo gate verbatim: `extends` at 0.9 confidence vs `calls` at 0.5 -- the
        // former must weigh 1.26, the latter 0.5, i.e. the kind multiplier is 1.4 vs 1.0.
        conn.execute("DELETE FROM edges", []).unwrap();
        insert("extends", 0.9);
        let extends_w = store
            .load_weighted_file_graph()
            .unwrap()
            .into_iter()
            .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
            .map(|(_, _, w)| w)
            .unwrap();
        conn.execute("DELETE FROM edges", []).unwrap();
        insert("calls", 0.5);
        let calls_w = store
            .load_weighted_file_graph()
            .unwrap()
            .into_iter()
            .find(|(s, d, _)| s == "a.rs" && d == "b.rs")
            .map(|(_, _, w)| w)
            .unwrap();
        assert!((extends_w - 1.26).abs() < 1e-9, "extends@0.9 -> 1.26, got {extends_w}");
        assert!((calls_w - 0.5).abs() < 1e-9, "calls@0.5 -> 0.5, got {calls_w}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD §7.3: co-change weight enters the graph normalised, then scaled by 0.35.
    ///
    /// The stored weight is a decayed commit count, so 30 recent co-commits used to push an
    /// edge of 10.5 into a graph whose structural edges sit near 1.0 -- git history owned the
    /// whole walk. Normalisation has to bound the contribution without flattening a cold
    /// repository (a global maximum would leave a single-pair history at zero forever).
    #[test]
    fn test_cochange_weight_is_normalised_before_the_coefficient() {
        let (store, dir) = temp_store("cochange_norm");
        let conn = store.conn();
        let insert_pair = |a: &str, b: &str, w: f64| {
            conn.execute(
                "INSERT INTO git_cochange(file_a, file_b, cochange_count, weight) VALUES (?1, ?2, 30, ?3)",
                params![a, b, w],
            )
            .unwrap();
        };
        // A cold repository: one pair, 30 recent co-changes. Normalised to 1.0, so the
        // contribution is exactly the coefficient -- the loudest git history can ever be.
        insert_pair("a.rs", "b.rs", 30.0);
        let graph = store.load_weighted_file_graph().unwrap();
        let get = |s: &str, d: &str| {
            graph
                .iter()
                .find(|(x, y, _)| x == s && y == d)
                .map(|(_, _, w)| *w)
                .unwrap()
        };
        assert!(
            (get("a.rs", "b.rs") - 0.35).abs() < 1e-9,
            "a lone pair must contribute exactly 0.35, got {}",
            get("a.rs", "b.rs")
        );

        // A busier history: a also moved with c. Shares of the same 0.35 budget, in
        // proportion, and never above it.
        insert_pair("a.rs", "c.rs", 3.0);
        let graph = store.load_weighted_file_graph().unwrap();
        let get = |s: &str, d: &str| {
            graph
                .iter()
                .find(|(x, y, _)| x == s && y == d)
                .map(|(_, _, w)| *w)
                .unwrap()
        };
        // mass(a) = 33 is the larger endpoint total for both pairs.
        assert!((get("a.rs", "b.rs") - 0.35 * 30.0 / 33.0).abs() < 1e-9);
        assert!((get("a.rs", "c.rs") - 0.35 * 3.0 / 33.0).abs() < 1e-9);
        assert!(
            get("a.rs", "b.rs") <= 0.35 + 1e-9,
            "30 co-changes must not outweigh the 0.35 coefficient"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ace_find_references` reports call sites; a subclass is not a caller.
    ///
    /// The filter is what keeps the rendered output identical now that the graph also stores
    /// subtype edges. Without it the tool would list `class Dog` under "callers" of `Animal`.
    #[test]
    fn test_find_callers_reports_call_sites_only() {
        let (store, dir) = temp_store("callers_only");
        let conn = store.conn();
        conn.execute(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
             VALUES (1, 'a.rs', 'rust', 1, 0, X'00', 'ready', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
             VALUES (10, 1, 'Dog', 'Dog', 'class', 'class Dog', 'public', 1, 2, 0, 10)",
            [],
        )
        .unwrap();
        for kind in ["calls", "extends"] {
            conn.execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
                 VALUES (1, 10, 'Animal', NULL, 0, ?1, 3, 0.9, 'ast')",
                params![kind],
            )
            .unwrap();
        }
        let callers = store.find_callers("Animal", None).unwrap();
        assert_eq!(callers.len(), 1, "only the call site is a caller");
        assert_eq!(callers[0].edge_kind, "calls");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `sym` channel's recall source: name variants must all resolve (query as typed,
    /// lowercase, underscore form) and `path_prefix` must filter, because the channel runs
    /// on the hybrid hot path where a caller may scope the search to one directory.
    #[test]
    fn test_symbol_search_matches_name_variants_and_respects_path_prefix() {
        let (store, dir) = temp_store("symbol_search");
        let conn = store.conn();
        conn.execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
               VALUES (1, 'src/graph.rs', 'rust', 1, 0, X'01', 'ready', 0),
                      (2, 'src/store.rs', 'rust', 1, 0, X'02', 'ready', 0);
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (10, 1, 'personalized_pagerank', 'personalized_pagerank', 'function', 'fn', 'public', 1, 2, 0, 10),
                      (11, 2, 'save', 'Store::save', 'function', 'fn', 'public', 1, 2, 0, 10);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (20, 1, 10, 'src/graph.rs', 'personalized_pagerank', X'03', 1, 2, 4, 'fn personalized_pagerank() {}', 'fn personalized pagerank'),
                      (21, 2, 11, 'src/store.rs', 'save', X'04', 1, 2, 4, 'fn save() {}', 'fn save');",
        )
        .unwrap();

        // `personalized pagerank` (q_lower) resolves nothing on its own -- the underscore
        // form is what names the symbol.
        let hits = store
            .symbol_search("personalized pagerank", "personalized pagerank", "personalized_pagerank", None, 10)
            .unwrap();
        assert_eq!(hits.len(), 1, "the underscore form must name the symbol");
        assert_eq!(hits[0].rel_path, "src/graph.rs");

        let scoped = store
            .symbol_search("save", "save", "save", Some("src/store.rs"), 10)
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].symbol_name, "save");

        let excluded = store
            .symbol_search("save", "save", "save", Some("src/graph.rs"), 10)
            .unwrap();
        assert!(excluded.is_empty(), "a path_prefix that matches no definition must return nothing");

        let none = store.symbol_search("", "", "", None, 10).unwrap();
        assert!(none.is_empty(), "an empty query must not scan");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 1-Hop channel's store half: both edge directions are one hop, each row
    /// names the seed it hangs off (so the caller decays by its own parent), and
    /// the edge confidence survives for that decay.
    #[test]
    fn test_neighbor_chunks_returns_both_directions_with_confidence_and_seed() {
        let (store, dir) = temp_store("neighbor_chunks");
        let conn = store.conn();
        conn.execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, status, indexed_at)
               VALUES (1, 'src/a.rs', 'rust', 1, 0, X'01', 'ready', 0);
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
               VALUES (100, 1, 'a', 'a', 'function', 'fn a()', 'public', 1, 2, 0, 10),
                      (101, 1, 'b', 'b', 'function', 'fn b()', 'public', 3, 4, 11, 20),
                      (102, 1, 'c', 'c', 'function', 'fn c()', 'public', 5, 6, 21, 30);
             INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
               VALUES (10, 1, 100, 'src/a.rs', 'a', X'02', 1, 2, 4, 'fn a() {}', 'fn a'),
                      (11, 1, 101, 'src/a.rs', 'b', X'03', 3, 4, 4, 'fn b() {}', 'fn b'),
                      (12, 1, 102, 'src/a.rs', 'c', X'04', 5, 6, 4, 'fn c() {}', 'fn c');
             INSERT INTO edges(src_file_id, src_symbol_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source) VALUES
               (1, 100, 101, 'b', NULL, 0, 'calls', 1, 0.9, 'ast'),
               (1, 102, 100, 'a', NULL, 0, 'calls', 5, 0.8, 'ast');",
        )
        .unwrap();

        let rows = store.neighbor_chunks(&[100], 10).unwrap();
        assert_eq!(rows.len(), 2, "a callee and a caller are both one hop");
        // Confidence desc: the callee (0.9) before the caller (0.8).
        assert_eq!(rows[0].0.symbol_name, "b");
        assert!((rows[0].1 - 0.9).abs() < 1e-12);
        assert_eq!(rows[0].2, 100, "the row must name the seed it connects to");
        assert_eq!(rows[1].0.symbol_name, "c");
        assert!((rows[1].1 - 0.8).abs() < 1e-12);
        assert_eq!(rows[1].2, 100);

        assert!(store.neighbor_chunks(&[], 10).unwrap().is_empty());
        assert!(store.neighbor_chunks(&[999], 10).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `./src/main.rs` and `/src/main.rs` were compared verbatim against `rel_path`, which
    /// carries neither prefix, so both silently matched nothing.
    #[test]
    fn test_path_prefix_tolerates_the_forms_a_caller_actually_passes() {
        assert_eq!(path_prefix_filters("./src/main.rs").0, "src/main.rs");
        assert_eq!(path_prefix_filters("/src").0, "src");
        assert_eq!(path_prefix_filters("src/").0, "src");
        assert_eq!(path_prefix_filters("./src/").0, "src");
        assert_eq!(path_prefix_filters(".\\src").0, "src");
        // A bare root means the whole repository, which is what the LIKE fallback does.
        assert_eq!(path_prefix_filters("/"), ("".to_string(), "%".to_string()));
    }

    #[test]
    fn test_dot_slash_prefix_still_finds_the_chunk() {
        let (mut store, dir) = temp_store("dot_slash");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let mut cfg = ace_core::config::AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        crate::sync::reconcile::reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        for prefix in ["src/a.rs", "./src/a.rs", "/src/a.rs"] {
            assert!(
                !store.regex_search("alpha", Some(prefix), 10).unwrap().is_empty(),
                "path_prefix {prefix:?} must find the file"
            );
        }

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Both loops push before comparing `out.len() >= limit`, so `limit == 0` yielded one
    /// record instead of none. Reachable via `retrieval.default_top_k = 0`.
    #[test]
    fn test_a_limit_of_zero_returns_no_rows() {
        let (store, dir) = temp_store("limit_zero");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let mut cfg = ace_core::config::AceConfig::default();
        cfg.embedding.provider = "openai_compat".to_string();
        let mut store = store;
        crate::sync::reconcile::reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        assert!(
            !store.regex_search("alpha", None, 10).unwrap().is_empty(),
            "fixture must match something"
        );
        assert!(
            store.regex_search("alpha", None, 0).unwrap().is_empty(),
            "limit 0 must return nothing, not the first match"
        );

        store
            .conn()
            .execute(
                "INSERT INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
                 VALUES ('h', 1, 'commit', 's', '')",
                [],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO git_decision_files(commit_hash, rel_path) VALUES ('h', 'src/a.rs')",
                [],
            )
            .unwrap();
        assert_eq!(
            store.get_git_decisions_for_files(&["src/a.rs".to_string()], 0).unwrap().len(),
            0,
            "limit 0 must return no git decisions"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `open_readonly` skipped the version check entirely, so `doctor` -- which opens read-only
    /// -- would report a healthy all-zero status for a database it could not actually read,
    /// because `compute_stats` swallows missing-column errors with `unwrap_or(0)`.
    #[test]
    fn test_readonly_open_refuses_a_database_from_another_schema_generation() {
        let (store, dir) = temp_store("readonly_schema");
        let path = dir.join("index.db");
        store.set_meta("schema_version", "1").unwrap();
        drop(store);

        let Err(err) = SqliteStore::open_readonly(&path) else {
            panic!("a v1 index must not open silently under a v2 build");
        };
        let msg = err.to_string();
        assert!(msg.contains("older than required"), "got {msg}");
        assert!(msg.contains("index --force"), "the error must name the fix: {msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The memo was keyed on `files` and `edges` alone, so a write that only touched
    /// `embedding_cache` -- which is exactly what draining the outbox does -- left
    /// `ace_workspace_status` reporting the previous count indefinitely.
    #[test]
    fn test_stats_notice_a_cache_write_that_touches_no_file_or_edge() {
        let (mut store, dir) = temp_store("stats_fingerprint");

        let before = store.stats("/ws", "local", 0).unwrap();
        assert_eq!(before.cached_embeddings, 0);
        assert_eq!(before.outbox_pending, 0);

        store
            .insert_embeddings_batch("m", &[(vec![1u8, 2, 3], vec![0.5, 0.5])])
            .unwrap();

        let after = store.stats("/ws", "local", 0).unwrap();
        assert_eq!(
            after.cached_embeddings, 1,
            "a write to embedding_cache must invalidate the memo"
        );
        assert_eq!(
            after.total_files, before.total_files,
            "this write genuinely does not change the file count"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// PRD §4.1 pins six pragmas. Two of them were missing -- `temp_store = MEMORY` and
    /// `cache_size = -16000` -- and nobody noticed because a missing pragma does not fail,
    /// it just quietly does the slow thing. With `temp_store` left at its FILE default, every
    /// resolution pass wrote its temp table (`_edge_match`, `_edge_scope`, `_l5_pick`) to disk
    /// and read it back: cold start was 50% slower on both synthetic scales.
    #[test]
    fn test_pragma_baseline_matches_the_storage_contract() {
        let (store, dir) = temp_store("pragmas");
        let pragma = |sql: &str| -> String {
            store
                .conn()
                .query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
                .map(|v| format!("{:?}", v))
                .unwrap_or_else(|e| format!("error: {}", e))
        };
        assert_eq!(pragma("PRAGMA journal_mode"), "Text(\"wal\")");
        assert_eq!(pragma("PRAGMA synchronous"), "Integer(1)", "NORMAL");
        assert_eq!(pragma("PRAGMA foreign_keys"), "Integer(1)");
        assert_eq!(pragma("PRAGMA temp_store"), "Integer(2)", "MEMORY");
        assert_eq!(pragma("PRAGMA cache_size"), "Integer(-16000)");
        assert_eq!(pragma("PRAGMA busy_timeout"), "Integer(5000)");

        // The read-only connection has to set its own copy: pragmas are per-connection.
        drop(store);
        let reader = SqliteStore::open_readonly(&dir.join("index.db")).unwrap();
        let ro = |sql: &str| -> String {
            reader
                .conn()
                .query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
                .map(|v| format!("{:?}", v))
                .unwrap_or_else(|e| format!("error: {}", e))
        };
        assert_eq!(ro("PRAGMA query_only"), "Integer(1)");
        assert_eq!(ro("PRAGMA temp_store"), "Integer(2)");
        assert_eq!(ro("PRAGMA cache_size"), "Integer(-16000)");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every foreign key that points *at* a table needs an index on the referencing column.
    ///
    /// SQLite enforces `ON DELETE CASCADE` / `SET NULL` by looking up the child rows, and
    /// without an index that lookup is a full table scan of the child table. Deleting one
    /// symbol scanned all 70k `chunks` rows (for `primary_symbol_id ... SET NULL`) and all
    /// 32k `symbols` rows (for `parent_symbol_id ... CASCADE`), which made a single-file
    /// reconcile take 1.9 s -- 99% of it inside one `DELETE FROM files`.
    #[test]
    fn test_foreign_key_targets_are_indexed() {
        let (store, dir) = temp_store("fkidx");
        let mut stmt = store
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap();
        let indexes: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .flatten()
            .collect();
        for required in [
            "idx_chunks_primary_symbol",
            "idx_symbols_parent",
            // Pre-existing ones, listed so a schema edit cannot quietly drop them either.
            "idx_chunks_file",
            "idx_symbols_file",
            "idx_edges_src_sym",
            "idx_edges_dst_sym",
            "idx_edges_src_file",
            "idx_edges_dst_file",
        ] {
            assert!(
                indexes.iter().any(|i| i == required),
                "missing index {} -- a cascade on that column will scan the whole table",
                required
            );
        }
        drop(stmt);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_embedding_dimension_locks_and_rejects_mismatch() {
        let (mut store, dir) = temp_store("embed_dim_lock");
        let model = "text-embedding-3-small";

        assert_eq!(store.locked_embedding_dim(model).unwrap(), None);
        let n = store
            .insert_embeddings_batch(model, &[(vec![1, 2, 3], vec![1.0, 0.0, 0.0, 0.0])])
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(store.locked_embedding_dim(model).unwrap(), Some(4));
        assert_eq!(store.get_meta("embedding_dim").unwrap().as_deref(), Some("4"));

        // A mismatched vector dimension for the same model must be rejected.
        let err = store
            .insert_embeddings_batch(model, &[(vec![4, 5, 6], vec![1.0, 0.0])])
            .unwrap_err();
        assert!(err.to_string().contains("dimension mismatch"), "got {}", err);

        // Non-finite values must also be rejected.
        let err_nan = store
            .insert_embeddings_batch(model, &[(vec![7, 8, 9], vec![f32::NAN, 0.0, 0.0, 0.0])])
            .unwrap_err();
        assert!(err_nan.to_string().contains("NaN or Inf"), "got {}", err_nan);

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_path_prefix_escapes_wildcards_and_respects_directory_boundary() {
        let (store, dir) = temp_store("path_prefix_boundary");
        store.conn().execute_batch(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
               (1, 'crates/ace/lib.rs', 'rust', 10, 1, X'01', 1),
               (2, 'crates/ace-cli/lib.rs', 'rust', 10, 1, X'02', 1),
               (3, 'src/a_b/mod.rs', 'rust', 10, 1, X'03', 1),
               (4, 'src/axb/mod.rs', 'rust', 10, 1, X'04', 1);
             INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
               (10, 1, 'crates/ace/lib.rs', 'alpha', X'10', 1, 1, 5, 'alpha', 'alpha'),
               (20, 2, 'crates/ace-cli/lib.rs', 'alpha', X'20', 1, 1, 5, 'alpha', 'alpha'),
               (30, 3, 'src/a_b/mod.rs', 'beta', X'30', 1, 1, 4, 'beta', 'beta'),
               (40, 4, 'src/axb/mod.rs', 'beta', X'40', 1, 1, 4, 'beta', 'beta');"
        ).unwrap();

        let fts_ace = store.fts_search("\"alpha\"", Some("crates/ace"), 10).unwrap();
        assert_eq!(fts_ace.len(), 1);
        assert_eq!(fts_ace[0].0.rel_path, "crates/ace/lib.rs");

        let ids_underscore = store.get_chunk_ids_by_path_prefix("src/a_b").unwrap();
        assert!(ids_underscore.contains(&30));
        assert!(!ids_underscore.contains(&40));

        let rx = store.regex_search("beta", Some("src/a_b"), 10).unwrap();
        assert_eq!(rx.len(), 1);
        assert_eq!(rx[0].rel_path, "src/a_b/mod.rs");

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The batched fetch must be a drop-in replacement for the per-id one: same rows, same
    /// fields, and a missing id is a miss rather than an error (a concurrent reconcile can
    /// delete a chunk between the vector search and the row fetch).
    #[test]
    fn test_batched_fetch_matches_per_id_and_tolerates_missing_ids() {
        let (store, dir) = temp_store("batch_fetch");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES
                   (1, 'src/a.rs', 'rust', 30, 1, X'01', 1);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
                   (10, 1, 'src/a.rs', 'alpha', X'02', 1, 2, 9, 'fn alpha() {}', 'fn alpha'),
                   (11, 1, 'src/a.rs', 'beta',  X'03', 4, 5, 8, 'fn beta() {}',  'fn beta');
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte) VALUES
                   (100, 1, 'alpha', 'alpha', 'function', 'fn alpha()', 'public', 1, 2, 0, 12);",
            )
            .unwrap();

        assert!(store.get_chunks_by_ids(&[]).unwrap().is_empty());
        assert!(store.get_symbols_by_ids(&[]).unwrap().is_empty());

        let all = store.get_chunks_by_ids(&[10, 11, 999]).unwrap();
        assert_eq!(all.len(), 2, "an id that no longer exists is absent, not an error");
        for id in [10i64, 11] {
            let single = store.get_chunk_by_id(id).unwrap().unwrap();
            let batched = &all[&id];
            assert_eq!(batched.content, single.content);
            assert_eq!(batched.rel_path, single.rel_path);
            assert_eq!(batched.symbol_name, single.symbol_name);
            assert_eq!(batched.start_line, single.start_line);
            assert_eq!(batched.end_line, single.end_line);
        }

        let symbols = store.get_symbols_by_ids(&[100, 999]).unwrap();
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[&100].name, "alpha");
        assert_eq!(symbols[&100].rel_path, "src/a.rs");

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// More ids than one statement's parameter cap must still come back complete.
    #[test]
    fn test_batched_fetch_spans_parameter_batches() {
        let (store, dir) = temp_store("batch_fetch_split");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/big.rs', 'rust', 10, 1, X'01', 1);",
            )
            .unwrap();
        let mut stmt = store
            .conn()
            .prepare(
                "INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                    start_line, end_line, non_ws_chars, content, pretokenized)
                 VALUES (?1, 1, 'src/big.rs', 'sym', X'02', ?1, ?1, 1, 'x', 'x')",
            )
            .unwrap();
        let ids: Vec<i64> = (1..=1_200).collect();
        for id in &ids {
            stmt.execute(params![id]).unwrap();
        }
        drop(stmt);

        let fetched = store.get_chunks_by_ids(&ids).unwrap();
        assert_eq!(fetched.len(), ids.len(), "1200 ids exceed the 500-per-statement cap");

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_unembedded_and_outbox_emit_identical_embedding_text() {
        let (store, dir) = temp_store("embed_text_parity");
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/auth.rs', 'rust', 32, 1, X'01', 1);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash,
                                    start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 'src/auth.rs', 'verify_token', X'BB', 1, 3, 18,
                           'fn verify_token() {}', 'fn verify token');
                 INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (10, 'upsert', 1);",
            )
            .unwrap();

        let unembedded = store.get_unembedded_chunks("test-model").unwrap();
        let outbox = store.take_outbox_batch(10).unwrap();
        assert_eq!(unembedded.len(), 1);
        assert_eq!(outbox.len(), 1);
        assert_eq!(unembedded[0].0, outbox[0].1);
        assert_eq!(unembedded[0].1, outbox[0].2);
        assert_eq!(
            unembedded[0].1,
            format_chunk_for_embedding("src/auth.rs", "verify_token", "fn verify_token() {}")
        );

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_open_validates_and_initializes_schema_version() {
        let (store, dir) = temp_store("schema_version_check");
        let db_path = dir.join("index.db");
        assert_eq!(
            store.get_meta("schema_version").unwrap().as_deref(),
            Some(CURRENT_SCHEMA_VERSION.to_string().as_str())
        );

        store.set_meta("schema_version", "1").unwrap();
        drop(store);
        let err_old = SqliteStore::open(&db_path).err().unwrap().to_string();
        assert!(err_old.contains("older than required"), "got {err_old}");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE meta_state SET value = '99' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        drop(conn);
        let err_new = SqliteStore::open(&db_path).err().unwrap().to_string();
        assert!(err_new.contains("newer than supported"), "got {err_new}");

        let _ = std::fs::remove_dir_all(dir);
    }
}
