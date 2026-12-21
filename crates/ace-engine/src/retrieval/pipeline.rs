use crate::parse::tokenizer::{build_safe_fts5_query, tokenize_code_and_cjk};
use crate::retrieval::hop::expand_one_hop;
use crate::storage::ann_tier_b::VectorIndex;
use crate::storage::sqlite::SqliteStore;
use ace_core::error::AceResult;
use ace_core::model::SearchHit;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default)]
pub struct RrfWeights {
    pub lex: f64,
    pub sem: f64,
    pub sym: f64,
}

impl RrfWeights {
    /// Clamp the semantic share to `cap` and give the freed weight to the other two channels
    /// in proportion to what they already hold.
    ///
    /// Redistributing rather than discarding keeps the three weights summing to the same
    /// total, so a capped run is still comparable to an uncapped one -- only the balance
    /// between channels changes, not the overall score scale.
    pub fn with_semantic_cap(self, cap: f64) -> Self {
        if !cap.is_finite() {
            return self;
        }
        let cap = cap.clamp(0.0, 1.0);
        if self.sem <= cap {
            return self;
        }
        let freed = self.sem - cap;
        let other = self.lex + self.sym;
        // With no lexical or symbol weight there is nothing to redistribute into; letting the
        // freed share vanish is the only sane outcome, and it only happens for a pure-vector
        // configuration that this heuristic never produces.
        if other <= f64::EPSILON {
            return Self {
                lex: 0.0,
                sem: cap,
                sym: 0.0,
            };
        }
        let scale = (other + freed) / other;
        Self {
            lex: self.lex * scale,
            sem: cap,
            sym: self.sym * scale,
        }
    }
}

/// Phase 3 switches (PRD §11.2). Both default to off: they cost latency, and they are only
/// meant to be turned on once the offline bench shows a net gain.
#[derive(Debug, Clone, Copy)]
pub struct SearchOptions {
    /// Re-score the fused top-K by lexical overlap with the query.
    pub rerank: bool,
    /// Split a multi-clause query and merge the per-clause result sets.
    pub decompose: bool,
    /// Translate Chinese query terms into English code vocabulary.
    ///
    /// On by default -- it is the only thing that lets a Chinese question reach English
    /// code. Kept switchable so the offline bench can measure the baseline it is compared
    /// against, rather than comparing two different builds.
    pub glossary: bool,
    /// Skip the semantic channel when the lexical result is already conclusive.
    ///
    /// Embedding the query is the most expensive step of a hybrid search (one model call,
    /// 20-200 ms locally and one HTTP round-trip remotely), and for a query that *names* an
    /// exact symbol the lexical channel has already found the definition. Returning it
    /// without embedding is not a recall trade-off -- [`fast_path_hits`] only fires when the
    /// BM25 top hit is the definition of the symbol the caller asked for.
    pub fast_path: bool,
    /// Upper bound on the semantic channel's share of the fused score, in `0.0..=1.0`.
    ///
    /// [`classify_query_weights`] hands a long natural-language query 60% of the vote, which
    /// makes retrieval quality depend entirely on how good the configured embedding model is.
    /// Measured on this corpus, that default is wrong in both directions: with a weak 384-dim
    /// model Hit@5 falls from 0.793 (lexical) to 0.569, while with a 0.6B model the same 0.60
    /// is merely mediocre (0.810) and a ceiling of 0.2 reaches 0.879. The ceiling is therefore
    /// a corpus- and model-dependent knob, not a constant. `1.0` keeps the historical
    /// behaviour of letting the shape heuristic decide alone.
    pub max_semantic_weight: f64,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            rerank: true,
            decompose: false,
            glossary: true,
            fast_path: true,
            max_semantic_weight: 1.0,
        }
    }
}

impl SearchOptions {
    pub fn from_flags(rerank: bool, decompose: bool) -> Self {
        Self {
            rerank,
            decompose,
            ..Default::default()
        }
    }
}

/// Multiplier applied when a chunk contains the raw query string.
const EXACT_LITERAL_MULT: f64 = 1.10;
/// Demotion applied to test code when the query is not explicitly asking about tests.
const TEST_DEMOTION_MULT: f64 = 0.72;
/// Demotion applied to documentation files when the query is not explicitly asking about docs.
const DOC_DEMOTION_MULT: f64 = 0.80;
/// Demotion applied to glossary/i18n translation tables when the query is not asking about them.
const GLOSSARY_DEMOTION_MULT: f64 = 0.55;

/// Upper bound on how many clauses a decomposed query may fan out into.
///
/// Every clause costs one query embedding and one fused search, so the count is a latency and
/// cost multiplier, not a quality knob. Eight is the point where the 0.1-per-clause weight
/// decay still leaves the last clause at 0.3 -- beyond that the tail contributes nothing but
/// work. See the floor on `weight` at the decompose call site.
const MAX_DECOMPOSE_CLAUSES: usize = 8;

const KNOWN_FILE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "c", "cc", "cpp",
    "cxx", "h", "hpp", "cs", "rb", "php", "swift", "scala", "sh", "bash", "zsh", "sql", "toml",
    "yaml", "yml", "json", "md", "mdx", "html", "css", "scss", "xml", "lock", "txt", "proto",
    "graphql", "vue", "svelte",
];

/// PRD §7.2: recognize single-token repo file paths such as `src/a/b.rs`, `src\\main.ts`,
/// or `pipeline.rs` so they receive the exact-symbol/path weight profile instead of
/// falling into the mixed-phrase bucket.
fn looks_like_file_path(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || !q.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if (q.contains('/') || q.contains('\\'))
        && q.split(['/', '\\']).filter(|s| !s.is_empty()).count() >= 2
    {
        return true;
    }
    q.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && stem.chars().any(|c| c.is_ascii_alphanumeric())
            && KNOWN_FILE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
    })
}

pub fn classify_query_weights(query: &str, has_semantic: bool) -> RrfWeights {
    if !has_semantic {
        return RrfWeights {
            lex: 0.60,
            sem: 0.0,
            sym: 0.40,
        };
    }
    let has_cjk = ace_core::text::contains_cjk(query);
    let word_count = query.split_whitespace().count();
    let looks_like_symbol_or_path = word_count == 1
        && !has_cjk
        && (query.contains('_')
            || query.contains("::")
            || query.chars().any(|c| c.is_ascii_uppercase())
            || looks_like_file_path(query));
    if looks_like_symbol_or_path {
        RrfWeights {
            lex: 0.40,
            sem: 0.15,
            sym: 0.45,
        }
    } else if has_cjk || word_count >= 4 {
        RrfWeights {
            lex: 0.25,
            sem: 0.60,
            sym: 0.15,
        }
    } else {
        RrfWeights {
            lex: 0.35,
            sem: 0.40,
            sym: 0.25,
        }
    }
}

/// True when the whole query is one code-shaped token: `resolve_edges`, `Store::save`,
/// `searchTopK`. A multi-word question is never a symbol name, and treating it as one is how
/// a fast path turns into a recall regression.
fn is_single_identifier(query: &str) -> bool {
    let q = query.trim();
    q.chars().count() >= 3
        // Require at least one ASCII letter: a Chinese phrase is one "token" by this
        // predicate's reckoning, and a CJK query must keep its semantic channel.
        && q.chars().any(|c| c.is_ascii_alphabetic())
        && q.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '#' | '$'))
}

