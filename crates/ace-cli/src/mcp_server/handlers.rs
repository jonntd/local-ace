use super::helpers::{
    arg_keys, collect_callers, index_building_age_secs, missing_required, read_symbol_body,
    render_outline, validate_arg_types, OutlineNode, STALE_FALLBACK,
};
use super::session::{RelatedGraphCache, SearchKey, WorkspaceSession};
use ace_core::compression::estimate_tokens;
use ace_engine::graph::pagerank::personalized_pagerank;
use ace_engine::retrieval::packer::{format_full, format_peek};
use ace_engine::retrieval::pipeline::{search_codebase_with_sym_store, SearchOptions};
use ace_engine::storage::ann_tier_b::VectorIndex;
use serde_json::{json, Value};
use std::time::Duration;

/// First 7 characters of a commit hash, cut on a UTF-8 boundary.
///
/// Git hashes are ASCII, but the column is plain TEXT; a corrupted row with a multi-byte
/// prefix used to make `&hash[..7]` land inside a character and panic the stdio server.
fn short_commit_hash(hash: &str) -> &str {
    let mut end = hash.len().min(7);
    while end > 0 && !hash.is_char_boundary(end) {
        end -= 1;
    }
    &hash[..end]
}

/// `@note` lines are prepended *after* the packer has spent its budget, so the packer
/// cannot see them. Charge them up front instead of letting a reply advertised as
/// `~N tok` land above N whenever a caller passes an unknown enum value.
fn budget_after_notes(max_tokens: usize, notes: &str) -> usize {
    max_tokens.saturating_sub(estimate_tokens(notes))
}

/// Build the full note prefix a search reply carries, including the provider-failure note.
/// Charging only `mode_note` left the failure note outside `max_tokens`, so a failing
/// embedder pushed the reply past the budget the caller asked for.
fn search_note_prefix(mode_note: &str, embed_failure: Option<&str>) -> String {
    let mut notes = String::new();
    if let Some(err) = embed_failure {
        notes.push_str(&format!(
            "@note: semantic channel skipped (query embedding failed: {err}); \
             results are lexical + symbol graph only\n"
        ));
    }
    notes.push_str(mode_note);
    notes
}

