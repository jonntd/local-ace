use crate::storage::sqlite::SqliteStore;
use ace_core::error::{AceError, AceResult};
use rusqlite::params;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Deserialize)]
pub struct ScipEdgeDump {
    pub edges: Vec<ScipEdgeItem>,
}

#[derive(Debug, Deserialize)]
pub struct ScipEdgeItem {
    pub src_path: String,
    /// 1-based line of the call, matching `edges.call_line` and every editor gutter.
    /// A producer emitting 0-based SCIP positions must add 1 before writing the dump.
    pub src_line: u32,
    pub dst_path: String,
    pub dst_symbol: String,
}

/// What a SCIP import actually accomplished.
///
/// `skipped` matters more than it looks: SCIP indexes the whole compilation graph,
/// while we only hold the files we were allowed to walk. A dump that imports zero
/// edges almost always means the paths did not line up, not that the dump was bad.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScipImportReport {
    pub imported: usize,
    pub skipped: usize,
    /// Dump lines that described an edge we had already written this run.
    ///
    /// SCIP emits one occurrence per call, so `a.contains(x) || b.contains(y)` on a
    /// single line arrives as two entries. Our `edges` row carries no column that
    /// could tell them apart, so they collapse to one -- counted here instead of
    /// silently vanishing.
    pub duplicates: usize,
}

/// Strips a SCIP descriptor down to its last segment.
///
/// SCIP symbol strings are fully qualified and use three separators: `::` for
/// modules, `.` for namespaces, and `#` for method descriptors
/// (`crate::b::beta().`, `MyType#beta().`). Our `symbols.name` column stores the
/// bare identifier, so an exact match against the full descriptor never fires.
/// Public because `bench scip --root --scip` normalises truth edges through the
/// same rule it compares against `edges.dst_name_hint`.
pub fn short_symbol_name(symbol: &str) -> &str {
    // Trim the trailing descriptor noise (`().`) *before* looking for separators.
    // `MyType#beta().` ends in a `.`, so splitting first would yield an empty tail
    // and silently fall back to the fully-qualified string.
    let trimmed = symbol.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
    let mut cut = 0usize;
    for sep in ["::", ".", "#", "/"] {
        if let Some(idx) = trimmed.rfind(sep) {
            cut = cut.max(idx + sep.len());
        }
    }
    let tail = &trimmed[cut..];
    if tail.is_empty() {
        symbol
    } else {
        tail
    }
}

/// A mistyped `--file` pointing at a block device or a multi-gigabyte artifact would
/// otherwise be slurped into memory until the process dies. Refuse before reading,
/// with the size in the message.
const MAX_SCIP_BYTES: u64 = 512 * 1024 * 1024;

fn read_scip_bytes(path: &Path) -> AceResult<Vec<u8>> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_SCIP_BYTES {
        return Err(AceError::Internal(format!(
            "SCIP dump {} is {} MiB; this build refuses dumps over 512 MiB.",
            path.display(),
            len / (1024 * 1024)
        )));
    }
    Ok(std::fs::read(path)?)
}

/// Auto-detects native binary `.scip` (Protobuf) vs `.json` edge dump and imports into SQLite.
pub fn import_scip(store: &mut SqliteStore, scip_path: &Path) -> AceResult<ScipImportReport> {
    let bytes = read_scip_bytes(scip_path)?;
    let is_json = scip_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
        || bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) == Some(b'{');
    if is_json {
        let raw = std::str::from_utf8(&bytes)
            .map_err(|e| AceError::Internal(format!("Invalid UTF-8 in SCIP JSON: {}", e)))?;
        let dump: ScipEdgeDump = serde_json::from_str(raw)
            .map_err(|e| AceError::Internal(format!("Invalid SCIP JSON file: {}", e)))?;
        import_scip_edges(store, dump.edges)
    } else {
        let edges = decode_scip_protobuf_edges(&bytes)?;
        import_scip_edges(store, edges)
    }
}

pub fn import_scip_json(
    store: &mut SqliteStore,
    scip_json_path: &Path,
) -> AceResult<ScipImportReport> {
    let bytes = read_scip_bytes(scip_json_path)?;
    let raw = std::str::from_utf8(&bytes)
        .map_err(|e| AceError::Internal(format!("Invalid UTF-8 in SCIP JSON: {}", e)))?;
    let dump: ScipEdgeDump = serde_json::from_str(raw)
        .map_err(|e| AceError::Internal(format!("Invalid SCIP JSON file: {}", e)))?;
    import_scip_edges(store, dump.edges)
}

