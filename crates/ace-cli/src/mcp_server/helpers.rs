use ace_engine::storage::sqlite::SqliteStore;
use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Argument names the caller actually supplied, for actionable error messages.
pub(super) fn arg_keys(args: &Value) -> String {
    match args.as_object() {
        Some(map) if !map.is_empty() => map.keys().cloned().collect::<Vec<_>>().join(", "),
        _ => "none".to_string(),
    }
}

fn is_blank(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// Validate the arguments a tool cannot work without.
///
/// The JSON schema's `required` list is documentation only -- nothing enforces it. A caller
/// that misspells `symbol` as `symbol_name` used to get an empty, successful-looking result,
/// which reads as "this symbol has no references". Return a real error instead.
pub(super) fn missing_required(name: &str, args: &Value) -> Option<&'static str> {
    let required: &[&str] = match name {
        "ace_codebase_search" => &["query"],
        "ace_find_references" => &["symbol"],
        "ace_related_files" => &["paths"],
        _ => &[],
    };
    if let Some(key) = required.iter().copied().find(|k| is_blank(args.get(*k))) {
        return Some(key);
    }
    // `ace_symbol_outline` accepts either a path or explicit symbol ids, not neither.
    if name == "ace_symbol_outline"
        && is_blank(args.get("path"))
        && is_blank(args.get("symbol_ids"))
    {
        return Some("path or symbol_ids");
    }
    None
}

/// The JSON schema's `"type"` is documentation only, just like `required`. A numeric
/// `query` used to survive `missing_required` and become an empty string at `as_str()`, so
/// the caller received a successful empty search instead of a rejected request.
pub(super) fn validate_arg_types(name: &str, args: &Value) -> Option<String> {
    let obj = match args.as_object() {
        Some(o) => o,
        None => return Some("[ERR_ARG_TYPE] arguments must be a JSON object".to_string()),
    };
    let wrong = |key: &str, expected: &str| {
        Some(format!(
            "[ERR_ARG_TYPE] `{key}` must be {expected}; got {}",
            obj.get(key)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into())
        ))
    };
    let string = |key: &str| match obj.get(key) {
        None | Some(Value::String(_)) => None,
        Some(_) => wrong(key, "a string"),
    };
    let integer = |key: &str| match obj.get(key) {
        None => None,
        Some(Value::Number(n)) if n.as_u64().is_some() => None,
        Some(_) => wrong(key, "a non-negative integer"),
    };
    let boolean = |key: &str| match obj.get(key) {
        None | Some(Value::Bool(_)) => None,
        Some(_) => wrong(key, "a boolean"),
    };
    let string_array = |key: &str| match obj.get(key) {
        None => None,
        Some(Value::Array(a)) if a.iter().all(|v| v.is_string()) => None,
        Some(_) => wrong(key, "an array of strings"),
    };
    let integer_array = |key: &str| match obj.get(key) {
        None => None,
        Some(Value::Array(a)) if a.iter().all(|v| v.as_i64().is_some()) => None,
        Some(_) => wrong(key, "an array of integers"),
    };

    match name {
        "ace_codebase_search" => {
            for check in [
                string("query"),
                string("mode"),
                string("detail"),
                string("path_prefix"),
                integer("max_tokens"),
            ] {
                if check.is_some() {
                    return check;
                }
            }
        }
        "ace_symbol_outline" => {
            for check in [
                string("path"),
                integer_array("symbol_ids"),
                integer("max_depth"),
            ] {
                if check.is_some() {
                    return check;
                }
            }
        }
        "ace_find_references" => {
            for check in [
                string("symbol"),
                string("file_hint"),
                string("direction"),
                integer("depth"),
                boolean("include_history"),
            ] {
                if check.is_some() {
                    return check;
                }
            }
        }
        "ace_related_files" => {
            for check in [
                string_array("paths"),
                integer("limit"),
                boolean("include_repo_map"),
                boolean("include_history"),
            ] {
                if check.is_some() {
                    return check;
                }
            }
        }
        "ace_workspace_status" => {
            if let Some(e) = string("action") {
                return Some(e);
            }
        }
        _ => {}
    }
    None
}