/// Decide whether the lexical result alone answers the query.
///
/// Qualifies when the query is a single identifier and the lexical candidate pool contains
/// the *definition chunk* of a symbol with exactly that name (`primary_symbol_id` is set, so
/// it is the symbol's own body and not a call site that merely mentions it). The definition
/// is then promoted to the front.
///
/// The definition is deliberately not required to be the BM25 top hit: a two-line call site
/// scores higher than a long function body because BM25 normalises by length, which is
/// exactly how `persist() { save() }` outranks `fn save() { ... }`. That is the same reason
/// the fused path runs a dedicated symbol channel, and the reason this path promotes the
/// definition instead of trusting the lexical order.
///
/// Anything else returns `None` and the caller runs the full hybrid path, so this can only
/// make a search cheaper, never less accurate for the queries it declines to take.
fn fast_path_hits(
    lex_hits: &[(ace_core::model::ChunkRecord, f64)],
    query: &str,
    q_ident: &str,
    weights: RrfWeights,
    rrf_k: f64,
) -> Option<Vec<SearchHit>> {
    if lex_hits.is_empty() || !is_single_identifier(query) || q_ident.is_empty() {
        return None;
    }
    // A definition that only matched weakly is not conclusive -- the caller may have meant a
    // different `save` entirely. Ten rows is the band where BM25 is still saying "this is
    // about the query" rather than "this shares a token".
    const DEFINITION_SEARCH_DEPTH: usize = 10;
    let definition = lex_hits
        .iter()
        .take(DEFINITION_SEARCH_DEPTH)
        .position(|(chunk, _)| {
            chunk.primary_symbol_id.is_some() && chunk.symbol_name.eq_ignore_ascii_case(q_ident)
        });

    // Only a found definition makes the lexical answer conclusive. A single lexical row used
    // to qualify on its own (`lex_hits.len() == 1`), which turned the fast path into a recall
    // hole: one chunk that merely *mentions* the identifier -- a comment, a call site, a doc
    // line -- suppressed the semantic channel entirely, and the caller got one weak hit where
    // the fused path would have returned the definition. "Cheaper, never less accurate" only
    // holds if the definition is actually in hand.
    definition?;

    let mut ordered: Vec<&ace_core::model::ChunkRecord> = Vec::with_capacity(lex_hits.len());
    if let Some(idx) = definition {
        ordered.push(&lex_hits[idx].0);
    }
    for (idx, (chunk, _)) in lex_hits.iter().enumerate() {
        if Some(idx) != definition {
            ordered.push(chunk);
        }
    }

    Some(
        ordered
            .into_iter()
            .enumerate()
            .map(|(rank, chunk)| {
                let mut score = weights.lex / (rrf_k + (rank + 1) as f64);
                let mut sources = vec!["lex".to_string()];
                if chunk.primary_symbol_id.is_some()
                    && chunk.symbol_name.eq_ignore_ascii_case(q_ident)
                {
                    // The fused path scores an exact symbol hit through its own RRF
                    // channel (an additive term at that channel's rank 1, where the
                    // definition this path promoted lands). Keep the same shape here
                    // so the fast path's scores stay comparable to fusion's.
                    score += weights.sym / (rrf_k + 1.0);
                    sources.push("sym".to_string());
                }
                sources.push("fast".to_string());
                SearchHit {
                    chunk_id: chunk.id,
                    file_id: chunk.file_id,
                    symbol_id: chunk.primary_symbol_id,
                    rel_path: chunk.rel_path.clone(),
                    symbol_name: chunk.symbol_name.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    content: chunk.content.clone(),
                    score,
                    sources,
                }
            })
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn search_codebase(
    store: &SqliteStore,
    vec_index: Option<&VectorIndex>,
    query_vec: Option<&[f32]>,
    query: &str,
    mode: &str,
    path_prefix: Option<&str>,
    rrf_k: f64,
    top_k: usize,
    opts: SearchOptions,
) -> AceResult<Vec<SearchHit>> {
    search_codebase_with_embedder(
        store,
        vec_index,
        query,
        mode,
        path_prefix,
        rrf_k,
        top_k,
        opts,
        |_| query_vec.map(|v| v.to_vec()),
    )
}

/// Like [`search_codebase`], but embeds on demand per query or decomposed sub-clause.
///
/// When `opts.decompose` splits a multi-clause query, each clause is embedded independently
/// so its semantic channel retrieves chunks relevant to that clause instead of reusing the
/// blended full-query vector.
///
/// When the fast path provably cannot fire (a multi-word query, or `fast_path` disabled),
/// the query embedding — the most expensive single step when a semantic provider is
/// configured — runs on a scoped thread concurrently with the lexical, symbol and hop
/// channels instead of after them. The spawned closure gets a `&mut` to the embedder and is
/// joined before the semantic channel needs its result; a panicking embedder degrades to "no
/// semantic channel", exactly like a failed embed call.
#[allow(clippy::too_many_arguments)]
pub fn search_codebase_with_embedder<F>(
    store: &SqliteStore,
    vec_index: Option<&VectorIndex>,
    query: &str,
    mode: &str,
    path_prefix: Option<&str>,
    rrf_k: f64,
    top_k: usize,
    opts: SearchOptions,
    embed_query: F,
) -> AceResult<Vec<SearchHit>>
where
    F: FnMut(&str) -> Option<Vec<f32>> + Send,
{
    search_codebase_with_sym_store::<Box<SqliteStore>, F>(
        store,
        None,
        vec_index,
        query,
        mode,
        path_prefix,
        rrf_k,
        top_k,
        opts,
        embed_query,
    )
}

/// Like [`search_codebase_with_embedder`], with an optional second read-only
/// SQLite handle so the `lex` (FTS5) and `sym` (symbol index) channels execute
/// concurrently on separate connections (PRD §7.17) while remaining strictly
/// score-neutral against the single-connection path.
#[allow(clippy::too_many_arguments)]
pub fn search_codebase_with_sym_store<S, F>(
    store: &SqliteStore,
    mut sym_store: Option<S>,
    vec_index: Option<&VectorIndex>,
    query: &str,
    mode: &str,
    path_prefix: Option<&str>,
    rrf_k: f64,
    top_k: usize,
    opts: SearchOptions,
    mut embed_query: F,
) -> AceResult<Vec<SearchHit>>
where
    S: std::ops::Deref<Target = SqliteStore> + Send,
    F: FnMut(&str) -> Option<Vec<f32>> + Send,
{
    if mode == "regex" {
        let chunks = store.regex_search(query, path_prefix, top_k)?;
        return Ok(chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| SearchHit {
                chunk_id: c.id,
                file_id: c.file_id,
                symbol_id: c.primary_symbol_id,
                rel_path: c.rel_path,
                symbol_name: c.symbol_name,
                start_line: c.start_line,
                end_line: c.end_line,
                content: c.content,
                score: 1.0 / (1.0 + i as f64),
                sources: vec!["regex".into()],
            })
            .collect());
    }

    let is_vector_only = mode == "vector";
    let can_embed =
        (mode == "hybrid" || is_vector_only) && vec_index.map(|v| !v.is_empty()).unwrap_or(false);

    // Query decomposition (PRD Phase 3): a query with several clauses matches no single chunk
    // well, because RRF rewards chunks that are strong on *all* clauses at once. Splitting and
    // merging lets each clause contribute its own best hits -- including its own semantic vector.
    if opts.decompose {
        let parts = decompose_query(query);
        if parts.len() > 1 {
            // Bounded here rather than in `decompose_query`: splitting is a pure text
            // operation and its output is public, but *consuming* every clause costs one
            // query embedding plus a full fused search each. A comma-heavy query (fifty
            // clauses is a paste away) used to fan out into fifty embedding calls.
            let parts = &parts[..parts.len().min(MAX_DECOMPOSE_CLAUSES)];
            let mut merged: HashMap<i64, SearchHit> = HashMap::new();
            for (i, part) in parts.iter().enumerate() {
                let part_vec = if can_embed { embed_query(part) } else { None };
                let sub = search_codebase(
                    store,
                    vec_index,
                    part_vec.as_deref(),
                    part,
                    mode,
                    path_prefix,
                    rrf_k,
                    top_k,
                    SearchOptions {
                        decompose: false,
                        rerank: false,
                        ..opts
                    },
                )?;
                // Earlier clauses keep a slight edge; later ones cannot dominate.
                //
                // Floored at zero: `1.0 - 0.1 * i` reaches exactly 0.0 at i = 10 and goes
                // negative after that, and a negative multiplier does not "demote" a clause --
                // it inverts the merge, because `h.score > existing.score` then keeps the
                // *worse* candidate. The clause cap above already keeps `i <= 7`; the floor
                // is what makes that invariant local to this line instead of a fact about a
                // constant three screens away.
                let weight = (1.0 - 0.1 * i as f64).max(0.0);
                for mut h in sub {
                    h.score *= weight;
                    match merged.get_mut(&h.chunk_id) {
                        Some(existing) => {
                            if h.score > existing.score {
                                existing.score = h.score;
                            }
                            for s in h.sources {
                                if !existing.sources.contains(&s) {
                                    existing.sources.push(s);
                                }
                            }
                        }
                        None => {
                            merged.insert(h.chunk_id, h);
                        }
                    }
                }
            }
            let mut out: Vec<SearchHit> = merged.into_values().collect();
            if !is_vector_only {
                if opts.rerank {
                    rerank(&mut out, query, opts.glossary);
                }
                apply_code_priority(&mut out, query);
            }
            sort_hits(&mut out);
            out.truncate(top_k);
            return Ok(out);
        }
    }

    // The query vector is *not* built here. It is the expensive step, and the lexical fast
    // path below decides whether it is needed at all. Weights are computed from `can_embed`
    // (whether a semantic channel could exist) rather than from a successful embedding, so
    // the lexical scoring does not depend on a call that may never happen.
    let weights =
        classify_query_weights(query, can_embed).with_semantic_cap(opts.max_semantic_weight);
    let q_trimmed = query.trim();
    let q_lower = q_trimmed.to_ascii_lowercase();
    // `personalized pagerank` must still match the identifier `personalized_pagerank`.
    // Without this, natural-language phrasing of an exact symbol name loses to chunks that
    // merely mention both words.
    let q_ident = q_lower.replace([' ', '-'], "_");

    // PRD §2.1 & §7.17 parallel dispatch: when the fast path provably cannot fire, the
    // embedding starts on a scoped worker alongside the lexical channels. When a second
    // read-only SQLite handle is supplied, `sym` also runs in parallel with `lex`.
    std::thread::scope(|scope| -> AceResult<Vec<SearchHit>> {
        // A single-identifier query with the fast path on may be answered without any
        // embedding, so it must stay sequential; everything else always needs one.
        let mut embedder: Option<&mut F> = Some(&mut embed_query);
        let embed_ahead = can_embed && (!opts.fast_path || !is_single_identifier(query));
        let embed_handle = if embed_ahead {
            embedder.take().map(|e| scope.spawn(move || e(query)))
        } else {
            None
        };
        let sym_handle = if !is_vector_only && weights.sym > 0.0 {
            sym_store.take().map(|sym_s| {
                let q_lower_ref = &q_lower;
                let q_ident_ref = &q_ident;
                scope.spawn(move || {
                    sym_s.symbol_search(query, q_lower_ref, q_ident_ref, path_prefix, 40)
                })
            })
        } else {
            None
        };
        let mut fused: HashMap<i64, SearchHit> = HashMap::new();

        // Channel 1: FTS5 Lexical BM25 + Exact Symbol Boost
        //
        // Chinese queries carry a second set of terms: the glossary's translation of the
        // question into the words that appear in identifiers and comments. A Chinese question
        // against an English repository used to score Hit@5 = 0.000, because the CJK bigrams
        // in the query had nothing to match -- the corpus contains no Chinese.
        //
        // Folded into the same MATCH rather than run as a second channel, so BM25 weighs both
        // term sets by the same IDF. A separate channel had to pick a relative weight by hand,
        // and any weight below 1.0 lost to a CJK-bigram match on a Chinese prose file: the
        // PRD document outranked the implementation for every Chinese query in the bench.
        if !is_vector_only {
            let mut fts_q = build_safe_fts5_query(query);
            if let Some(exp_q) = opts
                .glossary
                .then(|| crate::parse::glossary::build_expansion_query(query))
                .flatten()
            {
                // Guard the empty case: a query of pure punctuation yields no terms, and
                // `() OR ("edge")` is an FTS5 syntax error, not an empty result.
                fts_q = if fts_q.is_empty() {
                    exp_q
                } else {
                    format!("({}) OR ({})", fts_q, exp_q)
                };
            }
            let lex_hits = store.fts_search(&fts_q, path_prefix, 40)?;

            // High-confidence fast path. Placed before the semantic channel because the embedding
            // call is what this path exists to avoid; the lexical rows are already in memory.
            if opts.fast_path {
                if let Some(mut hits) = fast_path_hits(&lex_hits, query, &q_ident, weights, rrf_k) {
                    // One graph hop from the strongest rows: the fast path answers "what is
                    // `save`", the hop answers "what does `save` touch" without an embedding.
                    expand_one_hop(store, &mut hits)?;
                    if opts.rerank {
                        rerank(&mut hits, query, opts.glossary);
                    }
                    apply_code_priority(&mut hits, query);
                    sort_hits(&mut hits);
                    hits.truncate(top_k);
                    return Ok(hits);
                }
            }

            for (rank, (chunk, _bm25)) in lex_hits.into_iter().enumerate() {
                let mut score = weights.lex / (rrf_k + (rank + 1) as f64);
                let sources = vec!["lex".into()];
                // The literal-hit preference is a *multiplier* on the fused rank score. The PRD's
                // additive B_exact = 0.015 was comparable to a rank-1 RRF score (~0.0167), so any
                // chunk containing the raw query string jumped ~90 ranks and the actual symbol
                // definition lost to call sites that merely mention the name. The symbol-hit
                // preference that used to live here as a multiplier is now the independent sym
                // channel below, so a definition the lexical pool misses still enters fusion.
                let content_lower = chunk.content.to_ascii_lowercase();
                if !q_lower.is_empty()
                    && (content_lower.contains(&q_lower) || content_lower.contains(&q_ident))
                {
                    score *= EXACT_LITERAL_MULT;
                }
                fused.insert(
                    chunk.id,
                    SearchHit {
                        chunk_id: chunk.id,
                        file_id: chunk.file_id,
                        symbol_id: chunk.primary_symbol_id,
                        rel_path: chunk.rel_path,
                        symbol_name: chunk.symbol_name,
                        start_line: chunk.start_line,
                        end_line: chunk.end_line,
                        content: chunk.content,
                        score,
                        sources,
                    },
                );
            }

            // Channel 1b: Exact Symbol Recall (A3). `sym` used to be a multiplier on a
            // lexical-pool hit, which only helped a definition BM25 had already admitted:
            // forty short call sites that mention `save` crowd the long `fn save` body out
            // of the top-40 pool, and the multiplier never saw it. As a channel it gets
            // its own indexed lookup, its own rank, and its own weight, so a definition
            // the lexical pool misses enters fusion on the sym term alone.
            if weights.sym > 0.0 {
                let sym_hits = match sym_handle {
                    Some(handle) => match handle.join() {
                        Ok(res) => res?,
                        Err(_) => {
                            store.symbol_search(query, &q_lower, &q_ident, path_prefix, 40)?
                        }
                    },
                    None => store.symbol_search(query, &q_lower, &q_ident, path_prefix, 40)?,
                };
                for (rank, chunk) in sym_hits.into_iter().enumerate() {
                    let add = weights.sym / (rrf_k + (rank + 1) as f64);
                    if let Some(existing) = fused.get_mut(&chunk.id) {
                        existing.score += add;
                        if !existing.sources.iter().any(|s| s == "sym") {
                            existing.sources.push("sym".into());
                        }
                    } else {
                        fused.insert(
                            chunk.id,
                            SearchHit {
                                chunk_id: chunk.id,
                                file_id: chunk.file_id,
                                symbol_id: chunk.primary_symbol_id,
                                rel_path: chunk.rel_path,
                                symbol_name: chunk.symbol_name,
                                start_line: chunk.start_line,
                                end_line: chunk.end_line,
                                content: chunk.content,
                                score: add,
                                sources: vec!["sym".into()],
                            },
                        );
                    }
                }
            }
        }

        // Channel 2: Semantic f16 Vector Top-K (Tier A SIMD or Tier B Partitioned ANN)
        //
        // This is the first point that needs the query vector: everything above is lexical, and
        // the fast path may already have answered without one.
        let owned_qv = if can_embed {
            match embed_handle {
                Some(handle) => handle.join().ok().flatten(),
                None => embedder.take().and_then(|e| e(query)),
            }
        } else {
            None
        };
        let query_vec = owned_qv.as_deref();
        if let (Some(vi), Some(qv)) = (vec_index, query_vec) {
            if (mode == "hybrid" || is_vector_only) && !vi.is_empty() {
                let sem_hits = if let Some(pref) = path_prefix {
                    // A `HashSet`, not the `Vec` the query returns: the predicate runs once per
                    // probed candidate, and Tier B probes whole partitions when the filter
                    // rejects most of them, so a linear scan here turns a `path_prefix` search
                    // into O(candidates x chunks-in-prefix) -- quadratic on a wide prefix like
                    // `crates/`.
                    let allowed: std::collections::HashSet<i64> = store
                        .get_chunk_ids_by_path_prefix(pref)?
                        .into_iter()
                        .collect();
                    if allowed.is_empty() {
                        Vec::new()
                    } else {
                        vi.search_top_k_filtered(qv, 40, |cid| allowed.contains(&cid))
                    }
                } else {
                    vi.search_top_k(qv, 40)
                };
                // Fetch the rows the lexical channel did not already carry in one statement.
                // Doing it per id meant up to forty prepared statements plus forty row decodes,
                // each pulling a full chunk body, for a single query.
                let missing: Vec<i64> = sem_hits
                    .iter()
                    .map(|(cid, _)| *cid)
                    .filter(|cid| !fused.contains_key(cid))
                    .collect();
                let fetched = store.get_chunks_by_ids(&missing)?;

                for (rank, (cid, cos)) in sem_hits.into_iter().enumerate() {
                    let add = if is_vector_only {
                        cos as f64
                    } else {
                        weights.sem / (rrf_k + (rank + 1) as f64)
                    };
                    if let Some(existing) = fused.get_mut(&cid) {
                        existing.score += add;
                        if !existing.sources.iter().any(|s| s == "sem") {
                            existing.sources.push("sem".into());
                        }
                    } else if let Some(c) = fetched.get(&cid) {
                        fused.insert(
                            c.id,
                            SearchHit {
                                chunk_id: c.id,
                                file_id: c.file_id,
                                symbol_id: c.primary_symbol_id,
                                rel_path: c.rel_path.clone(),
                                symbol_name: c.symbol_name.clone(),
                                start_line: c.start_line,
                                end_line: c.end_line,
                                content: c.content.clone(),
                                score: add,
                                sources: vec!["sem".into()],
                            },
                        );
                    }
                }
            }
        }

        let mut out: Vec<SearchHit> = fused.into_values().collect();
        // Ties are common because RRF scores depend only on rank. Prefer chunks that carry a
        // symbol name, then break remaining ties deterministically -- without this the order came
        // from HashMap iteration and changed between runs.
        if !is_vector_only {
            // 1-Hop graph expansion (PRD §2.1 "受控 1-Hop"): the top hits seed one hop of
            // callers/callees, decayed below their parent, before rerank/priority apply.
            expand_one_hop(store, &mut out)?;
            if opts.rerank {
                rerank(&mut out, query, opts.glossary);
            }
            apply_code_priority(&mut out, query);
        }
        sort_hits(&mut out);
        out.truncate(top_k);
        Ok(out)
    })
}
/// Splits a query into lowercase ASCII words for the "did the caller ask about X" tests.
///
/// Whole-word comparison, not `contains`: `"test"` is a substring of `latest`, `contest` and
/// `greatest`, `"spec"` of `specific` and `inspect`, `"doc"` of `docker`. Any of those turned
/// the corresponding demotion off for a query that never mentioned tests, specs or docs --
/// e.g. "latest release" silently stopped demoting test files.
fn query_words(query: &str) -> Vec<String> {
    query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when any query word is exactly one of `needles`.
///
/// An explicit list rather than a prefix match: `doc*` would match `docker`, which is the bug
/// this replaced. Adding a spelling here is cheap; guessing at morphology is not.
fn mentions_any(words: &[String], needles: &[&str]) -> bool {
    words.iter().any(|w| needles.contains(&w.as_str()))
}

fn query_mentions_tests(query: &str) -> bool {
    let words = query_words(query);
    mentions_any(
        &words,
        &[
            "test",
            "tests",
            "spec",
            "specs",
            "mock",
            "mocks",
            "bench",
            "benchmark",
            "benchmarks",
        ],
    ) || query.contains("测试")
        || query.contains("单测")
        || query.contains("基准")
}

fn query_mentions_docs(query: &str) -> bool {
    let words = query_words(query);
    mentions_any(
        &words,
        &[
            "doc",
            "docs",
            "documentation",
            "readme",
            "prd",
            "guide",
            "guides",
            "markdown",
        ],
    ) || query.contains("文档")
        || query.contains("指南")
        || query.contains("说明")
}

fn is_test_hit(h: &SearchHit) -> bool {
    let sym = h.symbol_name.to_ascii_lowercase();
    if sym.starts_with("test_") || sym == "tests" {
        return true;
    }
    let path = h.rel_path.replace('\\', "/").to_ascii_lowercase();
    let file_name = path.rsplit('/').next().unwrap_or(&path);
    if path.starts_with("tests/")
        || path.contains("/tests/")
        || file_name.starts_with("test_")
        || file_name.contains("_test.")
        || file_name.contains(".test.")
        || file_name.contains(".spec.")
    {
        return true;
    }
    let trimmed = h.content.trim_start();
    trimmed.starts_with("#[test]") || trimmed.starts_with("#[cfg(test)]")
}

fn query_mentions_glossary(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    q.contains("glossary")
        || q.contains("dictionary")
        || q.contains("translate")
        || q.contains("translation")
        || q.contains("i18n")
        || q.contains("locale")
        || query.contains("词典")
        || query.contains("术语")
        || query.contains("翻译")
        || query.contains("国际化")
}

fn is_glossary_hit(h: &SearchHit) -> bool {
    let path = h.rel_path.replace('\\', "/").to_ascii_lowercase();
    let file_name = path.rsplit('/').next().unwrap_or(&path);
    file_name.starts_with("glossary.")
        || path.starts_with("i18n/")
        || path.contains("/i18n/")
        || path.starts_with("locales/")
        || path.contains("/locales/")
}

fn is_doc_hit(h: &SearchHit) -> bool {
    let path = h.rel_path.replace('\\', "/").to_ascii_lowercase();
    path.ends_with(".md")
        || path.ends_with(".mdx")
        || path.ends_with(".rst")
        || path.ends_with(".txt")
        || path.starts_with("docs/")
        || path.contains("/docs/")
}

/// Gently demote test functions, documentation files, and translation/glossary tables on
/// general code queries so core production implementations are not crowded out of Top-3.
/// Skipped automatically when the query explicitly asks for tests, docs, or glossary.
fn apply_code_priority(hits: &mut [SearchHit], query: &str) {
    let want_tests = query_mentions_tests(query);
    let want_docs = query_mentions_docs(query);
    let want_glossary = query_mentions_glossary(query);
    for h in hits.iter_mut() {
        if !want_tests && is_test_hit(h) {
            h.score *= TEST_DEMOTION_MULT;
        } else if !want_glossary && is_glossary_hit(h) {
            h.score *= GLOSSARY_DEMOTION_MULT;
        } else if !want_docs && is_doc_hit(h) {
            h.score *= DOC_DEMOTION_MULT;
        }
    }
}

pub(crate) fn sort_hits(out: &mut [SearchHit]) {
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            // Ascending on `is_empty`, so `false` (has a symbol name) sorts before `true`.
            // The comparator used to read `b...cmp(&a...)`, which put every symbol-less chunk
            // ahead of every definition on a tie -- the exact opposite of what this line is
            // for. RRF ties are common (the score depends only on rank), so the reversal was
            // visible in most replies, not an edge case.
            .then_with(|| a.symbol_name.is_empty().cmp(&b.symbol_name.is_empty()))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
            // Same file and same start line is reachable (merged siblings, overlapping
            // fallback windows); without a unique final key the stable sort kept the
            // HashMap order and `truncate(top_k)` could pick a different hit per run.
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
}

/// Split a multi-clause query into independent sub-queries.
///
/// Only clauses that are themselves meaningful (>= 2 words, or any CJK clause) are kept:
/// splitting "read and write" into "read" / "write" would destroy the phrase that makes the
/// query specific.
pub fn decompose_query(query: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let has_cjk = ace_core::text::contains_cjk(query);

    let push = |buf: &mut String, parts: &mut Vec<String>| {
        let t = buf
            .trim()
            .trim_matches(|c: char| c == ',' || c == '，')
            .trim()
            .to_string();
        if !t.is_empty() {
            parts.push(t);
        }
        buf.clear();
    };

    let chars: Vec<char> = query.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, ';' | '；' | '?' | '？') {
            push(&mut current, &mut parts);
            i += 1;
            continue;
        }
        // Sentence connectors only split when the query is long enough to have real clauses.
        if c == '，' || c == ',' {
            push(&mut current, &mut parts);
            i += 1;
            continue;
        }
        current.push(c);
        i += 1;
    }
    push(&mut current, &mut parts);

    if parts.len() < 2 {
        return vec![query.to_string()];
    }
    // Drop clauses that carry no information on their own.
    let filtered: Vec<String> = parts
        .into_iter()
        .filter(|p| has_cjk || p.split_whitespace().count() >= 2)
        .collect();
    if filtered.len() < 2 {
        return vec![query.to_string()];
    }
    filtered
}

