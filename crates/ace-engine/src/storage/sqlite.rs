mod embeddings;
mod graph;
mod search;
#[cfg(test)]
mod tests;

use ace_core::error::{AceError, AceResult};
use ace_core::model::WorkspaceStats;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;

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
-- The stale-AST repair sweep in `reconcile.rs` must find every edge the FK cascade
-- orphaned (confidence > 0 with a NULL target). Without this partial index that sweep
-- walks all ~3.9M NULL-`dst_symbol_id` entries of `idx_edges_dst_sym` -- measured
-- ~0.4 s CPU warm, ~2.4 s cold at 30k files, on every single-file reconcile. The
-- index holds only the orphans (empty in steady state), so the sweep becomes a
-- no-op probe; `INDEXED BY` pins it because the planner otherwise prefers the
-- dst_sym index, whose NULL run is the very thing being swept.
CREATE INDEX IF NOT EXISTS idx_edges_stale_ast ON edges(confidence)
    WHERE dst_symbol_id IS NULL AND confidence > 0.0
      AND source NOT IN ('scip', 'import');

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
    // A bare `.` (or `.\`, now `.` after the separator normalisation) means the current
    // directory, i.e. the whole repo. Without this it stayed the literal prefix `.`, which no
    // `rel_path` starts with, so the most natural "search everything" spelling returned nothing.
    if normalised == "." {
        normalised.clear();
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
///
/// Bumped to 4 when the partial index `idx_edges_stale_ast` was added: the stale-AST
/// repair sweep in `reconcile.rs` is pinned to it with `INDEXED BY`, so a version-3
/// database (without the index) would make every reconcile fail its own UPDATE.
/// Rebuild with `index --force`.
pub const CURRENT_SCHEMA_VERSION: u32 = 4;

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

/// PRD §5.3 breadcrumb (`// File: <rel_path> | Scope: <parent_qualified_name>`) followed by
/// the chunk body. The prefix must stay byte-identical to the chunker's `pretokenized`
/// header so the lexical and vector channels score the same shape; the scope is what tells
/// `Store::save` from `Tx::save` when only one of them is relevant to the query.
pub fn format_chunk_for_embedding_scoped(rel_path: &str, scope: &str, content: &str) -> String {
    if scope.is_empty() {
        format!("// File: {}\n{}", rel_path, content)
    } else {
        format!("// File: {} | Scope: {}\n{}", rel_path, scope, content)
    }
}

/// Canonical text representation fed into embedding models for both cold indexing and
/// incremental outbox draining, so vectors from both paths live in the exact same space.
///
/// Kept for callers that only have a symbol name; the embedding paths use
/// [`format_chunk_for_embedding_scoped`] because the PRD breadcrumb names the parent scope,
/// which is not recoverable from a symbol name alone.
pub fn format_chunk_for_embedding(rel_path: &str, _symbol_name: &str, content: &str) -> String {
    format_chunk_for_embedding_scoped(rel_path, "", content)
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
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(db_path).map_err(|e| AceError::Storage(e.to_string()))?;
        let store = Self {
            conn,
            stats_cache: std::cell::RefCell::new(None),
        };
        // Set `busy_timeout` before the schema probe below so a brief concurrent write lock
        // waits instead of failing immediately with SQLITE_BUSY and misreporting a missing
        // schema version.
        store
            .conn
            .execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| AceError::Storage(e.to_string()))?;
        // The version gate runs *before* the DDL. `SCHEMA_DDL` is additive (`IF NOT
        // EXISTS`), so running it first grafted the current build's tables onto an
        // old-version database and only then rejected it -- leaving a half-migrated file
        // behind the hard error that `index --force` exists to produce from a clean state.
        // Only a database with none of our tables may proceed ungated: that is either a
        // fresh file (the DDL plus the stamp below turns it into a versioned index) or a
        // foreign one (it already has tables, so the gate below refuses it).
        let has_our_tables: bool = store
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master
                  WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                  LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| AceError::Storage(e.to_string()))?
            .is_some();
        if has_our_tables {
            let versioned: bool = store
                .conn
                .query_row(
                    "SELECT 1 FROM sqlite_master
                      WHERE type = 'table' AND name = 'meta_state'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| AceError::Storage(e.to_string()))?
                .is_some();
            if !versioned {
                return Err(AceError::Storage(format!(
                    "Index has tables but no schema_version (this build expects {}); run `local-ace index --force` to rebuild.",
                    CURRENT_SCHEMA_VERSION
                )));
            }
            store.check_schema_version()?;
        }
        store
            .conn
            .execute_batch(SCHEMA_DDL)
            .map_err(|e| AceError::Storage(e.to_string()))?;
        store.ensure_schema_version()?;
        Ok(store)
    }

    pub fn open_readonly(db_path: &Path) -> AceResult<Self> {
        Self::open_readonly_with_cache(db_path, 16000)
    }

    /// `open_readonly` with an explicit page-cache ceiling (KiB).
    ///
    /// PRD §1 caps steady RSS, and every connection carries its own `cache_size`:
    /// a 2-4 connection read pool multiplies that budget. Three 16 MiB readers
    /// plus the writer already allow 64 MiB of page cache, which alone exceeds
    /// the small-repo 35 MB SLO, so the pool opens its readers with a smaller
    /// ceiling instead of inheriting the single-connection default.
    pub fn open_readonly_with_cache(db_path: &Path, cache_kib: i32) -> AceResult<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| AceError::Storage(e.to_string()))?;
        conn.execute_batch(&format!(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -{};",
            cache_kib.max(256)
        ))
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
            .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
                r.get::<_, i64>(0)
            })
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
            .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
                r.get::<_, String>(0)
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

    pub fn clear_meta(&self, key: &str) -> AceResult<()> {
        self.conn
            .execute("DELETE FROM meta_state WHERE key = ?1", params![key])
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(())
    }

    /// True when nothing has been indexed yet.
    ///
    /// `stats()` answers the same question but runs seven counting queries, several of them
    /// full scans of `edges`. It was being called on *every* tool invocation just to ask
    /// "is this empty?", which cost ~124 ms per search on a 450k-edge graph.
    pub fn is_empty(&self) -> AceResult<bool> {
        // `query_row` answers `QueryReturnedNoRows` for an empty `chunks` table, which is
        // the normal "nothing indexed" case. Every other error used to be flattened into
        // that same `Ok(true)` by `.ok()`, so a broken or locked index answered "empty" and
        // callers reported `[ERR_INDEX_BUILDING]` instead of the real failure.
        match self
            .conn
            .query_row("SELECT 1 FROM chunks LIMIT 1", [], |r| r.get::<_, i64>(0))
        {
            Ok(_) => Ok(false),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
            Err(e) => Err(AceError::Storage(e.to_string())),
        }
    }

    /// Fingerprint of everything [`Self::compute_stats`] reads.
    ///
    /// Four O(1) lookups: the file count and newest `indexed_at` catch a reconcile, the edge
    /// count and newest edge id catch an edge-only change (a SCIP import rewrites `edges`
    /// without touching `files`). Counting `edges` is a covering scan of one integer column,
    /// which is why it is affordable here but not a substitute for the cached answer.
    fn stats_fingerprint(&self) -> AceResult<String> {
        // O(1) invalidation key:
        // - `PRAGMA data_version` increments whenever any *other* connection commits (including
        //   the watcher thread or external `local-ace index`), catching every table and even
        //   in-place updates that preserve row counts and `MAX(id)`.
        // - `total_changes()` increments on every INSERT/UPDATE/DELETE executed on *this*
        //   connection (including in-place `UPDATE edges` that the old count-based key missed).
        //
        // Measured on ZCodium (18.6k files / 818k edges): the old multi-table COUNT/MAX scan
        // took ~444 ms cold (~3.8 ms warm); this takes 0.007 ms.
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let total_changes: i64 = self
            .conn
            .query_row("SELECT total_changes()", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok(format!("{data_version}:{total_changes}"))
    }

    /// Workspace counters, memoised on [`Self::stats_fingerprint`].
    ///
    /// `status` is a polling tool -- an agent may ask for it after every edit -- and the
    /// underlying seven `COUNT(*)` passes cost ~55 ms on a 36k-chunk repository while the
    /// answer only changes when the index does. The per-call arguments are re-applied on a
    /// hit, so a cached entry never reports another workspace's root or a stale dirty count.
    pub fn stats(
        &self,
        workspace_root: &str,
        embedding_provider: &str,
        dirty_files: usize,
    ) -> AceResult<WorkspaceStats> {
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

    fn compute_stats(
        &self,
        workspace_root: &str,
        embedding_provider: &str,
        dirty_files: usize,
    ) -> AceResult<WorkspaceStats> {
        // These used to be `unwrap_or(0)`, which turned a broken connection or a missing
        // table into a fully "healthy" report of zeros -- `doctor` would print
        // `files: 0, chunks: 0, integrity ok` for a database it could not actually read, and
        // the caller had no way to tell that apart from an empty index. `compute_stats`
        // already returns `AceResult`; this makes that channel real.
        let count = |table: &str| -> AceResult<usize> {
            let sql = format!("SELECT COUNT(*) FROM {}", table);
            let n: i64 = self
                .conn
                .query_row(&sql, [], |r| r.get(0))
                .map_err(|e| AceError::Storage(format!("{}: {}", sql, e)))?;
            Ok(n as usize)
        };
        // Fold all 8 edge counters into one sequential pass over `edges` instead of 8 separate
        // table/index scans (measured on ZCodium's 818k edges: ~1,136 ms -> ~243 ms, exact same
        // counts). File-level import edges (`source='import'`) are excluded from the bare trio:
        // they exist only once their import resolved, so counting them as "bare, unresolved"
        // would report repair work that never happens.
        let (
            total_edges,
            scip_edges,
            edges_resolved,
            edges_bare,
            edges_bare_resolvable,
            edges_bare_resolved,
            edges_method,
            edges_method_resolved,
        ): (usize, usize, usize, usize, usize, usize, usize, usize) = self
            .conn
            .query_row(
                "SELECT
                     COUNT(*),
                     COALESCE(SUM(CASE WHEN source = 'scip' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN dst_symbol_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN receiver_hint IS NULL AND source <> 'import' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN receiver_hint IS NULL AND source <> 'import'
                                        AND EXISTS (SELECT 1 FROM symbols s WHERE s.name = edges.dst_name_hint)
                                       THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN receiver_hint IS NULL AND source <> 'import'
                                        AND dst_symbol_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN receiver_hint IS NOT NULL THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN receiver_hint IS NOT NULL AND dst_symbol_id IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM edges",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as usize,
                        r.get::<_, i64>(1)? as usize,
                        r.get::<_, i64>(2)? as usize,
                        r.get::<_, i64>(3)? as usize,
                        r.get::<_, i64>(4)? as usize,
                        r.get::<_, i64>(5)? as usize,
                        r.get::<_, i64>(6)? as usize,
                        r.get::<_, i64>(7)? as usize,
                    ))
                },
            )
            .map_err(|e| AceError::Storage(format!("computing edge stats: {}", e)))?;
        let total_chunks = count("chunks")?;
        let tier = if total_chunks >= 20_000 {
            "tier_b_partitioned_ann"
        } else {
            "tier_a_sqlite_simd"
        };
        Ok(WorkspaceStats {
            workspace_root: workspace_root.to_string(),
            storage_tier: tier.to_string(),
            total_files: count("files")?,
            total_symbols: count("symbols")?,
            total_chunks,
            cached_embeddings: count("embedding_cache")?,
            total_edges,
            scip_edges,
            edges_resolved,
            edges_bare,
            edges_bare_resolvable,
            edges_bare_resolved,
            edges_method,
            edges_method_resolved,
            git_decisions: count("git_decisions")?,
            embedding_provider: embedding_provider.to_string(),
            dirty_files,
            outbox_pending: count("outbox_events")?,
        })
    }
}