/// Prepended to symbol bodies that could not be read from disk and came from the index cache.
pub(super) const STALE_FALLBACK: &str =
    "[STALE FALLBACK] the file changed since indexing; this text comes from the cached index\n";

/// Read one symbol's source straight from disk by byte offset (the O(1) path in PRD §7.4).
///
/// Returns `(body, is_stale)`. `is_stale` is true when the on-disk bytes no longer agree with
/// the offsets recorded at index time, in which case the cached chunk text is returned
/// instead of a silently truncated or misaligned slice.
pub(super) fn read_symbol_body(
    store: &SqliteStore,
    workspace_root: &std::path::Path,
    sym: &ace_core::model::SymbolRecord,
) -> ace_core::error::AceResult<(String, bool)> {
    if let Some(text) = read_symbol_slice(workspace_root, sym)? {
        return Ok((text, false));
    }
    let chunks = store.get_chunks_for_file_range(sym.file_id, sym.start_line, sym.end_line)?;
    if chunks.is_empty() {
        return Ok((
            "<unavailable: the file changed and no cached chunk covers this symbol>".to_string(),
            true,
        ));
    }
    let mut body = String::new();
    for c in chunks {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(c.content.trim_end_matches('\n'));
    }
    Ok((body, true))
}

/// `Ok(None)` means "offsets no longer valid" -- callers fall back to the cache.
pub(super) fn read_symbol_slice(
    workspace_root: &std::path::Path,
    sym: &ace_core::model::SymbolRecord,
) -> ace_core::error::AceResult<Option<String>> {
    let full = workspace_root.join(&sym.rel_path);
    // Sandbox: a symlinked path inside the repo must not escape the workspace root.
    let (canon, root_canon) = match (full.canonicalize(), workspace_root.canonicalize()) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return Ok(None),
    };
    if !canon.starts_with(&root_canon) {
        return Err(ace_core::error::AceError::PathTraversal(
            sym.rel_path.clone(),
        ));
    }
    // Seek straight to the slice instead of reading the whole file: a 400-byte symbol body
    // in a 50 MB vendored file must stay a 400-byte read. The file length alone rejects
    // stale offsets, and a concurrent truncation between the check and the read surfaces as
    // an `UnexpectedEof` that maps to the same "offsets no longer valid" answer.
    let mut file = match std::fs::File::open(&canon) {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return Ok(None),
    };
    if sym.start_byte > sym.end_byte || (len as usize) < sym.end_byte {
        return Ok(None);
    }
    let mut bytes = vec![0u8; sym.end_byte - sym.start_byte];
    use std::io::{Read, Seek, SeekFrom};
    if file.seek(SeekFrom::Start(sym.start_byte as u64)).is_err() {
        return Ok(None);
    }
    if file.read_exact(&mut bytes).is_err() {
        return Ok(None);
    }
    // Invalid UTF-8 at either boundary means the slice no longer lines up with the file.
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    // Line-count consistency: the slice should span exactly the recorded line range. One line
    // of slack absorbs a trailing newline that the node does not include.
    let expected = sym.end_line.saturating_sub(sym.start_line) as usize;
    if text.matches('\n').count().abs_diff(expected) > 1 {
        return Ok(None);
    }
    // The UTF-8 and line-count checks both pass when an edit shifts content by a whole line:
    // the slice still decodes and still spans the same number of lines, it just starts one
    // line early. Requiring the first line to mention the symbol itself catches that.
    // `module` symbols are named after the file, not after anything inside it.
    if sym.kind != "module" {
        let first_line = text.lines().next().unwrap_or("");
        if !first_line.contains(sym.name.as_str()) {
            return Ok(None);
        }
    }
    Ok(Some(text.to_string()))
}