/// Cheap lexical re-scoring of the fused candidate list.
///
/// A cross-encoder would be better, but it needs a model; this at least stops a chunk that
/// merely shares one common word from outranking one that covers the whole query. The original
/// rank is kept at 65% so a strong retrieval signal cannot be overturned by token overlap
/// alone.
fn rerank(hits: &mut [SearchHit], query: &str, use_glossary: bool) {
    if hits.is_empty() {
        return;
    }
    let expanded = if use_glossary {
        crate::parse::glossary::expand_cjk_terms(query)
    } else {
        Vec::new()
    };
    // When a Chinese query expands to English code vocabulary, score overlap against those
    // code terms (plus any ASCII tokens in the query) rather than CJK bigrams, which only
    // exist in docs/glossary tables and would otherwise penalise English source files.
    let query_tokens: std::collections::HashSet<String> = if !expanded.is_empty() {
        tokenize_code_and_cjk(query)
            .into_iter()
            .filter(|t| t.is_ascii() && t.len() > 1)
            .chain(expanded)
            .collect()
    } else {
        tokenize_code_and_cjk(query)
            .into_iter()
            .filter(|t| t.len() > 1)
            .collect()
    };
    if query_tokens.is_empty() {
        return;
    }
    let max_score = hits
        .iter()
        .map(|h| h.score)
        .fold(f64::MIN, f64::max)
        .max(f64::EPSILON);

    for h in hits.iter_mut() {
        let doc_tokens: std::collections::HashSet<String> =
            tokenize_code_and_cjk(&format!("{} {} {}", h.rel_path, h.symbol_name, h.content))
                .into_iter()
                .collect();
        let meta_tokens: std::collections::HashSet<String> =
            tokenize_code_and_cjk(&format!("{} {}", h.rel_path, h.symbol_name))
                .into_iter()
                .collect();
        let overlap = query_tokens
            .iter()
            .filter(|t| doc_tokens.contains(*t))
            .count() as f64
            / query_tokens.len() as f64;
        let meta_overlap = query_tokens
            .iter()
            .filter(|t| meta_tokens.contains(*t))
            .count() as f64
            / query_tokens.len() as f64;
        let normalized = h.score / max_score;
        h.score = 0.60 * normalized + 0.25 * overlap + 0.15 * meta_overlap;
        if (overlap > 0.0 || meta_overlap > 0.0) && !h.sources.iter().any(|s| s == "rr") {
            h.sources.push("rr".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, symbol: &str, content: &str, score: f64) -> SearchHit {
        SearchHit {
            chunk_id: 1,
            file_id: 1,
            symbol_id: None,
            rel_path: path.to_string(),
            symbol_name: symbol.to_string(),
            start_line: 1,
            end_line: 2,
            content: content.to_string(),
            score,
            sources: Vec::new(),
        }
    }

    #[test]
    fn test_decompose_splits_multi_clause_queries() {
        let parts = decompose_query("how are edges resolved; what about imports");
        assert_eq!(parts.len(), 2, "got {parts:?}");
        assert!(parts[0].contains("edges resolved"));
        assert!(parts[1].contains("imports"));

        let cjk = decompose_query("调用边怎么解析；导入关系呢");
        assert_eq!(cjk.len(), 2, "got {cjk:?}");
    }

    /// Japanese and Korean queries used to read as `has_cjk=false` here and in
    /// `classify_query_weights`, while the tokenizer and the token estimator treated the very
    /// same query as CJK. So a Japanese question got the weights of an ASCII phrase and was
    /// then split into clauses that the CJK filter was supposed to keep whole. Both sites now
    /// read `ace_core::text::contains_cjk`; this pins that they agree.
    #[test]
    fn test_a_japanese_query_is_classified_and_split_as_cjk() {
        let w = classify_query_weights("トークナイザーはどう動くか", true);
        assert_eq!(
            (w.lex, w.sem, w.sym),
            (0.25, 0.60, 0.15),
            "a Japanese question must take the CJK weights, not the mixed-phrase ones"
        );

        // Single-clause Japanese fragments are kept even though they hold one "word"; the
        // >=2-word filter is an ASCII heuristic and must not discard them.
        let parts = decompose_query("トークナイザー；ページング");
        assert_eq!(parts.len(), 2, "got {parts:?}");
    }

    #[test]
    fn test_decompose_leaves_single_clause_queries_alone() {
        assert_eq!(decompose_query("resolve edges"), vec!["resolve edges"]);
        assert_eq!(decompose_query("symbol"), vec!["symbol"]);
        // A single clause is passed through verbatim -- rewriting it would change what the
        // caller asked for.
        assert_eq!(decompose_query("resolve edges?"), vec!["resolve edges?"]);
    }

    #[test]
    fn test_decompose_drops_meaningless_fragments() {
        // "b" carries no signal on its own, so splitting would only add noise.
        let parts = decompose_query("alpha; b");
        assert_eq!(parts, vec!["alpha; b"], "got {parts:?}");
    }

    #[test]
    fn test_rerank_promotes_full_overlap_when_base_scores_are_close() {
        let mut hits = vec![
            hit("a.rs", "alpha", "unrelated body", 1.0),
            hit("b.rs", "beta", "resolve edges between symbols", 0.95),
        ];
        rerank(&mut hits, "resolve edges between symbols", true);
        sort_hits(&mut hits);
        assert_eq!(hits[0].rel_path, "b.rs", "full overlap must win a near-tie");
        assert!(hits[0].sources.iter().any(|s| s == "rr"));
    }

    #[test]
    fn test_rerank_uses_glossary_terms_for_chinese_queries() {
        let mut hits = vec![
            hit("crates/a/src/parse/glossary.rs", "", "调用边 置信度", 1.0),
            hit(
                "crates/a/src/parse/resolver.rs",
                "resolve_edges",
                "edge call confidence cascade",
                0.92,
            ),
        ];
        rerank(&mut hits, "调用边按置信度逐级解析", true);
        sort_hits(&mut hits);
        assert_eq!(hits[0].rel_path, "crates/a/src/parse/resolver.rs");
    }

    #[test]
    fn test_rerank_does_not_overturn_a_clear_lead() {
        let mut hits = vec![
            hit("a.rs", "alpha", "unrelated body", 1.0),
            hit("b.rs", "beta", "resolve edges", 0.10),
        ];
        rerank(&mut hits, "resolve edges", true);
        sort_hits(&mut hits);
        assert_eq!(
            hits[0].rel_path, "a.rs",
            "a 10x score lead must survive the 35% overlap term"
        );
    }

    #[test]
    fn test_code_priority_demotes_tests_and_docs_for_impl_queries() {
        let mut hits = vec![
            hit(
                "crates/a/src/lib.rs",
                "test_microbatch",
                "fn test_microbatch() {}",
                0.013,
            ),
            hit("docs/guide.md", "", "microbatch guide", 0.012),
            hit(
                "crates/a/src/lib.rs",
                "plan_microbatch",
                "fn plan_microbatch() {}",
                0.010,
            ),
        ];
        apply_code_priority(&mut hits, "microbatch token budget");
        sort_hits(&mut hits);
        assert_eq!(hits[0].symbol_name, "plan_microbatch");
        assert_eq!(hits[1].rel_path, "docs/guide.md");
        assert_eq!(hits[2].symbol_name, "test_microbatch");
    }

    #[test]
    fn test_code_priority_preserves_tests_and_docs_when_explicitly_queried() {
        let mut test_hits = vec![
            hit(
                "crates/a/tests/integration.rs",
                "test_sync",
                "fn test_sync() {}",
                0.012,
            ),
            hit(
                "crates/a/src/sync.rs",
                "sync_now",
                "fn sync_now() {}",
                0.010,
            ),
        ];
        apply_code_priority(&mut test_hits, "unit test for sync");
        sort_hits(&mut test_hits);
        assert_eq!(test_hits[0].symbol_name, "test_sync");

        let mut doc_hits = vec![
            hit("docs/local-onnx-guide.md", "", "onnx config", 0.012),
            hit("crates/a/src/local.rs", "load", "fn load() {}", 0.010),
        ];
        apply_code_priority(&mut doc_hits, "本地 ONNX 配置文档指南");
        sort_hits(&mut doc_hits);
        assert_eq!(doc_hits[0].rel_path, "docs/local-onnx-guide.md");
    }

    #[test]
    fn test_decompose_embeds_each_clause_independently() {
        use crate::storage::simd::MemoryVectorStore;

        let path = std::env::temp_dir().join(format!(
            "ace_decomp_embed_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/auth.rs', 'rust', 20, 1, x'01', 0),
                          (2, 'src/cache.rs', 'rust', 20, 1, x'02', 0);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 'src/auth.rs', 'verify_token', x'03', 1, 3, 16, 'fn verify_token() {}', 'fn verify token'),
                          (20, 2, 'src/cache.rs', 'evict_lru', x'04', 1, 3, 14, 'fn evict_lru() {}', 'fn evict lru');",
            )
            .unwrap();

        let mut mem = MemoryVectorStore::new(2);
        mem.upsert_f32(10, &[1.0, 0.0]);
        mem.upsert_f32(20, &[0.0, 1.0]);
        let vi = VectorIndex::TierA(mem);

        let mut embedded_clauses: Vec<String> = Vec::new();
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "how is auth verified; how does cache eviction work",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions::from_flags(false, true),
            |clause| {
                embedded_clauses.push(clause.to_string());
                if clause.contains("auth") {
                    Some(vec![1.0, 0.0])
                } else {
                    Some(vec![0.0, 1.0])
                }
            },
        )
        .unwrap();

        assert_eq!(
            embedded_clauses,
            vec![
                "how is auth verified".to_string(),
                "how does cache eviction work".to_string()
            ]
        );
        let paths: Vec<&str> = hits.iter().map(|h| h.rel_path.as_str()).collect();
        assert!(paths.contains(&"src/auth.rs"), "got: {:?}", paths);
        assert!(paths.contains(&"src/cache.rs"), "got: {:?}", paths);
        let _ = std::fs::remove_file(&path);
    }

    /// Guard rail for the fast path: prose and CJK must never qualify.
    #[test]
    fn test_is_single_identifier_rejects_prose_and_cjk() {
        assert!(is_single_identifier("save"));
        assert!(is_single_identifier("resolve_edges"));
        assert!(is_single_identifier("Store::save"));
        assert!(is_single_identifier("searchTopK"));
        assert!(!is_single_identifier("how do i save a file"));
        assert!(!is_single_identifier("ab"), "too short to be a symbol");
        assert!(
            !is_single_identifier("保存文件"),
            "CJK must keep its semantic channel"
        );
        assert!(!is_single_identifier("save file"));
    }

    /// `(store, path, vector index)`: `save` is defined at chunk 10, `persist` at chunk 12
    /// merely calls it. A query for `save` must resolve to the definition and must not embed.
    fn fast_path_fixture() -> (SqliteStore, std::path::PathBuf, VectorIndex) {
        use crate::storage::simd::MemoryVectorStore;

        let path = std::env::temp_dir().join(format!(
            "ace_fastpath_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/store.rs', 'rust', 240, 1, X'01', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte) VALUES
                   (100, 1, 'save', 'Store::save', 'function', 'fn save(&mut self)', 'public', 1, 5, 0, 100),
                   (101, 1, 'load', 'Store::load', 'function', 'fn load(&self)', 'public', 7, 11, 101, 200);
                 INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES
                   (10, 1, 100,  'src/store.rs', 'save',    X'02', 1, 5, 20, 'fn save(&mut self) { persist() }', 'fn save mut self persist'),
                   (11, 1, 101,  'src/store.rs', 'load',    X'03', 7, 11, 18, 'fn load(&self) { read() }', 'fn load self read'),
                   (12, 1, NULL, 'src/store.rs', 'persist', X'04', 13, 15, 10, 'fn persist() { save() }', 'fn persist save');",
            )
            .unwrap();
        let mut mem = MemoryVectorStore::new(2);
        mem.upsert_f32(10, &[1.0, 0.0]);
        mem.upsert_f32(11, &[0.0, 1.0]);
        mem.upsert_f32(12, &[0.5, 0.5]);
        (store, path, VectorIndex::TierA(mem))
    }

    #[test]
    fn test_fast_path_answers_an_exact_symbol_query_without_embedding() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (store, path, vi) = fast_path_fixture();
        let calls = AtomicUsize::new(0);
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "save",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions::default(),
            |_| {
                calls.fetch_add(1, Ordering::Relaxed);
                Some(vec![1.0, 0.0])
            },
        )
        .unwrap();

        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "an exact symbol query must not pay for a query embedding"
        );
        assert_eq!(
            hits[0].symbol_name, "save",
            "the definition must rank first"
        );
        assert!(
            hits[0].sources.iter().any(|s| s == "fast"),
            "the reply must say the fast path was taken: {:?}",
            hits[0].sources
        );
        assert!(!hits.is_empty());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_fast_path_declines_prose_and_can_be_disabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (store, path, vi) = fast_path_fixture();

        // A question is not a symbol: the semantic channel must still run.
        let prose_calls = AtomicUsize::new(0);
        let prose = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "how do i save a file",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions::default(),
            |_| {
                prose_calls.fetch_add(1, Ordering::Relaxed);
                Some(vec![1.0, 0.0])
            },
        )
        .unwrap();
        assert_eq!(prose_calls.load(Ordering::Relaxed), 1, "prose must embed");
        assert!(!prose[0].sources.iter().any(|s| s == "fast"));

        // Even an exact symbol query must embed when the caller turns the path off.
        let off_calls = AtomicUsize::new(0);
        let off = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "save",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions {
                fast_path: false,
                ..Default::default()
            },
            |_| {
                off_calls.fetch_add(1, Ordering::Relaxed);
                Some(vec![1.0, 0.0])
            },
        )
        .unwrap();
        assert_eq!(off_calls.load(Ordering::Relaxed), 1);
        assert!(!off[0].sources.iter().any(|s| s == "fast"));

        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// The fast path must not be a way to skip the per-file cap: a caller asking for one hit
    /// still gets one hit, and the vector-only mode must be untouched.
    #[test]
    fn test_fast_path_respects_top_k_and_leaves_vector_mode_alone() {
        let (store, path, vi) = fast_path_fixture();
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "save",
            "hybrid",
            None,
            60.0,
            1,
            SearchOptions::default(),
            |_| Some(vec![1.0, 0.0]),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);

        let vector_hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "save",
            "vector",
            None,
            60.0,
            5,
            SearchOptions::default(),
            |_| Some(vec![1.0, 0.0]),
        )
        .unwrap();
        assert!(
            vector_hits
                .iter()
                .all(|h| !h.sources.iter().any(|s| s == "fast")),
            "vector mode has no lexical channel to short-circuit"
        );

        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A3-PR3: the embed-ahead worker's result must actually feed the semantic channel --
    /// a dropped join would silently degrade hybrid search to lexical-only, and the only
    /// symptom would be worse answers, not an error.
    #[test]
    fn test_embed_ahead_result_reaches_the_semantic_channel() {
        let (store, path, vi) = fast_path_fixture();
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "how do i save a file",
            "hybrid",
            None,
            60.0,
            10,
            SearchOptions {
                rerank: false,
                ..Default::default()
            },
            |_| Some(vec![1.0, 0.0]),
        )
        .unwrap();
        assert!(
            hits.iter().any(|h| h.sources.iter().any(|s| s == "sem")),
            "the joined embedding must reach the semantic channel: {:?}",
            hits.iter()
                .map(|h| (h.symbol_name.clone(), h.sources.clone()))
                .collect::<Vec<_>>()
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A3-PR1: the sym channel is an independent recall source. `personalized pagerank`
    /// names the symbol `personalized_pagerank`, whose definition chunk matches no FTS
    /// term and never enters the lexical pool. Before the channel existed the sym signal
    /// was a multiplier on pool members, so this definition was simply absent from the
    /// reply -- the exact failure mode the channel exists to fix.
    #[test]
    fn test_the_symbol_channel_recalls_a_definition_the_lexical_pool_missed() {
        let path = std::env::temp_dir().join(format!(
            "ace_sym_channel_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        // 14 files x 3 mention chunks: both query terms hit every chunk, the per-file
        // cap (3) admits all of them, and the pool limit (40) is filled by mentions
        // alone. The definition lives in a 15th file whose indexed text (rel_path,
        // symbol_name, pretokenized are the FTS columns) carries neither term, so
        // BM25 cannot return it at all.
        let mut sql = String::from(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at) VALUES\n",
        );
        for f in 1..=14 {
            sql.push_str(&format!(
                "({}, 'src/mentions_{}.rs', 'rust', 40, 1, X'{:02X}', 0),\n",
                f, f, f
            ));
        }
        sql.push_str("(15, 'src/graph.rs', 'rust', 60, 1, X'0F', 0);\n");
        // symbols before chunks: `chunks.primary_symbol_id` is a foreign key, so the
        // definition chunk cannot be inserted ahead of the symbol it names.
        sql.push_str(
            "INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte) VALUES\n",
        );
        sql.push_str(
            "(900, 15, 'personalized_pagerank', 'personalized_pagerank', 'function', 'fn personalized_pagerank(g: &Graph) -> Vec<u32>', 'public', 1, 4, 0, 120);\n",
        );
        sql.push_str(
            "INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES\n",
        );
        for f in 1..=14 {
            for c in 0..3 {
                let id = 100 + (f - 1) * 3 + c;
                sql.push_str(&format!(
                    "({}, {}, NULL, 'src/mentions_{}.rs', 'mention', X'{:02X}', 1, 2, 8, 'pagerank personalized call', 'pagerank personalized call'),\n",
                    id, f, f, id
                ));
            }
        }
        sql.push_str(
            "(999, 15, 900, 'src/graph.rs', 'personalized_pagerank', X'63', 1, 4, 30, 'fn personalized_pagerank(g: &Graph) -> Vec<u32> { let ranks = vec![]; ranks }', 'fn graph vec u32 ranks let');",
        );
        store.conn().execute_batch(&sql).unwrap();

        // rerank off so the raw channel term is observable; the query is prose-shaped,
        // so the fast path declines it on its own.
        let hits = search_codebase(
            &store,
            None,
            None,
            "personalized pagerank",
            "hybrid",
            None,
            60.0,
            50,
            SearchOptions {
                rerank: false,
                ..Default::default()
            },
        )
        .unwrap();

        let def = hits
            .iter()
            .find(|h| h.symbol_name == "personalized_pagerank")
            .expect("the definition the lexical pool missed must be recalled by the sym channel");
        assert_eq!(
            def.sources,
            vec!["sym".to_string()],
            "it entered fusion on the sym term alone"
        );
        let expected = 0.40 / (60.0 + 1.0);
        assert!(
            (def.score - expected).abs() < 1e-12,
            "sym channel rank 1 with weight 0.40 and k=60, got {}",
            def.score
        );
        assert!(
            hits.iter()
                .filter(|h| h.rel_path.starts_with("src/mentions_"))
                .all(|h| h.sources == vec!["lex".to_string()]),
            "mention chunks come from the lex channel only"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A3-PR1: a definition both channels find carries the sum of the two channel terms,
    /// each computed from its own rank -- the observable "channels scored separately".
    #[test]
    fn test_a_definition_in_both_pools_scores_the_sum_of_the_lex_and_sym_terms() {
        let path = std::env::temp_dir().join(format!(
            "ace_sym_sum_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/store.rs', 'rust', 40, 1, X'01', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
                   VALUES (100, 1, 'save', 'Store::save', 'function', 'fn save(&mut self)', 'public', 1, 3, 0, 60);
                 INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 100, 'src/store.rs', 'save', X'02', 1, 3, 24, 'fn save(&mut self) { write() }', 'fn save mut self write');",
            )
            .unwrap();
        // fast_path off so the fused path runs for a single-identifier query; rerank off
        // so the raw sum is observable.
        let hits = search_codebase(
            &store,
            None,
            None,
            "save",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions {
                fast_path: false,
                rerank: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        let expected = 0.60 / (60.0 + 1.0) * EXACT_LITERAL_MULT + 0.40 / (60.0 + 1.0);
        assert!(
            (hits[0].score - expected).abs() < 1e-12,
            "lex rank 1 * literal bonus + sym rank 1, got {}",
            hits[0].score
        );
        assert_eq!(
            hits[0].sources,
            vec!["lex".to_string(), "sym".to_string()],
            "both channel contributions must be labelled"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A3-PR2: one hop from the top hit. `alpha` calls `beta`; a query for `alpha`
    /// must surface `beta` even though no lexeme of the query appears in `beta`'s
    /// body. The hop hit scores `parent * 0.30 * edge_confidence`, carries the
    /// "hop" source, and stays below its parent.
    #[test]
    fn test_a_query_for_callers_definition_surfaces_a_callee_one_hop_away() {
        let path = std::env::temp_dir().join(format!(
            "ace_hop_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/graph.rs', 'rust', 80, 1, X'01', 0);
                 INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte)
                   VALUES (100, 1, 'alpha', 'alpha', 'function', 'fn alpha()', 'public', 1, 2, 0, 20),
                          (101, 1, 'beta', 'beta', 'function', 'fn beta()', 'public', 3, 4, 21, 40);
                 INSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 100, 'src/graph.rs', 'alpha', X'02', 1, 2, 12, 'fn alpha() { beta() }', 'fn alpha beta'),
                          (11, 1, 101, 'src/graph.rs', 'beta', X'03', 3, 4, 12, 'fn beta() { write() }', 'fn beta write');
                 INSERT INTO edges(src_file_id, src_symbol_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source)
                   VALUES (1, 100, 101, 'beta', NULL, 0, 'calls', 2, 0.9, 'ast');",
            )
            .unwrap();

        let hits = search_codebase(
            &store,
            None,
            None,
            "alpha",
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions {
                fast_path: false,
                rerank: false,
                ..Default::default()
            },
        )
        .unwrap();

        let a = hits
            .iter()
            .find(|h| h.symbol_name == "alpha")
            .expect("the direct hit must be present");
        let b = hits
            .iter()
            .find(|h| h.symbol_name == "beta")
            .expect("the callee must be recalled one hop away");
        assert_eq!(b.sources, vec!["hop".to_string()]);
        let expected = a.score * 0.30 * 0.9;
        assert!(
            (b.score - expected).abs() < 1e-12,
            "hop score must be parent * decay * confidence, got {}",
            b.score
        );
        assert!(b.score < a.score, "a hop must never outrank its own parent");
        assert!(hits.len() <= 5, "expansion must respect top_k");
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A3-PR2's "受控" half: a widely-called symbol must not flood the reply. One
    /// expansion adds at most eight chunks, and the final reply still obeys top_k.
    #[test]
    fn test_one_hop_expansion_is_capped_and_respects_top_k() {
        let path = std::env::temp_dir().join(format!(
            "ace_hop_cap_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        let mut sql = String::from(
            "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
               VALUES (1, 'src/graph.rs', 'rust', 200, 1, X'01', 0);
             INSERT INTO symbols(id, file_id, name, qualified_name, kind, signature, visibility, start_line, end_line, start_byte, end_byte) VALUES\n",
        );
        let mut symbol_rows = vec![
            "(100, 1, 'alpha', 'alpha', 'function', 'fn alpha()', 'public', 1, 2, 0, 20)"
                .to_string(),
        ];
        for i in 1..=12 {
            symbol_rows.push(format!(
                "({}, 1, 'callee_{}', 'callee_{}', 'function', 'fn callee_{}()', 'public', {}, {}, {}, {})",
                100 + i, i, i, i, 2 + i * 2, 3 + i * 2, i * 40, i * 40 + 20
            ));
        }
        sql.push_str(&symbol_rows.join(",\n"));
        sql.push_str(
            ";\nINSERT INTO chunks(id, file_id, primary_symbol_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized) VALUES\n",
        );
        let mut chunk_rows = vec![
            "(10, 1, 100, 'src/graph.rs', 'alpha', X'02', 1, 2, 12, 'fn alpha() { run() }', 'fn alpha run')".to_string(),
        ];
        for i in 1..=12 {
            chunk_rows.push(format!(
                "({}, 1, {}, 'src/graph.rs', 'callee_{}', X'{:02X}', {}, {}, 12, 'fn callee_{}() {{ write() }}', 'fn callee write')",
                10 + i, 100 + i, i, 20 + i, 2 + i * 2, 3 + i * 2, i
            ));
        }
        sql.push_str(&chunk_rows.join(",\n"));
        sql.push_str(
            ";\nINSERT INTO edges(src_file_id, src_symbol_id, dst_symbol_id, dst_name_hint, receiver_hint, call_arity, edge_kind, call_line, confidence, source) VALUES\n",
        );
        let mut edge_rows = Vec::new();
        for i in 1..=12 {
            edge_rows.push(format!(
                "(1, 100, {}, 'callee_{}', NULL, 0, 'calls', {}, 0.9, 'ast')",
                100 + i,
                i,
                2 + i * 2
            ));
        }
        sql.push_str(&edge_rows.join(",\n"));
        sql.push(';');
        store.conn().execute_batch(&sql).unwrap();

        let opts = SearchOptions {
            fast_path: false,
            rerank: false,
            ..Default::default()
        };
        // Room for everything: 1 direct + 12 candidates, capped at 8 hops.
        let wide =
            search_codebase(&store, None, None, "alpha", "hybrid", None, 60.0, 20, opts).unwrap();
        let direct = wide.iter().filter(|h| h.symbol_name == "alpha").count();
        let hops = wide
            .iter()
            .filter(|h| h.sources == vec!["hop".to_string()])
            .count();
        assert_eq!(direct, 1, "only the definition mentions the query");
        assert_eq!(hops, 8, "one expansion adds at most eight chunks");
        assert_eq!(wide.len(), 9);

        // A tight top_k still bounds the reply; the cap never overrides the caller.
        let tight =
            search_codebase(&store, None, None, "alpha", "hybrid", None, 60.0, 2, opts).unwrap();
        assert_eq!(tight.len(), 2);
        assert!(
            tight[0].symbol_name == "alpha",
            "the direct hit outranks every hop"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_semantic_cap_leaves_a_lighter_semantic_share_alone() {
        let w = RrfWeights {
            lex: 0.40,
            sem: 0.15,
            sym: 0.45,
        };
        let capped = w.with_semantic_cap(0.30);
        assert_eq!(capped.sem, 0.15, "a weight under the ceiling must not move");
        assert_eq!(capped.lex, 0.40);
        assert_eq!(capped.sym, 0.45);
    }

    #[test]
    fn test_semantic_cap_redistributes_without_changing_the_total() {
        // The shape `classify_query_weights` returns for a >=4-word query.
        let w = RrfWeights {
            lex: 0.25,
            sem: 0.60,
            sym: 0.15,
        };
        let total_before = w.lex + w.sem + w.sym;
        let capped = w.with_semantic_cap(0.20);

        assert!(
            (capped.sem - 0.20).abs() < 1e-12,
            "sem must land exactly on the ceiling"
        );
        assert!(
            (capped.lex + capped.sem + capped.sym - total_before).abs() < 1e-12,
            "freed weight is redistributed, not discarded"
        );
        // lex:sym keeps its original 5:3 ratio.
        assert!(
            (capped.lex / capped.sym - 0.25 / 0.15).abs() < 1e-12,
            "the surviving channels must keep their relative balance"
        );
        assert!(capped.lex > w.lex && capped.sym > w.sym);
    }

    #[test]
    fn test_semantic_cap_zero_removes_the_channel_entirely() {
        let w = RrfWeights {
            lex: 0.25,
            sem: 0.60,
            sym: 0.15,
        };
        let capped = w.with_semantic_cap(0.0);
        assert_eq!(capped.sem, 0.0);
        assert!((capped.lex + capped.sym - 1.0).abs() < 1e-12);
    }

    #[test]
    fn test_semantic_cap_survives_a_channel_less_than_one() {
        // A pure-vector weight set has nothing to redistribute into; the freed share must
        // vanish rather than produce NaN or a negative weight.
        let w = RrfWeights {
            lex: 0.0,
            sem: 1.0,
            sym: 0.0,
        };
        let capped = w.with_semantic_cap(0.5);
        assert_eq!(capped.sem, 0.5);
        assert!(capped.lex.is_finite() && capped.sym.is_finite());
        assert!(capped.lex >= 0.0 && capped.sym >= 0.0);
    }

    /// PRD §7.2: file-path queries must receive the exact-symbol/path weight profile
    /// rather than falling into the mixed-phrase bucket.
    #[test]
    fn test_file_path_queries_take_exact_symbol_weights() {
        for path_q in [
            "src/retrieval/pipeline.rs",
            "pipeline.rs",
            "crates/ace-engine/src/lib.rs",
            "src\\main.ts",
            "package.json",
        ] {
            let w = classify_query_weights(path_q, true);
            assert_eq!(
                (w.lex, w.sem, w.sym),
                (0.40, 0.15, 0.45),
                "{path_q} must take exact symbol/path weights"
            );
        }
        // Multi-word or CJK queries mentioning a path keep their prose/CJK profile.
        let zh = classify_query_weights("如何读取 src/main.rs", true);
        assert_eq!((zh.lex, zh.sem, zh.sym), (0.25, 0.60, 0.15));
        let short = classify_query_weights("resolve edges", true);
        assert_eq!((short.lex, short.sem, short.sym), (0.35, 0.40, 0.25));
    }

    /// PRD §7.17 + AGENTS.md §8-8: running `lex` and `sym` in parallel across two
    /// read-only SQLite handles must produce identical hits, scores, and source tags
    /// to the single-connection sequential path.
    #[test]
    fn test_parallel_lex_and_sym_store_is_score_neutral() {
        let (store, path, vi) = fast_path_fixture();
        let sym_reader = SqliteStore::open_readonly(&path).unwrap();
        let opts = SearchOptions {
            fast_path: false,
            rerank: true,
            ..Default::default()
        };
        let seq = search_codebase_with_embedder(
            &store,
            Some(&vi),
            "save",
            "hybrid",
            None,
            60.0,
            5,
            opts,
            |_| Some(vec![1.0, 0.0]),
        )
        .unwrap();
        let par = search_codebase_with_sym_store(
            &store,
            Some(Box::new(sym_reader)),
            Some(&vi),
            "save",
            "hybrid",
            None,
            60.0,
            5,
            opts,
            |_| Some(vec![1.0, 0.0]),
        )
        .unwrap();
        assert_eq!(seq.len(), par.len());
        for (a, b) in seq.iter().zip(par.iter()) {
            assert_eq!(a.chunk_id, b.chunk_id);
            assert_eq!(a.sources, b.sources);
            assert!(
                (a.score - b.score).abs() < 1e-12,
                "parallel lex||sym diverged: {} vs {}",
                a.score,
                b.score
            );
        }
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// Builds one lexical-pool row. `primary_symbol_id` is what distinguishes a definition
    /// chunk from a chunk that merely mentions the name.
    fn lex_row(
        id: i64,
        symbol: &str,
        primary: Option<i64>,
        content: &str,
    ) -> (ace_core::model::ChunkRecord, f64) {
        (
            ace_core::model::ChunkRecord {
                id,
                file_id: 1,
                primary_symbol_id: primary,
                rel_path: "src/a.rs".to_string(),
                symbol_name: symbol.to_string(),
                start_line: 1,
                end_line: 2,
                non_ws_chars: content.len(),
                content: content.to_string(),
                pretokenized: String::new(),
            },
            1.0,
        )
    }

    /// RRF scores depend only on rank, so an equal score is the common case, not an edge case.
    /// The comparator sorted symbol-less chunks *first* -- the opposite of its own comment --
    /// so prose and file headers outranked definitions on every tie.
    #[test]
    fn test_a_chunk_with_a_symbol_name_wins_a_score_tie() {
        let mut hits = vec![
            hit("a.rs", "", "prose that happens to mention save", 0.0166),
            hit("b.rs", "save", "fn save(&mut self) {}", 0.0166),
        ];
        sort_hits(&mut hits);
        assert_eq!(
            hits[0].symbol_name, "save",
            "the definition must win a tie against a symbol-less chunk"
        );
        assert_eq!(hits[1].rel_path, "a.rs");
    }

    /// Two chunks in the same file can start on the same line (a merged sibling and its
    /// first symbol, or overlapping fallback windows). The comparator stopped at
    /// `start_line`, so their relative order -- and which one survives `truncate(top_k)` --
    /// came from `HashMap` iteration order and changed between runs.
    #[test]
    fn test_a_full_score_tie_is_broken_by_chunk_id() {
        let mut a = hit("a.rs", "save", "fn save() {}", 0.0166);
        a.chunk_id = 7;
        let mut b = hit("a.rs", "save", "fn save() {}", 0.0166);
        b.chunk_id = 3;

        let mut forward = vec![a.clone(), b.clone()];
        sort_hits(&mut forward);
        let mut reversed = vec![b, a];
        sort_hits(&mut reversed);

        assert_eq!(
            forward[0].chunk_id, 3,
            "chunk id must break the remaining tie"
        );
        assert_eq!(
            forward.iter().map(|h| h.chunk_id).collect::<Vec<_>>(),
            reversed.iter().map(|h| h.chunk_id).collect::<Vec<_>>(),
            "order must not depend on the input order"
        );
    }

    /// A single lexical row used to qualify on its own, so one comment mentioning the
    /// identifier suppressed the semantic channel and the caller got that row instead of the
    /// definition. Only an actual definition makes the lexical answer conclusive.
    #[test]
    fn test_fast_path_declines_a_lone_mention_that_is_not_the_definition() {
        let weights = RrfWeights {
            lex: 0.60,
            sem: 0.0,
            sym: 0.40,
        };

        let mention = vec![lex_row(
            10,
            "comment",
            None,
            "// see save() for the write path",
        )];
        assert!(
            fast_path_hits(&mention, "save", "save", weights, 60.0).is_none(),
            "a lone non-definition must not short-circuit the semantic channel"
        );

        let definition = vec![lex_row(11, "save", Some(100), "fn save(&mut self) {}")];
        assert!(
            fast_path_hits(&definition, "save", "save", weights, 60.0).is_some(),
            "the definition itself still qualifies"
        );
    }

    /// A query word must match whole. Substring matching made `"test"` fire on `latest` and
    /// `"doc"` on `docker`, which silently turned the test/doc demotion off for queries that
    /// never mentioned either.
    #[test]
    fn test_a_test_or_doc_mention_must_be_a_whole_word() {
        assert!(!query_mentions_tests("latest release notes"));
        assert!(!query_mentions_tests("a contest of wits"));
        assert!(!query_mentions_docs("docker compose setup"));
        assert!(!query_mentions_docs("inspect the specific path"));

        assert!(query_mentions_tests("unit test for sync"));
        assert!(query_mentions_tests("benchmarks for the hot path"));
        assert!(query_mentions_docs("read the docs"));
        assert!(query_mentions_docs("prd section 7"));
    }

    /// Every clause costs one query embedding plus one fused search, so a comma-heavy query
    /// must not fan out without bound.
    #[test]
    fn test_decompose_stops_after_the_clause_cap() {
        use crate::storage::simd::MemoryVectorStore;

        let path = std::env::temp_dir().join(format!(
            "ace_decomp_cap_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SqliteStore::open(&path).unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO files(id, rel_path, language, size_bytes, mtime_ns, content_hash, indexed_at)
                   VALUES (1, 'src/auth.rs', 'rust', 20, 1, X'01', 0);
                 INSERT INTO chunks(id, file_id, rel_path, symbol_name, content_only_hash, start_line, end_line, non_ws_chars, content, pretokenized)
                   VALUES (10, 1, 'src/auth.rs', 'verify_token', X'02', 1, 3, 16, 'fn verify_token() {}', 'fn verify token');",
            )
            .unwrap();

        let mut mem = MemoryVectorStore::new(2);
        mem.upsert_f32(10, &[1.0, 0.0]);
        let vi = VectorIndex::TierA(mem);

        // 12 clauses, each two words so the >= 2-word filter keeps every one of them.
        let query: String = (1..=12)
            .map(|i| format!("auth clause{i}"))
            .collect::<Vec<_>>()
            .join("; ");
        assert_eq!(
            decompose_query(&query).len(),
            12,
            "the split itself is unbounded"
        );

        let mut embed_calls = 0usize;
        let _ = search_codebase_with_embedder(
            &store,
            Some(&vi),
            &query,
            "hybrid",
            None,
            60.0,
            5,
            SearchOptions {
                decompose: true,
                rerank: false,
                ..Default::default()
            },
            |_| {
                embed_calls += 1;
                Some(vec![1.0, 0.0])
            },
        )
        .unwrap();

        assert_eq!(
            embed_calls, MAX_DECOMPOSE_CLAUSES,
            "the consumer must bound the fan-out even though decompose_query does not"
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