impl WorkspaceSession {
    pub(super) fn dispatch_tool(
        &mut self,
        name: &str,
        args: &Value,
        rt: &tokio::runtime::Runtime,
    ) -> (String, bool) {
        // PRD 4.14: a background Tier B rebuild that finished between calls swaps in here,
        // before any tool can read the stale degraded index.
        self.poll_tier_b_rebuild();
        let workspace_root = &self.workspace_root;
        let store_guard = self.read_pool.get();
        let store = &*store_guard;
        let cfg = &self.cfg;
        let dirty = &self.dirty;
        let embed_client = self.embed_client.as_ref();
        let startup_error = self.startup_error.as_deref();
        // Startup reconciliation failed and there is nothing indexed: the search-family tools
        // would return empty results that read as "no matches". Report the real cause instead.
        // `ace_workspace_status` stays available -- it is the tool used to diagnose this.
        if let Some(err) = startup_error {
            if name != "ace_workspace_status" {
                match store.is_empty() {
                    Ok(true) => {
                        return (
                            format!(
                                "{}\n\nThe workspace index is empty, so no results can be returned. \
                     Run `local-ace index` and retry.",
                                err
                            ),
                            true,
                        );
                    }
                    Ok(false) => {}
                    Err(e) => return (e.to_string(), true),
                }
            }
        }
        if let Some(key) = missing_required(name, args) {
            return (
                format!(
                    "[ERR_MISSING_ARG] `{}` requires `{}`. Supplied arguments: [{}]. \
                     See tools/list for the expected schema.",
                    name,
                    key,
                    arg_keys(args)
                ),
                true,
            );
        }
        if let Some(err) = validate_arg_types(name, args) {
            return (err, true);
        }
        // A search against an index that is still being built (or was never built) returns an
        // empty result set that reads as "nothing matched". Report the real state instead;
        // `ace_workspace_status` stays available because it is how the caller diagnoses this.
        if name != "ace_workspace_status" {
            match index_building_age_secs(store) {
                Ok(Some(age)) => {
                    return (
                        format!(
                            "[ERR_INDEX_BUILDING] Initial index is still building (started {}s ago); \
                     retry shortly or use mode=\"lexical\".",
                            age
                        ),
                        true,
                    );
                }
                Ok(None) => {}
                Err(e) => return (e.to_string(), true),
            }
            // `is_empty` returns Err for a broken or locked index; `.unwrap_or(false)` used to
            // swallow that and let the tool run against a database it could not read.
            match store.is_empty() {
                Ok(true) => {
                    return (
                        "[ERR_INDEX_BUILDING] The index holds 0 chunks: it was never built, or the \
                 last build produced nothing. Run `local-ace index --root <dir>` first."
                            .to_string(),
                        true,
                    );
                }
                Ok(false) => {}
                Err(e) => return (e.to_string(), true),
            }
        }
        match name {
            "ace_codebase_search" => {
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let requested_mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("hybrid");
                // The pipeline treats anything that is not `regex` or `lexical` as hybrid. Echoing
                // the caller's string back (`@mode: semantic`) claimed a mode that does not exist
                // while the search actually ran hybrid, so normalise here and say so.
                let (mode, mode_note) = match requested_mode {
                    "hybrid" | "lexical" | "vector" | "regex" => (requested_mode, String::new()),
                    other => (
                        "hybrid",
                        format!(
                        "@note: unknown mode {:?} ignored; valid: hybrid|lexical|vector|regex\n",
                        other
                    ),
                    ),
                };
                // `vector` mode runs *only* the semantic channel, so with no vectors loaded it
                // returns nothing -- and an empty reply is indistinguishable from "the query
                // matched nothing". Say which one it is: the index may simply never have been
                // built with an embedding provider, which is the default configuration.
                let mode_note = if mode == "vector"
                    && self
                        .vec_index
                        .as_ref()
                        .map(|v| v.is_empty())
                        .unwrap_or(true)
                {
                    if let Some(reason) = &self.degraded_reason {
                        format!(
                            "{}@note: mode=vector unavailable ({}); use mode=hybrid or mode=lexical\n",
                            mode_note, reason
                        )
                    } else {
                        format!(
                            "{}@note: mode=vector found no vectors in this index; run `local-ace \
                             index` with an embedding provider configured, or use mode=hybrid\n",
                            mode_note
                        )
                    }
                } else {
                    mode_note
                };
                let requested_detail = args
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("peek");
                let (detail, detail_note) = match requested_detail {
                    "peek" | "full" => (requested_detail, String::new()),
                    other => (
                        "peek",
                        format!(
                            "@note: unknown detail {:?} ignored; valid: peek|full\n",
                            other
                        ),
                    ),
                };
                let mode_note = format!("{}{}", mode_note, detail_note);
                let path_prefix = args.get("path_prefix").and_then(|v| v.as_str());
                // Same reasoning as the outline path below: `..` is never a repo-relative prefix,
                // and a LIKE filter on `rel_path` would answer "0 hits" as if the search had run.
                if let Some(prefix) = path_prefix {
                    if ace_core::config::has_parent_dir_component(prefix) {
                        return (format!("[ERR_PATH_TRAVERSAL] {}", prefix), true);
                    }
                }
                let max_tokens = args
                    .get("max_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .unwrap_or(if detail == "full" {
                        cfg.retrieval.default_full_tokens
                    } else {
                        cfg.retrieval.default_peek_tokens
                    });

                // Everything that shapes the reply is part of the key. `dirty` is excluded on
                // purpose: a stale banner is time-dependent, so a reply that carries one must
                // never be replayed later.
                //
                // The key uses `requested_mode` and `requested_detail`, not the normalised
                // values. An unknown mode falls back to hybrid and an unknown detail to peek,
                // and each reply carries a `@note:` saying so; keying on the normalised value
                // would file that note under the fallback slot and replay it for callers who
                // asked for hybrid or peek outright.
                let cache_key = SearchKey {
                    query: query.to_string(),
                    mode: requested_mode.to_string(),
                    path_prefix: path_prefix.map(|p| p.to_string()),
                    detail: requested_detail.to_string(),
                    max_tokens,
                };
                let cacheable = dirty.is_empty();
                if cacheable {
                    if let Some(hit) = self.search_cache.get(self.synced_revision, &cache_key) {
                        return (hit, false);
                    }
                }

                // PRD §7.17: check out a spare read-only connection non-blockingly
                // so `lex` (FTS5) and `sym` (symbol index) run concurrently.
                let sym_guard = if mode != "regex" && mode != "vector" {
                    self.read_pool.try_get()
                } else {
                    None
                };
                // A provider that is configured but failing (endpoint down, network cut)
                // used to vanish into `.ok()`: the semantic channel contributed nothing
                // and the caller received a perfectly normal lexical reply with no hint
                // that half the channels had been skipped. Record the first failure and
                // surface it after the search. A missing provider stays silent -- the
                // semantic channel being absent is the default configuration.
                let mut embed_failure: Option<String> = None;
                match search_codebase_with_sym_store(
                    store,
                    sym_guard,
                    self.vec_index.as_ref(),
                    query,
                    mode,
                    path_prefix,
                    cfg.retrieval.rrf_k,
                    cfg.retrieval.default_top_k,
                    SearchOptions {
                        max_semantic_weight: cfg.retrieval.max_semantic_weight,
                        ..SearchOptions::from_flags(
                            cfg.retrieval.enable_rerank,
                            cfg.retrieval.enable_query_decomposition,
                        )
                    },
                    |q| {
                        // The LRU now lives inside the client, so the bench and every other
                        // query-side caller share the same cache instead of each keeping a
                        // private copy that only this tool benefits from.
                        let client = embed_client?;
                        match rt.block_on(client.embed_query_cached(q)) {
                            Ok(v) => Some(v),
                            Err(e) => {
                                embed_failure.get_or_insert(e.to_string());
                                None
                            }
                        }
                    },
                ) {
                    Ok(hits) => {
                        let hit_paths: Vec<String> =
                            hits.iter().map(|h| h.rel_path.clone()).collect();
                        let banner = dirty.staleness_banner(
                            &hit_paths,
                            Duration::from_secs(cfg.sync.stale_banner_grace_secs),
                        );
                        let note_prefix = search_note_prefix(&mode_note, embed_failure.as_deref());
                        let body_budget = budget_after_notes(max_tokens, &note_prefix);
                        let mut formatted = if detail == "full" {
                            format_full(
                                &hits,
                                mode,
                                body_budget,
                                cfg.retrieval.max_chunks_per_file,
                                cfg.retrieval.enable_path_compression,
                                banner.as_deref(),
                            )
                        } else {
                            format_peek(
                                &hits,
                                mode,
                                body_budget,
                                cfg.retrieval.enable_path_compression,
                                banner.as_deref(),
                            )
                        };
                        if !note_prefix.is_empty() {
                            formatted = format!("{}{}", note_prefix, formatted);
                        }
                        // `dirty` can change while the search runs. The banner only mentions
                        // paths that happened to appear in this reply, so `banner.is_none()`
                        // alone is not proof that the index was clean for the whole call.
                        // A provider failure is likewise not part of the answer: it is a
                        // transient condition, and freezing it into the cache slot would
                        // keep reporting it after the endpoint recovered.
                        if cacheable
                            && banner.is_none()
                            && dirty.is_empty()
                            && embed_failure.is_none()
                        {
                            self.search_cache.insert(
                                self.synced_revision,
                                cache_key,
                                formatted.clone(),
                            );
                        }
                        (formatted, false)
                    }
                    Err(e) => (e.to_string(), true),
                }
            }
            "ace_symbol_outline" => {
                if let Some(ids) = args
                    .get("symbol_ids")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty())
                {
                    let mut out = String::new();
                    let mut found = 0usize;
                    // One statement for the whole batch instead of one per id: a caller asking
                    // for twenty symbol bodies paid twenty round trips before this.
                    let requested: Vec<i64> = ids.iter().filter_map(|v| v.as_i64()).collect();
                    // `symbol_ids: ["12"]` -- an array of strings -- is a common caller mistake.
                    // It used to reach the loop with `requested` empty, resolve nothing, and
                    // return `("", true)`: `isError` set with an empty body, so the caller was
                    // told something failed and not what. An empty array behaved the same way
                    // except that `isError` came back false.
                    if requested.is_empty() {
                        return (
                            format!(
                            "[ERR_SYMBOL_IDS] symbol_ids must be a non-empty array of integers; \
                             got {} entr{}. Use the `[id:N]` value printed by ace_codebase_search.",
                            ids.len(),
                            if ids.len() == 1 { "y" } else { "ies" }
                        ),
                            true,
                        );
                    }
                    let symbols = match store.get_symbols_by_ids(&requested) {
                        Ok(m) => m,
                        Err(e) => return (e.to_string(), true),
                    };
                    // Emit in the order the caller asked, so the reply lines up with its ids.
                    for id in &requested {
                        match symbols.get(id) {
                            Some(sym) => {
                                let (body, stale) =
                                    match read_symbol_body(store, workspace_root, sym) {
                                        Ok(v) => v,
                                        Err(e) => return (e.to_string(), true),
                                    };
                                found += 1;
                                out.push_str(&format!(
                                    "=== [id:{}] {}:{}-{} {} ===\n{}{}\n",
                                    sym.id,
                                    sym.rel_path,
                                    sym.start_line,
                                    sym.end_line,
                                    sym.signature,
                                    if stale { STALE_FALLBACK } else { "" },
                                    body
                                ));
                            }
                            // Collected rather than returned: a batch of ids where some
                            // resolve should still deliver the bodies it found. Whether the
                            // call counts as failed is decided below.
                            None => out.push_str(&format!("[ERR_SYMBOL_NOT_FOUND] id:{}\n", id)),
                        }
                    }
                    // `isError` was always false here, so a call that resolved nothing at all came
                    // back as a success whose text happened to start with an error code.
                    (out, !ids.is_empty() && found == 0)
                } else {
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    // The outline path is only a key into `files.rel_path`, so nothing is read off
                    // disk -- but a path containing `..` is never a legitimate repo-relative path,
                    // and answering "0 symbols" hides a malformed request instead of reporting it.
                    if ace_core::config::has_parent_dir_component(path) {
                        return (format!("[ERR_PATH_TRAVERSAL] {}", path), true);
                    }
                    let max_depth = args
                        .get("max_depth")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(2)
                        .min(16) as usize;
                    match store.get_symbols_by_path(path) {
                        Ok(syms) => {
                            let nodes: Vec<OutlineNode> = syms
                                .iter()
                                .map(|s| OutlineNode {
                                    id: s.id,
                                    parent: s.parent_symbol_id,
                                    kind: s.kind.clone(),
                                    signature: s.signature.clone(),
                                    start_line: s.start_line,
                                    end_line: s.end_line,
                                })
                                .collect();
                            let mut out = format!(
                                "@outline: {} ({} symbols, max_depth={})\n",
                                path,
                                nodes.len(),
                                max_depth
                            );
                            if nodes.is_empty() {
                                out.push_str("(no symbols matched; check the path or run `local-ace index`)\n");
                            }
                            for line in render_outline(&nodes, max_depth) {
                                out.push_str(&line);
                                out.push('\n');
                            }
                            (out, false)
                        }
                        Err(e) => (e.to_string(), true),
                    }
                }
            }
            "ace_find_references" => {
                let symbol = args.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
                let requested_direction = args
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("callers");
                let (direction, direction_note) = match requested_direction {
                    "callers" | "callees" | "both" => (requested_direction, String::new()),
                    other => (
                        "callers",
                        format!(
                            "@note: unknown direction {:?} ignored; valid: callers|callees|both\n",
                            other
                        ),
                    ),
                };
                let include_history = args
                    .get("include_history")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let file_hint = args
                    .get("file_hint")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                let depth = args
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .clamp(1, 5) as usize;

                let mut out = format!(
                    "{}@target: {} (direction={}",
                    direction_note, symbol, direction
                );
                if let Some(hint) = file_hint {
                    out.push_str(&format!(", file_hint={}", hint));
                }
                out.push_str(&format!(", depth={})\n", depth));
                let mut touched_files = Vec::new();

                if direction == "callers" || direction == "both" {
                    match collect_callers(store, symbol, file_hint, depth) {
                        Ok((edges, truncated)) => {
                            // Separate real references from call sites that merely use the same
                            // name but whose target could not be resolved. Mixing them made
                            // `is_empty` look like it had 49 callers when only one was known to
                            // reference this definition.
                            let (resolved, unresolved): (Vec<_>, Vec<_>) =
                                edges.iter().partition(|(_, e)| e.confidence > 0.0);
                            out.push_str(&format!("@callers: {} resolved", resolved.len()));
                            if !unresolved.is_empty() {
                                out.push_str(&format!(
                                    ", {} unresolved name matches",
                                    unresolved.len()
                                ));
                            }
                            if truncated {
                                // The query stops at `NEIGHBOUR_QUERY_LIMIT` rows. Presenting that
                                // as a complete list is how a widely used symbol looked like it had
                                // exactly 50 callers.
                                out.push_str(&format!(
                                    ", truncated at {} per symbol",
                                    ace_engine::storage::sqlite::NEIGHBOUR_QUERY_LIMIT
                                ));
                            }
                            out.push('\n');
                            for (i, (level, e)) in resolved.iter().enumerate() {
                                touched_files.push(e.src_file_path.clone());
                                let hop = if *level > 1 {
                                    format!(" (depth {})", level)
                                } else {
                                    String::new()
                                };
                                out.push_str(&format!(
                                    "[{}] {}:{} in {} [{}:{:.2}]{} \n",
                                    i + 1,
                                    e.src_file_path,
                                    e.call_line,
                                    e.src_symbol_name.as_deref().unwrap_or("<module>"),
                                    e.source.to_ascii_uppercase(),
                                    e.confidence,
                                    hop
                                ));
                            }
                            if !unresolved.is_empty() {
                                out.push_str(&format!(
                                "@unresolved_name_matches: {} (call sites naming `{}` whose target \
                                 could not be resolved; may belong to another definition)\n",
                                unresolved.len(),
                                symbol
                            ));
                                for (i, (_, e)) in unresolved.iter().take(10).enumerate() {
                                    out.push_str(&format!(
                                        "[u{}] {}:{} in {}\n",
                                        i + 1,
                                        e.src_file_path,
                                        e.call_line,
                                        e.src_symbol_name.as_deref().unwrap_or("<module>")
                                    ));
                                }
                                if unresolved.len() > 10 {
                                    out.push_str(&format!("... {} more\n", unresolved.len() - 10));
                                }
                            }
                        }
                        Err(e) => return (e.to_string(), true),
                    }
                }
                if direction == "callees" || direction == "both" {
                    match store.find_callees(symbol, file_hint) {
                        Ok(edges) => {
                            let truncated =
                                edges.len() >= ace_engine::storage::sqlite::NEIGHBOUR_QUERY_LIMIT;
                            out.push_str(&format!("@callees: {}", edges.len()));
                            if truncated {
                                out.push_str(&format!(
                                    ", truncated at {}",
                                    ace_engine::storage::sqlite::NEIGHBOUR_QUERY_LIMIT
                                ));
                            }
                            if direction == "callees" && depth > 1 {
                                out.push_str(" (depth ignored for callees; direct calls only)");
                            }
                            out.push('\n');
                            for (i, e) in edges.iter().enumerate() {
                                // A callee's file is just as much a "touched file" as a
                                // caller's: without this, `direction=callees` (or `both`)
                                // silently returned no `@git_decisions` at all.
                                if let Some(path) = &e.dst_file_path {
                                    touched_files.push(path.clone());
                                }
                                out.push_str(&format!(
                                    "[{}] -> {} ({}:{}) [{}:{:.2}]\n",
                                    i + 1,
                                    e.dst_symbol_name,
                                    e.dst_file_path.as_deref().unwrap_or("<unresolved>"),
                                    e.call_line,
                                    e.source.to_ascii_uppercase(),
                                    e.confidence
                                ));
                            }
                        }
                        Err(e) => return (e.to_string(), true),
                    }
                }
                if include_history && !touched_files.is_empty() {
                    match store.get_git_decisions_for_files(&touched_files, 5) {
                        Ok(decs) => {
                            if !decs.is_empty() {
                                out.push_str("\n@git_decisions:\n");
                                for d in decs {
                                    out.push_str(&format!(
                                        "- [{}] {} ({}): {}\n",
                                        d.decision_type,
                                        short_commit_hash(&d.commit_hash),
                                        d.rel_path,
                                        d.subject
                                    ));
                                }
                            }
                        }
                        Err(e) => out.push_str(&format!("\n@note: git history unavailable: {e}\n")),
                    }
                }
                (out, false)
            }
            "ace_related_files" => {
                let paths: Vec<String> = args
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
                let include_repo_map = args
                    .get("include_repo_map")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_history = args
                    .get("include_history")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                // A failed graph read must not look like "no related files": the tool's whole
                // answer is derived from this slice, so an empty fallback would report a
                // confident zero ranking over SQL that never ran.
                let edges_vec = match &self.related_graph_cache {
                    Some(cache) if cache.revision == self.synced_revision => None,
                    _ => match store.load_weighted_file_graph() {
                        Ok(edges) => Some(edges),
                        Err(e) => return (format!("[ERR_GRAPH] {e:#}"), true),
                    },
                };
                if let Some(edges) = edges_vec {
                    self.related_graph_cache = Some(RelatedGraphCache {
                        revision: self.synced_revision,
                        edges,
                    });
                }
                let edges_slice: &[(String, String, f64)] = match &self.related_graph_cache {
                    Some(cache) => &cache.edges,
                    None => return ("[ERR_GRAPH] related-file graph is unavailable".into(), true),
                };
                let ranked = personalized_pagerank(edges_slice, &paths, limit);
                let mut out = format!(
                    "@seeds: {}\n@related: {} files (Personalized PageRank + Git Co-change)\n",
                    paths.join(", "),
                    ranked.len()
                );
                let mut rel_paths = Vec::new();
                let mut repo_map_error: Option<String> = None;
                for (i, (p, score)) in ranked.iter().enumerate() {
                    rel_paths.push(p.clone());
                    out.push_str(&format!("[{}] {} (score={:.4})\n", i + 1, p, score));
                    if include_repo_map {
                        match store.get_symbols_by_path(p) {
                            Ok(syms) => {
                                let key_syms: Vec<String> = syms
                                    .into_iter()
                                    .filter(|s| s.rel_path == *p && s.kind != "module")
                                    .take(4)
                                    .map(|s| format!("{}[id:{}]", s.name, s.id))
                                    .collect();
                                if !key_syms.is_empty() {
                                    out.push_str(&format!(
                                        "    exports: {}\n",
                                        key_syms.join(", ")
                                    ));
                                }
                            }
                            // A failed symbols read must not silently erase the `exports:`
                            // lines: record it once and keep the ranking itself.
                            Err(e) => {
                                if repo_map_error.is_none() {
                                    repo_map_error = Some(e.to_string());
                                }
                            }
                        }
                    }
                }
                if let Some(e) = repo_map_error {
                    out.push_str(&format!("\n@note: repo map unavailable: {e}\n"));
                }
                if include_history && !rel_paths.is_empty() {
                    match store.get_git_decisions_for_files(&rel_paths, 5) {
                        Ok(decs) => {
                            if !decs.is_empty() {
                                out.push_str("\n@git_decisions:\n");
                                for d in decs {
                                    out.push_str(&format!(
                                        "- [{}] {} ({}): {}\n",
                                        d.decision_type,
                                        short_commit_hash(&d.commit_hash),
                                        d.rel_path,
                                        d.subject
                                    ));
                                }
                            }
                        }
                        Err(e) => out.push_str(&format!("\n@note: git history unavailable: {e}\n")),
                    }
                }
                (out, false)
            }
            "ace_workspace_status" => {
                drop(store_guard);
                let requested_action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status");
                let (action, action_note) = match requested_action {
                    "status" | "sync_now" => (requested_action, String::new()),
                    other => (
                        "status",
                        format!(
                            "@note: unknown action {:?} ignored; valid: status|sync_now\n",
                            other
                        ),
                    ),
                };
                if action == "sync_now" {
                    // Bumping the revision invalidates every revision-keyed cache (SearchCache,
                    // RelatedGraphCache). Updating `self.synced_revision` immediately afterwards
                    // ensures we do not trigger a redundant second outbox drain + vector rebuild
                    // on the very next tool call.
                    let mut changed = false;
                    let cutoff = std::time::Instant::now();
                    match self.writer.reconcile() {
                        Ok(report) => {
                            self.dirty.clear_all_older_than(cutoff);
                            changed |= report.added_or_updated > 0 || report.deleted > 0;
                        }
                        Err(e) => return (e.to_string(), true),
                    }
                    // File reconciliation and git history are separate tables: a commit of
                    // already-indexed files leaves the file walk unchanged, so without this
                    // scan `include_history` and the co-change graph stay stale until restart.
                    match self.writer.scan_git_history() {
                        Ok(report) => {
                            changed |= !report.skipped
                                && (report.commits_scanned > 0
                                    || report.decisions_recorded > 0
                                    || report.cochange_pairs > 0);
                        }
                        Err(e) => eprintln!("[ERR_GIT_SCAN] git history scan failed: {e:#}"),
                    }
                    if changed {
                        self.dirty.bump_revision();
                        self.synced_revision = self.dirty.revision();
                    }
                    self.refresh_derived_state();
                }
                match self.read_pool.get().stats(
                    &self.workspace_root.to_string_lossy(),
                    &self.cfg.embedding.provider,
                    self.dirty.len(),
                ) {
                    Ok(st) => {
                        let mut v = serde_json::to_value(&st).unwrap_or_else(|_| json!({}));
                        if let Some(obj) = v.as_object_mut() {
                            if let Some(err) = self.startup_error.as_deref() {
                                obj.insert("startup_error".to_string(), json!(err));
                            }
                            // A watcher that failed to register is a dead background
                            // reindexer: later disk edits would never enter the index.
                            obj.insert(
                                "watcher_healthy".to_string(),
                                json!(self.watcher.is_healthy()),
                            );
                            // M3: another process replaced the index database; this
                            // session is serving the orphaned old inode until restart.
                            if let Some(msg) = self.db_replaced.as_deref() {
                                obj.insert("db_replaced".to_string(), json!(msg));
                            }
                            // `stats()` derives `storage_tier` from chunk counts; the session
                            // knows what is actually being served and, while degraded, why
                            // (PRD 4.14/4.15). Surface both instead of the estimate.
                            match &self.vec_index {
                                Some(VectorIndex::TierB(_)) => {
                                    obj.insert(
                                        "storage_tier".to_string(),
                                        json!("tier_b_partitioned_ann"),
                                    );
                                }
                                Some(VectorIndex::TierA(_)) if self.degraded_reason.is_some() => {
                                    obj.insert(
                                        "storage_tier".to_string(),
                                        json!("tier_a_sqlite_simd (degraded)"),
                                    );
                                }
                                _ => {}
                            }
                            // Degradation is independent of whether a vector index exists: a
                            // provider whose client failed to construct (or a snapshot that
                            // failed to load) leaves `vec_index = None`, and gating the reason
                            // on `Some(TierA)` silently dropped it in exactly the case the
                            // diagnostic is needed for.
                            if let Some(reason) = self.degraded_reason.as_deref() {
                                obj.insert("degraded_reason".to_string(), json!(reason));
                            }
                        }
                        let mut text = serde_json::to_string_pretty(&v).unwrap_or_default();
                        if !action_note.is_empty() {
                            text = format!("{}{}", action_note, text);
                        }
                        (text, false)
                    }
                    Err(e) => (e.to_string(), true),
                }
            }
            _ => (format!("[ERR_UNKNOWN_TOOL] Unknown tool: {}", name), true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_prepended_note_is_charged_against_the_reply_budget() {
        assert_eq!(budget_after_notes(600, ""), 600);
        let note = "@note: unknown mode \"bogus\" ignored; valid: hybrid|lexical|vector|regex\n";
        let budget = budget_after_notes(600, note);
        assert!(budget < 600, "the note must cost something: {budget}");
        assert!(
            budget + estimate_tokens(note) == 600,
            "body plus note must equal the advertised budget"
        );
        assert_eq!(budget_after_notes(1, note), 0, "never underflow");
    }
}