/// `index_building` is set by `local-ace index` for the duration of the run. A stale flag
/// (crashed run) must not lock the server out forever, hence the TTL.
pub(crate) const INDEX_BUILDING_KEY: &str = "index_building";
const INDEX_BUILDING_TTL_SECS: i64 = 900;

pub(super) fn index_building_age_secs(
    store: &SqliteStore,
) -> ace_core::error::AceResult<Option<i64>> {
    // `get_meta` used to be flattened with `.ok().flatten()?`, so a broken `meta_state` read
    // looked exactly like "no build in progress" and the tool went on to serve results.
    let Some(raw) = store.get_meta(INDEX_BUILDING_KEY)? else {
        return Ok(None);
    };
    let started: i64 = raw.trim().parse().map_err(|_| {
        ace_core::error::AceError::Storage(format!(
            "invalid `{}` value {:?} in meta_state; run `local-ace index --force` to rebuild.",
            INDEX_BUILDING_KEY, raw
        ))
    })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age = now - started;
    Ok((0..=INDEX_BUILDING_TTL_SECS).contains(&age).then_some(age))
}

/// One row of `symbol_outline`, reduced to what the renderer needs.
pub(super) struct OutlineNode {
    pub(super) id: i64,
    pub(super) parent: Option<i64>,
    pub(super) kind: String,
    pub(super) signature: String,
    pub(super) start_line: u32,
    pub(super) end_line: u32,
}

/// Render symbols as a nested list, stopping below `max_depth` (0 = top level only).
///
/// `parent_symbol_id` is populated by containment during indexing, so methods appear under
/// their type instead of in a flat list. A node whose parent is outside `nodes` (filtered out
/// by a path prefix) is treated as a root rather than dropped.
pub(super) fn render_outline(nodes: &[OutlineNode], max_depth: usize) -> Vec<String> {
    let index_by_id: HashMap<i64, usize> =
        nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        // A parent that is not in the result set (filtered out by a path prefix) makes this
        // node a root rather than an orphan to drop.
        match n
            .parent
            .and_then(|p| index_by_id.get(&p).copied())
            .filter(|p| *p != i)
        {
            Some(parent) => children.entry(parent).or_default().push(i),
            None => roots.push(i),
        }
    }

    // Reachability is computed without the depth limit: otherwise a node pruned by max_depth
    // looks identical to one trapped in a parent cycle, and the cycle fallback below would
    // flatten the whole tree.
    let mut reachable = vec![false; nodes.len()];
    let mut stack: Vec<usize> = roots.clone();
    while let Some(i) = stack.pop() {
        if reachable[i] {
            continue;
        }
        reachable[i] = true;
        if let Some(kids) = children.get(&i) {
            stack.extend(kids.iter().copied());
        }
    }

    let mut lines = Vec::new();
    let mut visited = HashSet::new();
    for &r in &roots {
        emit_outline(nodes, &children, r, 0, max_depth, &mut visited, &mut lines);
    }
    // Only nodes unreachable from any root sit in a parent cycle; emit them flat so they are
    // not silently lost.
    for (i, n) in nodes.iter().enumerate() {
        if !reachable[i] {
            lines.push(format_outline_line(n, 0));
        }
    }
    lines
}

/// The kind label is redundant when the signature already opens with the declaration keyword
/// (`function fn foo()`, `impl impl Foo`), so suppress it there.
fn outline_kind_prefix<'a>(kind: &'a str, signature: &str) -> &'a str {
    let mut words = signature.split_whitespace();
    let mut first = words.next().unwrap_or("");
    while matches!(
        first,
        "pub" | "export" | "public" | "async" | "unsafe" | "default" | "static" | "declare"
    ) {
        match words.next() {
            Some(w) => first = w,
            None => return kind,
        }
    }
    let implied = match first {
        "fn" | "function" | "def" | "func" => matches!(kind, "function" | "method"),
        "mod" => kind == "module",
        "impl" => kind == "impl",
        "struct" => kind == "struct",
        "enum" => kind == "enum",
        "trait" => kind == "trait",
        "class" => kind == "class",
        "interface" => kind == "interface",
        "type" => kind == "type",
        "const" => kind == "const",
        _ => false,
    };
    if implied {
        ""
    } else {
        kind
    }
}