fn import_scip_edges(
    store: &mut SqliteStore,
    edges: Vec<ScipEdgeItem>,
) -> AceResult<ScipImportReport> {
    let tx = store
        .conn_mut()
        .transaction()
        .map_err(|e| AceError::Storage(e.to_string()))?;

    let mut report = ScipImportReport::default();
    // A `.ok()` on `query_row` folds a broken database into "path not in index": the row
    // is counted as skipped and the corruption is invisible. "No such path" is an
    // expected answer; anything else is an error the caller must see.
    let file_id = |rel: &str| -> AceResult<Option<i64>> {
        match tx.query_row(
            "SELECT id FROM files WHERE rel_path = ?1",
            params![rel],
            |r| r.get(0),
        ) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AceError::Storage(e.to_string())),
        }
    };
    // The DELETE below keys on (src file, line, callee hint), so two dump lines whose
    // stored hint matches each other's full descriptor or short form would erase each
    // other's freshly written row: the counter would claim 488 imported while the table
    // held 482. Track the hints actually written so a repeat is skipped only when it
    // would collide with an earlier row; keying on the short name alone collapsed two
    // distinct qualified call sites that share a short name on one line.
    let mut written: HashSet<(i64, u32, String)> = HashSet::new();
    for item in edges {
        let (sf, df) = match (file_id(&item.src_path)?, file_id(&item.dst_path)?) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                report.skipped += 1;
                continue;
            }
        };

        let short = short_symbol_name(&item.dst_symbol);
        if written.contains(&(sf, item.src_line, item.dst_symbol.clone()))
            || written.contains(&(sf, item.src_line, short.to_string()))
        {
            report.duplicates += 1;
            continue;
        }
        written.insert((sf, item.src_line, item.dst_symbol.clone()));
        let dst_sid: Option<i64> = match tx.query_row(
            "SELECT id FROM symbols WHERE file_id = ?1 AND name = ?2
             UNION ALL
             SELECT id FROM symbols WHERE file_id = ?1 AND name = ?3
             LIMIT 1",
            params![df, item.dst_symbol, short],
            |r| r.get(0),
        ) {
            Ok(id) => Some(id),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(AceError::Storage(e.to_string())),
        };

        // Clear whatever the cascade guessed at this call site before recording the
        // compiler's answer. Matching on both the full descriptor and its short form
        // is what lets this replace an AST edge -- the AST only ever knew `beta`,
        // never `crate::b::beta`.
        //
        // Dropping the `source = 'ast'` filter is deliberate: it makes a re-import
        // idempotent, where the old filter would stack a second identical scip row
        // on top of the first. The `edge_kind` filter is not optional: a type edge
        // (`extends`, `implements`, `references`) can share both the line and the
        // callee name with the call SCIP is correcting, and deleting it would drop
        // a relation the compiler never spoke about.
        tx.execute(
            "DELETE FROM edges
             WHERE src_file_id = ?1 AND call_line = ?2 AND dst_name_hint IN (?3, ?4)
               AND edge_kind = 'calls'",
            params![sf, item.src_line, item.dst_symbol, short],
        )
        .map_err(|e| AceError::Storage(e.to_string()))?;
        tx.execute(
            "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
             VALUES (?1, NULL, ?2, ?3, ?4, NULL, NULL, 'calls', ?5, 1.0, 'scip')",
            params![sf, df, dst_sid, item.dst_symbol, item.src_line],
        )
        .map_err(|e| AceError::Storage(e.to_string()))?;
        report.imported += 1;
    }
    tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;
    Ok(report)
}

struct ScipOccurrence {
    /// `None` when the occurrence carries no usable position (scip.proto allows
    /// range-less occurrences); such entries must not become edges.
    start_line: Option<u32>,
    symbol: String,
    symbol_roles: i32,
}