fn format_outline_line(n: &OutlineNode, depth: usize) -> String {
    let label = outline_kind_prefix(&n.kind, &n.signature);
    let head = if label.is_empty() {
        n.signature.clone()
    } else {
        format!("{} {}", label, n.signature)
    };
    format!(
        "{}- [id:{}] {} (L{}-{})",
        "  ".repeat(depth),
        n.id,
        head,
        n.start_line,
        n.end_line
    )
}

fn emit_outline(
    nodes: &[OutlineNode],
    children: &HashMap<usize, Vec<usize>>,
    idx: usize,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<usize>,
    lines: &mut Vec<String>,
) {
    if !visited.insert(idx) {
        return;
    }
    lines.push(format_outline_line(&nodes[idx], depth));
    if depth >= max_depth {
        return;
    }
    if let Some(kids) = children.get(&idx) {
        for &kid in kids {
            emit_outline(nodes, children, kid, depth + 1, max_depth, visited, lines);
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
struct CallerEdgeKey {
    src_file: String,
    call_line: u32,
    dst_file: Option<String>,
    dst_symbol: String,
    edge_kind: String,
    source: String,
    src_symbol: Option<String>,
}

/// Direct callers of `symbol`, walking up to `depth` levels.
///
/// `file_hint` only pins down the starting definition; each further hop is scoped to the file
/// that the calling symbol actually lives in, so the traversal cannot wander into an
/// unrelated same-named definition.
pub(super) fn collect_callers(
    store: &SqliteStore,
    symbol: &str,
    file_hint: Option<&str>,
    depth: usize,
) -> Result<(Vec<(usize, ace_core::model::EdgeRecord)>, bool)> {
    let mut out: Vec<(usize, ace_core::model::EdgeRecord)> = Vec::new();
    // Keyed on the callee too, not just the call site: two different calls written on one line
    // (`a(); b();`) share a `call_line`, and the old key silently dropped the second one.
    let mut seen: HashSet<CallerEdgeKey> = HashSet::new();
    let mut visited_nodes: HashSet<(String, Option<String>)> = HashSet::new();
    let mut truncated = false;
    let initial = (symbol.to_string(), file_hint.map(str::to_string));
    visited_nodes.insert(initial.clone());
    let mut frontier: Vec<(String, Option<String>)> = vec![initial];

    for level in 1..=depth {
        let mut next: Vec<(String, Option<String>)> = Vec::new();
        for (name, hint) in frontier {
            let callers = store.find_callers(&name, hint.as_deref())?;
            if callers.len() >= ace_engine::storage::sqlite::NEIGHBOUR_QUERY_LIMIT {
                truncated = true;
            }
            for edge in callers {
                let key = CallerEdgeKey {
                    src_file: edge.src_file_path.clone(),
                    call_line: edge.call_line,
                    dst_file: edge.dst_file_path.clone(),
                    dst_symbol: edge.dst_symbol_name.clone(),
                    edge_kind: edge.edge_kind.clone(),
                    source: edge.source.clone(),
                    src_symbol: edge.src_symbol_name.clone(),
                };
                if !seen.insert(key) {
                    continue;
                }
                // Only a resolved caller is evidence that *its* callers are relevant. An
                // unresolved name match is a guess, and pushing it onto the frontier turned
                // one guessed call site into a whole two-hop subtree of unrelated symbols
                // presented at the same confidence as a real chain.
                if edge.confidence > 0.0 {
                    if let Some(caller) = edge.src_symbol_name.clone() {
                        let node = (caller, Some(edge.src_file_path.clone()));
                        if visited_nodes.insert(node.clone()) {
                            next.push(node);
                        }
                    }
                }
                out.push((level, edge));
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok((out, truncated))
}