struct ScipDocument {
    relative_path: String,
    occurrences: Vec<ScipOccurrence>,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> AceResult<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            return Err(AceError::Internal(
                "Truncated varint in SCIP protobuf".into(),
            ));
        }
        let byte = buf[*pos];
        *pos += 1;
        if shift == 63 && (byte & 0x7f) > 1 {
            return Err(AceError::Internal(
                "Varint overflow in SCIP protobuf".into(),
            ));
        }
        result |= ((byte & 0x7f) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err(AceError::Internal(
                "Varint overflow in SCIP protobuf".into(),
            ));
        }
    }
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> AceResult<&'a [u8]> {
    let len = read_varint(buf, pos)? as usize;
    // `checked_add`, not `*pos + len`: a malformed varint makes `len` as large as
    // `usize::MAX`, the unchecked add wraps to a small number, the bounds check passes, and
    // the slice below panics. A corrupt `.scip` file must produce an error, not a crash.
    let end = pos.checked_add(len).ok_or_else(|| {
        AceError::Internal("Length-delimited field overflows in SCIP protobuf".into())
    })?;
    if end > buf.len() {
        return Err(AceError::Internal(
            "Truncated length-delimited field in SCIP protobuf".into(),
        ));
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> AceResult<()> {
    match wire_type {
        0 => {
            let _ = read_varint(buf, pos)?;
        }
        1 => {
            if buf.len().saturating_sub(*pos) < 8 {
                return Err(AceError::Internal(
                    "Truncated 64-bit field in SCIP protobuf".into(),
                ));
            }
            *pos += 8;
        }
        2 => {
            let _ = read_bytes(buf, pos)?;
        }
        5 => {
            if buf.len().saturating_sub(*pos) < 4 {
                return Err(AceError::Internal(
                    "Truncated 32-bit field in SCIP protobuf".into(),
                ));
            }
            *pos += 4;
        }
        _ => {
            return Err(AceError::Internal(format!(
                "Unsupported protobuf wire type {} in SCIP file",
                wire_type
            )));
        }
    }
    Ok(())
}

fn parse_occurrence(buf: &[u8]) -> AceResult<ScipOccurrence> {
    let mut pos = 0usize;
    let mut legacy_line: Option<u32> = None;
    let mut seen_legacy_range_elem = false;
    let mut typed_line: Option<u32> = None;
    let mut symbol = String::new();
    let mut symbol_roles = 0i32;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        match (field, wire) {
            (1, 2) => {
                // packed repeated int32 range: [start_line, start_col, ...]
                let raw = read_bytes(buf, &mut pos)?;
                let mut rpos = 0usize;
                if rpos < raw.len() {
                    let raw_val = read_varint(raw, &mut rpos)?;
                    if !seen_legacy_range_elem {
                        seen_legacy_range_elem = true;
                        if let Ok(line) = i32::try_from(raw_val) {
                            if line >= 0 {
                                legacy_line = Some(line as u32);
                            }
                        }
                    }
                }
            }
            (1, 0) => {
                // unpacked repeated int32 range
                let raw_val = read_varint(buf, &mut pos)?;
                if !seen_legacy_range_elem {
                    seen_legacy_range_elem = true;
                    if let Ok(line) = i32::try_from(raw_val) {
                        if line >= 0 {
                            legacy_line = Some(line as u32);
                        }
                    }
                }
            }
            (2, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                symbol = String::from_utf8_lossy(raw).into_owned();
            }
            (3, 0) => {
                symbol_roles = read_varint(buf, &mut pos)? as i32;
            }
            // scip-go >= 0.2 emits the typed `single_line_range` / `multi_line_range`
            // oneof instead of the deprecated `repeated int32` form. The protobuf spec
            // says the typed form takes precedence when both are present.
            (8, 2) | (9, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                if let Some(line) = parse_range_start_line(raw)? {
                    typed_line = Some(line);
                }
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Ok(ScipOccurrence {
        start_line: typed_line.or(legacy_line),
        symbol,
        symbol_roles,
    })
}

/// Both typed SCIP range variants (`SingleLineRange`, `MultiLineRange`) keep the
/// starting line in sub-message field 1.
fn parse_range_start_line(buf: &[u8]) -> AceResult<Option<u32>> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        if field == 1 && wire == 0 {
            let raw_val = read_varint(buf, &mut pos)?;
            return Ok(i32::try_from(raw_val)
                .ok()
                .filter(|&l| l >= 0)
                .map(|l| l as u32));
        }
        skip_field(buf, &mut pos, wire)?;
    }
    Ok(None)
}

fn parse_document(buf: &[u8]) -> AceResult<ScipDocument> {
    let mut pos = 0usize;
    let mut relative_path = String::new();
    let mut occurrences = Vec::new();
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        match (field, wire) {
            (1, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                relative_path = String::from_utf8_lossy(raw).replace('\\', "/");
            }
            (2, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                occurrences.push(parse_occurrence(raw)?);
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Ok(ScipDocument {
        relative_path,
        occurrences,
    })
}

/// Decodes a native binary SCIP `Index` protobuf into call/reference edges.
///
/// SCIP `Occurrence.symbol_roles` bit 0 (`0x1`) marks a Definition; all other occurrences
/// referencing a known non-local definition symbol become 1-based edges. Occurrences may
/// carry their position either in the deprecated `repeated int32` range or in the typed
/// `single_line_range` / `multi_line_range` messages (scip-go >= 0.2 emits only the typed
/// form); the typed form wins. Occurrences with no position at all are dropped instead of
/// being pinned to line 1.
pub fn decode_scip_protobuf_edges(bytes: &[u8]) -> AceResult<Vec<ScipEdgeItem>> {
    let mut pos = 0usize;
    let mut docs = Vec::new();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x7;
        match (field, wire) {
            (2, 2) => {
                let raw = read_bytes(bytes, &mut pos)?;
                docs.push(parse_document(raw)?);
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    // Pass 1: map each non-local SCIP symbol to its defining document path.
    let mut defs: HashMap<String, String> = HashMap::new();
    for doc in &docs {
        if doc.relative_path.is_empty() {
            continue;
        }
        for occ in &doc.occurrences {
            if (occ.symbol_roles & 0x1) != 0
                && !occ.symbol.is_empty()
                && !occ.symbol.starts_with("local ")
            {
                defs.entry(occ.symbol.clone())
                    .or_insert_with(|| doc.relative_path.clone());
            }
        }
    }

    // Pass 2: convert non-definition occurrences into 1-based edges.
    let mut edges = Vec::new();
    for doc in &docs {
        if doc.relative_path.is_empty() {
            continue;
        }
        for occ in &doc.occurrences {
            if (occ.symbol_roles & 0x1) != 0
                || occ.symbol.is_empty()
                || occ.symbol.starts_with("local ")
            {
                continue;
            }
            // A range-less occurrence names a symbol but not a source position. An edge
            // anchored to nothing would surface as a fabricated call at line 1 -- every
            // scip-go edge used to come out as `auth.go:1 -> ...` because of this.
            let Some(start_line) = occ.start_line else {
                continue;
            };
            if let Some(dst_path) = defs.get(&occ.symbol) {
                edges.push(ScipEdgeItem {
                    src_path: doc.relative_path.clone(),
                    src_line: start_line.saturating_add(1),
                    dst_path: dst_path.clone(),
                    dst_symbol: occ.symbol.clone(),
                });
            }
        }
    }
    Ok(edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::reconcile::reconcile_workspace;
    use ace_core::config::AceConfig;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_scip_import_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    /// Indexes a two-file workspace where `a.rs` calls `beta()` from `b.rs`.
    fn indexed_workspace(name: &str) -> (std::path::PathBuf, SqliteStore) {
        let dir = temp_workspace(name);
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {\n    beta();\n}\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();
        (dir, store)
    }

    fn write_dump(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("dump.json");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn edge_rows(store: &SqliteStore) -> Vec<(f64, String, Option<i64>, String)> {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT confidence, source, dst_symbol_id, dst_name_hint
                 FROM edges WHERE dst_name_hint LIKE '%beta%' ORDER BY confidence DESC",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    #[test]
    fn test_import_replaces_the_ast_guess_and_binds_the_symbol() {
        let (dir, mut store) = indexed_workspace("replace");
        let before = edge_rows(&store);
        assert!(
            before.iter().any(|(_, src, _, _)| src == "ast"),
            "the cascade should have produced an AST edge to replace, got {:?}",
            before
        );

        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":2,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"}]}"#,
        );
        let report = import_scip_json(&mut store, &dump).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped, 0);

        let after = edge_rows(&store);
        assert!(
            !after.iter().any(|(_, src, _, _)| src == "ast"),
            "the compiler's answer must replace the heuristic one, got {:?}",
            after
        );
        let scip = after
            .iter()
            .find(|(_, src, _, _)| src == "scip")
            .expect("a scip edge must exist");
        assert_eq!(scip.0, 1.0);
        assert!(
            scip.2.is_some(),
            "the fully-qualified descriptor must still bind to a symbol row"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_reimporting_the_same_dump_does_not_duplicate_edges() {
        let (dir, mut store) = indexed_workspace("idem");
        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":2,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"}]}"#,
        );
        import_scip_json(&mut store, &dump).unwrap();
        let first = edge_rows(&store).len();
        import_scip_json(&mut store, &dump).unwrap();
        assert_eq!(
            edge_rows(&store).len(),
            first,
            "importing twice must be a no-op, not a duplicate"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scip_import_keeps_a_type_edge_on_the_same_line_and_name() {
        // `class X extends beta` and `beta()` can occupy one line and share the
        // name hint. SCIP corrects the call, not the inheritance relation.
        let (dir, mut store) = indexed_workspace("keep_type_edge");
        let sf: i64 = store
            .conn()
            .query_row(
                "SELECT id FROM files WHERE rel_path = 'src/a.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        store
            .conn_mut()
            .execute(
                "INSERT INTO edges(src_file_id, src_symbol_id, dst_file_id, dst_symbol_id, \
                 dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source) \
                 VALUES (?1, NULL, NULL, NULL, 'beta', NULL, NULL, 'extends', 2, 0.95, 'ast')",
                params![sf],
            )
            .unwrap();

        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":2,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"}]}"#,
        );
        assert_eq!(import_scip_json(&mut store, &dump).unwrap().imported, 1);

        let kinds: Vec<String> = {
            let mut stmt = store
                .conn()
                .prepare("SELECT edge_kind FROM edges WHERE dst_name_hint LIKE '%beta%' ORDER BY edge_kind")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(
            kinds.iter().any(|k| k == "extends"),
            "the type relation must survive, got {kinds:?}"
        );
        assert!(
            kinds.iter().any(|k| k == "calls"),
            "the compiler's call must be recorded, got {kinds:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unindexed_paths_are_counted_as_skipped_not_imported() {
        let (dir, mut store) = indexed_workspace("skip");
        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":2,
                         "dst_path":"vendor/not_indexed.rs","dst_symbol":"beta"}]}"#,
        );
        let report = import_scip_json(&mut store, &dump).unwrap();
        assert_eq!(report.imported, 0);
        assert_eq!(report.skipped, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_two_calls_on_one_line_report_one_row_and_one_collapse() {
        // `a.beta(x) || b.beta(y)` is two SCIP occurrences on one line, but our edge row
        // has no column that could tell them apart. The counter has to say so instead of
        // claiming two imports while the table holds one.
        let (dir, mut store) = indexed_workspace("collapse");
        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":2,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"},
                        {"src_path":"src/a.rs","src_line":2,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"}]}"#,
        );
        let report = import_scip_json(&mut store, &dump).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.duplicates, 1);
        assert_eq!(
            edge_rows(&store)
                .iter()
                .filter(|(_, s, _, _)| s == "scip")
                .count(),
            1,
            "the stored row count must match what the report claims"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_two_distinct_symbols_with_the_same_short_name_on_one_line_both_import() {
        // `a::beta(x) || b::beta(y)` on one line: two qualified descriptors share the
        // short name `beta`. The DELETE only clears rows whose hint matches the full
        // descriptor or its short form, so these two rows cannot erase each other -- both
        // call sites must be recorded, not one counted as a duplicate of the other.
        let dir = temp_workspace("same_short");
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();
        std::fs::write(dir.join("src/c.rs"), "pub fn beta() {}\n").unwrap();
        let cfg = AceConfig::default();
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        reconcile_workspace(&mut store, &dir, &cfg).unwrap();

        let dump = write_dump(
            &dir,
            r#"{"edges":[{"src_path":"src/a.rs","src_line":1,
                         "dst_path":"src/b.rs","dst_symbol":"crate::b::beta"},
                        {"src_path":"src/a.rs","src_line":1,
                         "dst_path":"src/c.rs","dst_symbol":"crate::c::beta"}]}"#,
        );
        let report = import_scip_json(&mut store, &dump).unwrap();
        assert_eq!(
            report.imported, 2,
            "two distinct qualified call sites must both be imported"
        );
        assert_eq!(report.duplicates, 0);
        let scip_rows = edge_rows(&store)
            .into_iter()
            .filter(|(_, src, _, _)| src == "scip")
            .count();
        assert_eq!(
            scip_rows, 2,
            "the table must hold both imported rows, not one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_short_symbol_name_handles_every_scip_separator() {
        assert_eq!(short_symbol_name("crate::b::beta"), "beta");
        assert_eq!(short_symbol_name("MyType#beta()."), "beta");
        assert_eq!(short_symbol_name("mod.space.beta"), "beta");
        assert_eq!(short_symbol_name("beta"), "beta");
    }

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_bytes_field(field: u64, payload: &[u8], out: &mut Vec<u8>) {
        encode_varint((field << 3) | 2, out);
        encode_varint(payload.len() as u64, out);
        out.extend_from_slice(payload);
    }

    fn encode_occurrence(start_line_0based: u32, symbol: &str, roles: i32) -> Vec<u8> {
        let mut occ = Vec::new();
        let mut packed_range = Vec::new();
        encode_varint(start_line_0based as u64, &mut packed_range);
        encode_varint(4, &mut packed_range);
        encode_bytes_field(1, &packed_range, &mut occ);
        encode_bytes_field(2, symbol.as_bytes(), &mut occ);
        if roles != 0 {
            encode_varint(3 << 3, &mut occ);
            encode_varint(roles as u64, &mut occ);
        }
        occ
    }

    /// `SingleLineRange` sub-message: line(1), start_character(2), end_character(3).
    fn encode_single_line_range(line: u32, start_char: u32, end_char: u32) -> Vec<u8> {
        let mut r = Vec::new();
        for (field, value) in [(1u64, line), (2, start_char), (3, end_char)] {
            encode_varint(field << 3, &mut r);
            encode_varint(value as u64, &mut r);
        }
        r
    }

    /// `MultiLineRange` sub-message: start_line(1), start_character(2), end_line(3),
    /// end_character(4).
    fn encode_multi_line_range(
        start_line: u32,
        start_char: u32,
        end_line: u32,
        end_char: u32,
    ) -> Vec<u8> {
        let mut r = Vec::new();
        for (field, value) in [
            (1u64, start_line),
            (2, start_char),
            (3, end_line),
            (4, end_char),
        ] {
            encode_varint(field << 3, &mut r);
            encode_varint(value as u64, &mut r);
        }
        r
    }

    /// scip-go >= 0.2 occurrence: typed range in field 8 (single-line) or 9 (multi-line),
    /// no deprecated `repeated int32` range.
    fn encode_typed_occurrence(
        range_field: u64,
        range: &[u8],
        symbol: &str,
        roles: i32,
    ) -> Vec<u8> {
        let mut occ = Vec::new();
        encode_bytes_field(range_field, range, &mut occ);
        encode_bytes_field(2, symbol.as_bytes(), &mut occ);
        if roles != 0 {
            encode_varint(3 << 3, &mut occ);
            encode_varint(roles as u64, &mut occ);
        }
        occ
    }

    fn encode_document(rel_path: &str, occs: &[Vec<u8>]) -> Vec<u8> {
        let mut doc = Vec::new();
        encode_bytes_field(1, rel_path.as_bytes(), &mut doc);
        for occ in occs {
            encode_bytes_field(2, occ, &mut doc);
        }
        doc
    }

    #[test]
    fn test_import_native_scip_protobuf_replaces_ast_edge() {
        let (dir, mut store) = indexed_workspace("proto_scip");
        let sym = "rust-analyzer cargo probe 0.1.0 b/beta().";
        let doc_b = encode_document("src/b.rs", &[encode_occurrence(0, sym, 0x1)]);
        let doc_a = encode_document(
            "src/a.rs",
            &[
                encode_occurrence(1, sym, 0x0),
                encode_occurrence(1, "local 1", 0x0),
            ],
        );
        let mut index_pb = Vec::new();
        encode_bytes_field(2, &doc_b, &mut index_pb);
        encode_bytes_field(2, &doc_a, &mut index_pb);

        let scip_path = dir.join("index.scip");
        std::fs::write(&scip_path, &index_pb).unwrap();

        let report = import_scip(&mut store, &scip_path).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped, 0);

        let after = edge_rows(&store);
        assert!(
            !after.iter().any(|(_, src, _, _)| src == "ast"),
            "got {:?}",
            after
        );
        let scip = after.iter().find(|(_, src, _, _)| src == "scip").unwrap();
        assert_eq!(scip.0, 1.0);
        assert!(scip.2.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// scip-go >= 0.2 puts positions in the typed `single_line_range` (field 8) instead of
    /// the deprecated `repeated int32` range, and the typed form wins when both exist.
    /// Before this was decoded, every scip-go edge came out with `start_line: 0` because
    /// field 8 was silently skipped.
    #[test]
    fn test_typed_single_line_range_wins_over_the_deprecated_range() {
        let sym = "rust-analyzer cargo probe 0.1.0 b/beta().";
        let doc_b = encode_document(
            "src/b.rs",
            &[encode_typed_occurrence(
                8,
                &encode_single_line_range(0, 0, 4),
                sym,
                0x1,
            )],
        );
        // Deprecated range claims line 99, typed range claims line 6 -> edge at 7.
        let mut occ = encode_occurrence(99, sym, 0x0);
        let typed = encode_single_line_range(6, 4, 9);
        encode_bytes_field(8, &typed, &mut occ);
        let doc_a = encode_document("src/a.rs", &[occ]);

        let mut index_pb = Vec::new();
        encode_bytes_field(2, &doc_b, &mut index_pb);
        encode_bytes_field(2, &doc_a, &mut index_pb);

        let edges = decode_scip_protobuf_edges(&index_pb).unwrap();
        assert_eq!(edges.len(), 1, "got {:?}", edges);
        assert_eq!(edges[0].src_path, "src/a.rs");
        assert_eq!(edges[0].src_line, 7);
        assert_eq!(edges[0].dst_path, "src/b.rs");
    }

    /// The multi-line variant of the typed range keeps its start line in the same
    /// sub-message field; the edge must anchor there, not at line 1.
    #[test]
    fn test_typed_multi_line_range_uses_its_start_line() {
        let sym = "rust-analyzer cargo probe 0.1.0 b/beta().";
        let doc_b = encode_document(
            "src/b.rs",
            &[encode_typed_occurrence(
                9,
                &encode_multi_line_range(0, 0, 3, 1),
                sym,
                0x1,
            )],
        );
        let doc_a = encode_document(
            "src/a.rs",
            &[encode_typed_occurrence(
                9,
                &encode_multi_line_range(5, 2, 6, 8),
                sym,
                0x8, // ReadAccess in scip >= 0.10: a plain reference, not a definition
            )],
        );

        let mut index_pb = Vec::new();
        encode_bytes_field(2, &doc_b, &mut index_pb);
        encode_bytes_field(2, &doc_a, &mut index_pb);

        let edges = decode_scip_protobuf_edges(&index_pb).unwrap();
        assert_eq!(edges.len(), 1, "got {:?}", edges);
        assert_eq!(edges[0].src_line, 6);
    }

    /// scip.proto allows occurrences with no range at all. Pinning them to line 1
    /// fabricated call sites out of position-less entries.
    #[test]
    fn test_a_rangeless_occurrence_is_dropped_not_pinned_to_line_1() {
        let sym = "rust-analyzer cargo probe 0.1.0 b/beta().";
        let doc_b = encode_document("src/b.rs", &[encode_occurrence(0, sym, 0x1)]);
        let mut bare = Vec::new();
        encode_bytes_field(2, sym.as_bytes(), &mut bare);
        encode_varint(3 << 3, &mut bare);
        encode_varint(0x8, &mut bare);
        let doc_a = encode_document("src/a.rs", &[bare]);

        let mut index_pb = Vec::new();
        encode_bytes_field(2, &doc_b, &mut index_pb);
        encode_bytes_field(2, &doc_a, &mut index_pb);

        let edges = decode_scip_protobuf_edges(&index_pb).unwrap();
        assert!(edges.is_empty(), "got {:?}", edges);
    }

    /// Nine continuation bytes then a terminator decode to `u64::MAX`, so the field claims to
    /// be larger than the address space. `*pos + len` wrapped to a small number, passed the
    /// bounds check, and panicked on the slice -- a crash instead of an error message.
    #[test]
    fn test_a_length_field_larger_than_the_buffer_is_an_error_not_a_panic() {
        let mut buf = vec![0xFFu8; 9];
        buf.push(0x7F);
        let mut pos = 0usize;
        let err = read_bytes(&buf, &mut pos).unwrap_err().to_string();
        assert!(err.contains("SCIP protobuf"), "got {err}");
    }

    /// The plain truncated case must keep working after the checked_add.
    #[test]
    fn test_a_truncated_field_is_reported() {
        // Length 100, but only three bytes follow.
        let buf = vec![100u8, 1, 2, 3];
        let mut pos = 0usize;
        let err = read_bytes(&buf, &mut pos).unwrap_err().to_string();
        assert!(err.contains("Truncated"), "got {err}");
    }

    /// PRD §13 V7: adversarial malformed/truncated protobuf payloads must return
    /// clean errors or empty edges without panicking or looping.
    #[test]
    fn test_malformed_and_truncated_scip_protobuf_never_panics() {
        // Empty payload is a valid empty Index.
        assert!(decode_scip_protobuf_edges(&[]).unwrap().is_empty());

        // Unsupported wire types (3, 4, 6, 7).
        for wire in [3u8, 4, 6, 7] {
            let err = decode_scip_protobuf_edges(&[(1 << 3) | wire])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Unsupported protobuf wire type"),
                "wire {wire}: {err}"
            );
        }

        // Truncated 64-bit (wire 1) and 32-bit (wire 5) fixed fields.
        assert!(decode_scip_protobuf_edges(&[(1 << 3) | 1, 0, 1, 2]).is_err());
        assert!(decode_scip_protobuf_edges(&[(1 << 3) | 5, 0, 1]).is_err());

        // Overlong varint (> 64 bits).
        assert!(decode_scip_protobuf_edges(&[0x80; 11]).is_err());

        // Truncated nested Document (field 2, wire 2, length 10, only 2 bytes).
        assert!(decode_scip_protobuf_edges(&[(2 << 3) | 2, 10, 0x0a, 0x01]).is_err());

        // Non-UTF-8 bytes inside Document.relative_path degrade cleanly via lossy UTF-8.
        let mut doc = Vec::new();
        encode_bytes_field(1, &[0xFF, 0xFE, b'a'], &mut doc);
        let mut index_pb = Vec::new();
        encode_bytes_field(2, &doc, &mut index_pb);
        assert!(decode_scip_protobuf_edges(&index_pb).unwrap().is_empty());
    }

    /// A mistyped `--file` pointing at a block device or a huge artifact must be
    /// refused by its metadata before a single byte is read, not slurped until the
    /// process dies. The sparse file keeps this test instant while reporting a
    /// multi-gigabyte length.
    #[test]
    fn test_an_oversized_dump_is_refused_before_it_is_read() {
        let (dir, mut store) = indexed_workspace("oversized");
        let big = dir.join("huge.scip");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(2 * 1024 * 1024 * 1024).unwrap();
        drop(f);

        let err = import_scip(&mut store, &big).expect_err("a 2 GiB dump must be refused");
        assert!(
            err.to_string().contains("refuses dumps over 512 MiB"),
            "got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_negative_unpacked_start_line_does_not_adopt_start_col() {
        // field 1, wire 0: -1 (10-byte varint), followed by field 1, wire 0: 7 (start_col)
        let mut buf = vec![0x08];
        buf.extend_from_slice(&[0xff; 9]);
        buf.push(0x01);
        buf.push(0x08);
        buf.push(0x07);
        let occ = parse_occurrence(&buf).expect("valid occurrence");
        assert_eq!(occ.start_line, None);

        // 10th byte > 1 overflows u64
        let mut overflow = vec![0x80; 9];
        overflow.push(0x02);
        let mut pos = 0;
        assert!(read_varint(&overflow, &mut pos).is_err());
    }
}
