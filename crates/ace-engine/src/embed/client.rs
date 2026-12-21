use crate::embed::local::LocalEmbedder;
use ace_core::config::EmbeddingConfig;
use ace_core::error::{AceError, AceResult};
use ace_core::sanitizer::sanitize_for_remote;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Bounded LRU over query embeddings, keyed by a hash of the query text.
///
/// Lives in the client rather than in a caller because every caller that can answer a query
/// needs the same cache, and the two copies that existed before (one in the MCP server, none
/// in the bench) drifted: the bench measured cold embedding latency on every query, and a
/// retry from the same client paid for the same vector twice.
///
/// `tick` is a monotonic counter used as a recency stamp. A real linked list would be
/// asymptotically better, but `capacity` is 256 and eviction only happens when the map is
/// full, so the O(n) scan costs less than the bookkeeping it replaces.
struct QueryVecCache {
    capacity: usize,
    tick: u64,
    entries: HashMap<String, (Vec<f32>, u64)>,
}

impl QueryVecCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str) -> Option<Vec<f32>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    fn insert(&mut self, key: String, val: Vec<f32>) {
        if self.capacity == 0 {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = (val, tick);
            return;
        }
        if self.entries.len() >= self.capacity {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, stamp))| *stamp)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (val, tick));
    }
}

/// Cache key: the query text is arbitrary length and may contain anything, so it is hashed
/// rather than stored. 128 bits of blake3 is far more than enough to distinguish the handful
/// of queries one session asks.
fn query_cache_key(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..32].to_string()
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedItem>,
}

#[derive(Deserialize)]
struct EmbedItem {
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

fn order_embed_items(items: Vec<EmbedItem>, expected: usize) -> Result<Vec<Vec<f32>>, String> {
    if items.len() != expected {
        return Err(format!(
            "Embedding API returned {} items for {} inputs",
            items.len(),
            expected
        ));
    }
    if items.iter().any(|item| item.index.is_some()) {
        let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(items.len());
        for item in items {
            let idx = item.index.ok_or_else(|| {
                "Embedding API returned mixed indexed and unindexed items".to_string()
            })?;
            indexed.push((idx, item.embedding));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        for (pos, (idx, _)) in indexed.iter().enumerate() {
            if *idx != pos {
                return Err(format!(
                    "Embedding API returned invalid index {} at position {}",
                    idx, pos
                ));
            }
        }
        return Ok(indexed.into_iter().map(|(_, emb)| emb).collect());
    }
    Ok(items.into_iter().map(|d| d.embedding).collect())
}

enum EmbedBackend {
    Http,
    Local(Arc<LocalEmbedder>),
}

/// Default code-retrieval instruction prefix for F2LLM-v2 / Qwen3 embedding models.
const F2LLM_DEFAULT_QUERY_PREFIX: &str = "Instruct: Retrieve relevant code snippets
Query: ";

/// Resolve the query prefix to prepend before embedding a search query.
/// Explicit non-empty config always wins; pass `"none"` to explicitly disable auto-defaults.
fn resolve_effective_query_prefix<'a>(configured: &'a str, model: &str) -> &'a str {
    if configured.eq_ignore_ascii_case("none") {
        return "";
    }
    if !configured.is_empty() {
        return configured;
    }
    if model.to_ascii_lowercase().contains("f2llm") {
        return F2LLM_DEFAULT_QUERY_PREFIX;
    }
    ""
}

pub struct EmbeddingClient {
    cfg: EmbeddingConfig,
    http: reqwest::Client,
    backend: EmbedBackend,
    /// Query-vector LRU. `Mutex` (not `RwLock`) because a hit also updates the recency
    /// stamp; the lock is never held across an `await`, so a slow model call cannot block
    /// another query from reading the cache.
    query_cache: Mutex<QueryVecCache>,
}

/// One failed HTTP attempt, carrying whether it is worth retrying.
struct EmbedFailure {
    retryable: bool,
    retry_after: Option<Duration>,
    message: String,
}

/// 1 initial attempt + 3 retries. Providers rate-limit in bursts; beyond four attempts the
/// caller is better off failing the batch and keeping the chunks in the outbox for next run.
const MAX_ATTEMPTS: usize = 4;

/// 429 and 5xx are transient. 4xx other than 429 (bad key, bad model, oversized input) will
/// fail identically forever, so retrying only burns quota.
fn is_retryable_status(code: u16) -> bool {
    code == 429 || (500..600).contains(&code)
}

/// Exponential backoff with full jitter: `base * 2^attempt`, capped, then randomised across
/// `[cap/2, cap]` so concurrent workers do not retry in lockstep.
fn backoff_delay(attempt: usize) -> Duration {
    let base_ms = 300u64;
    let cap_ms = 8_000u64;
    let ceiling = (base_ms << attempt.min(6)).min(cap_ms);
    let low = ceiling / 2;
    let span = ceiling.saturating_sub(low).max(1);
    // Cheap jitter without pulling in `rand`: the low bits of the nanosecond clock are
    // unpredictable enough for de-synchronising retries.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    Duration::from_millis(low + nanos % span)
}

/// Sort chunks ascending by character length so local ONNX micro-batches group similarly
/// sized sequences together and minimize cross-chunk padding waste.
fn sort_items_by_length(items: &mut [(Vec<u8>, String)]) {
    items.sort_by_cached_key(|(_, text)| text.chars().count());
}

/// Group inputs into requests that respect both the per-request item cap and the total
/// character budget. An input larger than `batch_chars` still gets its own batch so it is
/// never silently dropped.
fn pack_batches(
    items: Vec<(Vec<u8>, String)>,
    batch_size: usize,
    batch_chars: usize,
) -> Vec<Vec<(Vec<u8>, String)>> {
    let mut batches = Vec::new();
    let mut current: Vec<(Vec<u8>, String)> = Vec::new();
    let mut current_chars = 0usize;
    for item in items {
        let len = item.1.chars().count();
        if !current.is_empty() && (current.len() >= batch_size || current_chars + len > batch_chars)
        {
            batches.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current_chars += len;
        current.push(item);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// `true` only when the URL's *host* is a loopback address.
///
/// This decides whether `sanitize_for_remote` runs before source code leaves the process, so it
/// has to be a host check rather than a substring check. The previous
/// `u.contains("localhost")` classified `https://localhost.example.com/v1` -- and any proxy
/// whose path merely mentioned `localhost` -- as local, skipping redaction and shipping
/// unredacted source to a remote host.
///
/// An unparseable URL counts as remote: the cost of being wrong that way is a redundant
/// redaction, not a leak.
fn url_is_loopback(base_url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
    else {
        return false;
    };
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // Covers 127.0.0.0/8 and ::1, plus the bracketed form a URL host may carry.
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Longest wait a provider may ask for through `Retry-After`.
///
/// The MCP server is single-threaded and sleeps via `rt.block_on`, so `Retry-After: 86400` used
/// to park every tool call for a day. Past this ceiling the request is left to the outbox, which
/// retries on the next run -- a delayed embedding beats a hung server.
const MAX_RETRY_AFTER_SECS: u64 = 60;

impl EmbeddingClient {
    pub fn new(mut cfg: EmbeddingConfig) -> AceResult<Self> {
        // Normalise here as well, not only in `load_config`: this constructor is public, and a
        // caller that builds a config by hand must not reach the HTTP path with a provider
        // nothing dispatches on. An unknown value is a *configuration* error -- reporting it
        // as a request failure later is how a typo used to look like a network problem.
        cfg.provider = cfg.provider.trim().to_ascii_lowercase();
        if !ace_core::config::EMBEDDING_PROVIDERS.contains(&cfg.provider.as_str()) {
            return Err(AceError::Internal(format!(
                "[ERR_CONFIG] embedding.provider={:?} is not one of: {}",
                cfg.provider,
                ace_core::config::EMBEDDING_PROVIDERS.join(", ")
            )));
        }
        let backend = if cfg.provider == "local" {
            EmbedBackend::Local(Arc::new(LocalEmbedder::load(&cfg)?))
        } else {
            EmbedBackend::Http
        };
        // Never follow HTTP redirects: a loopback endpoint that skips redaction could otherwise
        // bounce unredacted POST bodies to a remote host.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .map_err(|e| AceError::Internal(e.to_string()))?;
        let query_cache = Mutex::new(QueryVecCache::new(cfg.query_cache_entries));
        Ok(Self {
            cfg,
            http,
            backend,
            query_cache,
        })
    }

    /// Look up a query embedding without touching the model or the network.
    pub fn cached_query(&self, text: &str) -> Option<Vec<f32>> {
        let mut cache = self.query_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(&query_cache_key(text))
    }

    /// Number of cached query vectors, for `doctor` and tests.
    pub fn query_cache_len(&self) -> usize {
        self.query_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    /// Embed one query, reusing a cached vector when the same text was embedded before.
    ///
    /// This is the entry point every query-side caller should use. `embed_single` stays
    /// uncached because the indexing path must not populate a query cache with document
    /// vectors.
    pub async fn embed_query_cached(&self, text: &str) -> AceResult<Vec<f32>> {
        if let Some(hit) = self.cached_query(text) {
            return Ok(hit);
        }
        let vector = self.embed_single(text).await?;
        // Re-check the cache after the await: two concurrent callers may have missed
        // together, and the later one should not duplicate the entry with a stale stamp.
        {
            let mut cache = self.query_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(query_cache_key(text), vector.clone());
        }
        Ok(vector)
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.provider != "disabled"
    }

    pub fn model_id(&self) -> &str {
        &self.cfg.model
    }

    fn is_remote(&self) -> bool {
        if matches!(self.backend, EmbedBackend::Local(_)) {
            return false;
        }
        !url_is_loopback(&self.cfg.base_url)
    }

    pub fn split_sliding_windows(&self, text: &str) -> Vec<String> {
        let max_chars = self.window_limit();
        let chars: Vec<char> = text.chars().collect();
        if chars.len() <= max_chars {
            return vec![text.to_string()];
        }
        let step = ((max_chars as f32) * (1.0 - self.cfg.sliding_window_overlap_ratio)).max(128.0)
            as usize;
        let mut windows = Vec::new();
        let mut start = 0usize;
        while start < chars.len() {
            let hard_end = (start + max_chars).min(chars.len());
            // Prefer ending on a newline within the upper half of the window so syntax lines stay intact.
            let end = if hard_end == chars.len() {
                hard_end
            } else {
                let min_break = start + (max_chars / 2);
                (min_break..hard_end)
                    .rev()
                    .find(|&i| chars[i] == '\n')
                    .map(|i| i + 1)
                    .unwrap_or(hard_end)
            };
            windows.push(chars[start..end].iter().collect());
            if end == chars.len() {
                break;
            }
            let target_next = (start + step).min(end);
            // Align next window start to a newline boundary when available, always advancing > start.
            let next_start = (start + 1..=target_next)
                .rev()
                .find(|&i| chars[i - 1] == '\n')
                .unwrap_or(target_next)
                .max(start + 1);
            start = next_start;
        }
        windows
    }

    fn window_limit(&self) -> usize {
        self.cfg.max_input_chars.max(512)
    }

    fn prepare(&self, text: &str) -> String {
        if self.cfg.sanitize_secrets && self.is_remote() {
            sanitize_for_remote(text)
        } else {
            text.to_string()
        }
    }

    fn normalize_in_place(v: &mut [f32]) {
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-12 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }

    fn sliding_window_weights(windows: &[String]) -> Vec<f32> {
        windows
            .iter()
            .map(|w| w.chars().count().max(1) as f32)
            .collect()
    }

    pub fn weighted_pool_and_normalize(vecs: &[Vec<f32>], weights: &[f32]) -> Vec<f32> {
        if vecs.is_empty() {
            return Vec::new();
        }
        let dim = vecs[0].len();
        let mut acc = vec![0.0f32; dim];
        for (v, &w) in vecs.iter().zip(weights.iter()) {
            for (a, &x) in acc.iter_mut().zip(v.iter()) {
                *a += x * w;
            }
        }
        let norm = acc.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-12 {
            for a in &mut acc {
                *a /= norm;
            }
        }
        acc
    }

    async fn request_embeddings(&self, inputs: Vec<String>) -> AceResult<Vec<Vec<f32>>> {
        if let EmbedBackend::Local(embedder) = &self.backend {
            let embedder = Arc::clone(embedder);
            return tokio::task::spawn_blocking(move || embedder.embed_batch(&inputs))
                .await
                .map_err(|e| AceError::Internal(format!("local embed task failed: {}", e)))?;
        }
        let mut attempt = 0usize;
        loop {
            match self.request_embeddings_once(&inputs).await {
                Ok(v) => return Ok(v),
                Err(f) if f.retryable && attempt + 1 < MAX_ATTEMPTS => {
                    let delay = f.retry_after.unwrap_or_else(|| backoff_delay(attempt));
                    tracing::warn!(
                        "embedding request failed (attempt {}/{}): {}; retrying in {:?}",
                        attempt + 1,
                        MAX_ATTEMPTS,
                        f.message,
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                Err(f) => {
                    return Err(AceError::Internal(format!(
                        "{} (after {} attempt(s))",
                        f.message,
                        attempt + 1
                    )))
                }
            }
        }
    }

    async fn request_embeddings_once(
        &self,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        let url = format!("{}/embeddings", self.cfg.base_url.trim_end_matches('/'));
        let dims = if self.cfg.dimensions > 0 {
            Some(self.cfg.dimensions)
        } else {
            None
        };
        let mut req = self.http.post(&url).json(&EmbedRequest {
            model: &self.cfg.model,
            input: inputs.to_vec(),
            dimensions: dims,
        });
        if let Ok(key) = std::env::var(&self.cfg.api_key_env) {
            if !key.is_empty() {
                req = req.bearer_auth(key);
            }
        }
        let resp = req.send().await.map_err(|e| EmbedFailure {
            // Connection resets and timeouts are worth another try; a malformed URL is not,
            // but it fails identically on every attempt and the cap bounds the waste.
            retryable: true,
            retry_after: None,
            message: format!("Embedding HTTP error: {}", e),
        })?;
        let status = resp.status();
        if !status.is_success() {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                // Clamped: the sleep is a `rt.block_on` on the single MCP thread, so an
                // upstream `Retry-After: 86400` would stall every tool call for a day.
                .map(|secs| Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
            return Err(EmbedFailure {
                retryable: is_retryable_status(status.as_u16()),
                retry_after,
                message: format!("Embedding API returned status {}", status),
            });
        }
        let parsed: EmbedResponse = resp.json().await.map_err(|e| EmbedFailure {
            retryable: false,
            retry_after: None,
            message: format!("Embedding JSON error: {}", e),
        })?;
        order_embed_items(parsed.data, inputs.len()).map_err(|message| EmbedFailure {
            retryable: false,
            retry_after: None,
            message,
        })
    }

    pub async fn embed_single(&self, text: &str) -> AceResult<Vec<f32>> {
        if !self.is_enabled() {
            return Err(AceError::Internal("Embedding provider is disabled".into()));
        }
        let effective_prefix =
            resolve_effective_query_prefix(&self.cfg.query_prefix, &self.cfg.model);
        let with_prefix = if effective_prefix.is_empty() {
            text.to_string()
        } else {
            format!("{}{}", effective_prefix, text)
        };
        let prepared = self.prepare(&with_prefix);
        let windows = self.split_sliding_windows(&prepared);
        let weights = Self::sliding_window_weights(&windows);
        let vecs = self.request_embeddings(windows).await?;
        Ok(Self::weighted_pool_and_normalize(&vecs, &weights))
    }

    /// Embed a batch of chunks, packing several inputs per HTTP request.
    ///
    /// Sending one request per chunk made indexing latency linear in chunk count and left
    /// `max_batch_size` / `max_batch_chars` / `max_concurrency` unused. Inputs that fit in a
    /// single window are grouped into bounded batches and issued concurrently; inputs that
    /// need sliding-window pooling (rare, very large chunks) fall back to the per-chunk path.
    pub async fn embed_chunks_with_hashes(
        self: &std::sync::Arc<Self>,
        items: &[(Vec<u8>, String)],
    ) -> AceResult<Vec<(Vec<u8>, Vec<f32>)>> {
        let mut out: Vec<(Vec<u8>, Vec<f32>)> = Vec::with_capacity(items.len());
        self.embed_chunks_streaming(items, &mut |part| {
            out.extend(part);
            Ok(())
        })
        .await?;
        Ok(out)
    }

    /// Same as [`Self::embed_chunks_with_hashes`], but hands each finished batch to
    /// `on_batch` as soon as it arrives.
    ///
    /// The caller persists the batch immediately, so an interrupted run keeps the vectors it
    /// already paid for; the next run skips them because they are no longer "unembedded".
    /// Returns the number of vectors produced.
    #[allow(clippy::type_complexity)]
    pub async fn embed_chunks_streaming(
        self: &std::sync::Arc<Self>,
        items: &[(Vec<u8>, String)],
        on_batch: &mut dyn FnMut(Vec<(Vec<u8>, Vec<f32>)>) -> AceResult<()>,
    ) -> AceResult<usize> {
        if !self.is_enabled() {
            return Err(AceError::Internal("Embedding provider is disabled".into()));
        }
        if items.is_empty() {
            return Ok(0);
        }
        let limit = self.window_limit();
        let batch_size = self.cfg.max_batch_size.max(1);
        let batch_chars = self.cfg.max_batch_chars.max(limit);
        let concurrency = if matches!(self.backend, EmbedBackend::Local(_)) {
            1
        } else {
            self.cfg.max_concurrency.max(1)
        };

        let mut pending: Vec<(Vec<u8>, String)> = Vec::with_capacity(items.len());
        let mut oversized: Vec<(Vec<u8>, String)> = Vec::new();
        for (hash, text) in items {
            let prepared = self.prepare(text);
            if prepared.chars().count() <= limit {
                pending.push((hash.clone(), prepared));
            } else {
                oversized.push((hash.clone(), prepared));
            }
        }

        if matches!(self.backend, EmbedBackend::Local(_)) {
            sort_items_by_length(&mut pending);
        }

        let batches = pack_batches(pending, batch_size, batch_chars);

        let mut produced = 0usize;
        let mut set = tokio::task::JoinSet::new();
        let mut queued = batches.into_iter();
        let mut inflight = 0usize;
        loop {
            while inflight < concurrency {
                let Some(batch) = queued.next() else { break };
                let client = std::sync::Arc::clone(self);
                set.spawn(async move {
                    let inputs: Vec<String> = batch.iter().map(|(_, t)| t.clone()).collect();
                    let mut vecs = client.request_embeddings(inputs).await?;
                    if vecs.len() != batch.len() {
                        return Err(AceError::Internal(format!(
                            "Embedding API returned {} vectors for {} inputs",
                            vecs.len(),
                            batch.len()
                        )));
                    }
                    for v in vecs.iter_mut() {
                        Self::normalize_in_place(v);
                    }
                    Ok(batch
                        .into_iter()
                        .map(|(h, _)| h)
                        .zip(vecs)
                        .collect::<Vec<_>>())
                });
                inflight += 1;
            }
            if inflight == 0 {
                break;
            }
            match set.join_next().await {
                Some(Ok(Ok(part))) => {
                    inflight -= 1;
                    produced += part.len();
                    on_batch(part)?;
                }
                Some(Ok(Err(e))) => return Err(e),
                Some(Err(join_err)) => {
                    return Err(AceError::Internal(format!(
                        "Embedding task failed: {}",
                        join_err
                    )))
                }
                None => break,
            }
        }

        for (hash, prepared) in oversized {
            let windows = self.split_sliding_windows(&prepared);
            let weights = Self::sliding_window_weights(&windows);
            let vecs = self.request_embeddings(windows).await?;
            let vec = Self::weighted_pool_and_normalize(&vecs, &weights);
            produced += 1;
            on_batch(vec![(hash, vec)])?;
        }

        Ok(produced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(i: u8, len: usize) -> (Vec<u8>, String) {
        (vec![i], "x".repeat(len))
    }

    #[test]
    fn test_pack_batches_respects_item_cap() {
        let items: Vec<_> = (0..7).map(|i| item(i, 10)).collect();
        let batches = pack_batches(items, 3, 100_000);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 3);
        assert_eq!(batches[1].len(), 3);
        assert_eq!(batches[2].len(), 1);
    }

    #[test]
    fn test_pack_batches_respects_char_budget() {
        let items: Vec<_> = (0..5).map(|i| item(i, 40)).collect();
        let batches = pack_batches(items, 100, 100);
        // 40 + 40 fits (80), the third would exceed 100 -> new batch.
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[2].len(), 1);
    }

    #[test]
    fn test_pack_batches_keeps_oversized_item() {
        let items = vec![item(0, 500)];
        let batches = pack_batches(items, 32, 100);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
    }

    #[test]
    fn test_pack_batches_empty() {
        assert!(pack_batches(Vec::new(), 32, 1000).is_empty());
    }

    /// PRD §3.8: `provider` is a closed set. The constructor is public, so a hand-built
    /// config must be rejected here too, not only by `load_config` -- otherwise a typo
    /// reaches the HTTP path and reports itself as a network error.
    #[test]
    fn test_unknown_provider_is_rejected_at_construction() {
        let cfg = EmbeddingConfig {
            provider: "openai".to_string(), // plausible, but not a valid provider name
            ..EmbeddingConfig::default()
        };
        let err = match EmbeddingClient::new(cfg) {
            Ok(_) => panic!("an unknown provider must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("[ERR_CONFIG]"), "{err}");
        assert!(err.contains("openai"), "must echo the bad value: {err}");
        for valid in ace_core::config::EMBEDDING_PROVIDERS {
            assert!(err.contains(valid), "must list {valid}: {err}");
        }
    }

    /// `"Disabled"` used to satisfy `!= "disabled"` (case-sensitive) and enable HTTP
    /// embedding while every *disabled* path also missed it; normalisation must land before
    /// the enabled check.
    #[test]
    fn test_case_variants_normalise_before_the_enabled_check() {
        let cfg = EmbeddingConfig {
            provider: "Disabled".to_string(),
            ..EmbeddingConfig::default()
        };
        let client = EmbeddingClient::new(cfg).unwrap();
        assert!(!client.is_enabled());
        assert_eq!(client.cfg.provider, "disabled");
    }

    #[test]
    fn test_sort_items_by_length_groups_similar_chunks() {
        let mut items = vec![
            item(0, 500),
            item(1, 20),
            item(2, 480),
            item(3, 25),
            item(4, 30),
            item(5, 510),
        ];
        sort_items_by_length(&mut items);
        let batches = pack_batches(items, 3, 100_000);
        assert_eq!(batches.len(), 2);
        let first_lens: Vec<usize> = batches[0].iter().map(|(_, t)| t.len()).collect();
        let second_lens: Vec<usize> = batches[1].iter().map(|(_, t)| t.len()).collect();
        assert_eq!(first_lens, vec![20, 25, 30]);
        assert_eq!(second_lens, vec![480, 500, 510]);
    }

    #[test]
    fn test_normalize_in_place_produces_unit_vector() {
        let mut v = vec![3.0f32, 4.0];
        EmbeddingClient::normalize_in_place(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
        let mut zero = vec![0.0f32, 0.0];
        EmbeddingClient::normalize_in_place(&mut zero);
        assert_eq!(zero, vec![0.0, 0.0]);
    }

    #[test]
    fn test_only_rate_limit_and_server_errors_are_retryable() {
        assert!(is_retryable_status(429), "rate limiting is transient");
        assert!(is_retryable_status(500));
        assert!(is_retryable_status(503));
        assert!(
            !is_retryable_status(400),
            "bad request never succeeds on retry"
        );
        assert!(!is_retryable_status(401), "bad key never succeeds on retry");
        assert!(!is_retryable_status(404));
        assert!(!is_retryable_status(200));
    }

    #[test]
    fn test_backoff_grows_and_is_capped() {
        let d0 = backoff_delay(0);
        let d3 = backoff_delay(3);
        assert!(d0 >= Duration::from_millis(150) && d0 <= Duration::from_millis(300));
        assert!(d3 >= Duration::from_millis(1_200) && d3 <= Duration::from_millis(2_400));
        // Past the cap the delay must stay bounded instead of overflowing the shift.
        let far = backoff_delay(40);
        assert!(far >= Duration::from_millis(4_000) && far <= Duration::from_millis(8_000));
    }

    #[test]
    fn test_sliding_windows_align_to_newlines() {
        let cfg = EmbeddingConfig {
            max_input_chars: 512,
            sliding_window_overlap_ratio: 0.15,
            ..Default::default()
        };
        let client = EmbeddingClient::new(cfg).unwrap();

        // 30 lines * 40 chars = 1200 chars -> requires multiple windows.
        let line = format!("{}\n", "a".repeat(39));
        let text = line.repeat(30);
        let windows = client.split_sliding_windows(&text);
        assert!(
            windows.len() >= 3,
            "expected multiple windows, got {}",
            windows.len()
        );
        for (i, w) in windows.iter().enumerate() {
            assert!(w.chars().count() <= 512, "window {} exceeded limit", i);
            assert!(w.ends_with('\n'), "window {} should end on newline", i);
        }
    }

    #[test]
    fn test_sliding_windows_fallback_on_single_long_line() {
        let cfg = EmbeddingConfig {
            max_input_chars: 512,
            sliding_window_overlap_ratio: 0.15,
            ..Default::default()
        };
        let client = EmbeddingClient::new(cfg).unwrap();

        let text = "x".repeat(1200);
        let windows = client.split_sliding_windows(&text);
        assert!(windows.len() >= 3);
        for w in &windows {
            assert!(w.chars().count() <= 512);
        }
    }

    /// PRD §6.2: sliding-window pooling weights must use character count rather
    /// than UTF-8 byte length so CJK windows are not over-weighted 3x relative
    /// to ASCII windows of the same character length.
    #[test]
    fn test_sliding_window_weights_use_char_count_not_byte_len() {
        let windows = vec![
            "代码索引".to_string(), // 4 chars, 12 UTF-8 bytes
            "code".to_string(),     // 4 chars, 4 UTF-8 bytes
            String::new(),          // clamped to 1.0
        ];
        let weights = EmbeddingClient::sliding_window_weights(&windows);
        assert_eq!(weights, vec![4.0, 4.0, 1.0]);

        let pooled = EmbeddingClient::weighted_pool_and_normalize(
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
            &weights[..2],
        );
        assert!(
            (pooled[0] - pooled[1]).abs() < 1e-6,
            "equal-char CJK and ASCII windows must pool symmetrically: {pooled:?}"
        );
    }

    #[test]
    fn test_order_embed_items_sorts_by_index_and_rejects_mismatch() {
        let items = vec![
            EmbedItem {
                index: Some(1),
                embedding: vec![2.0],
            },
            EmbedItem {
                index: Some(0),
                embedding: vec![1.0],
            },
        ];
        let ordered = order_embed_items(items, 2).unwrap();
        assert_eq!(ordered, vec![vec![1.0], vec![2.0]]);

        let short = vec![EmbedItem {
            index: Some(0),
            embedding: vec![1.0],
        }];
        assert!(order_embed_items(short, 2).is_err());

        let dup = vec![
            EmbedItem {
                index: Some(0),
                embedding: vec![1.0],
            },
            EmbedItem {
                index: Some(0),
                embedding: vec![2.0],
            },
        ];
        assert!(order_embed_items(dup, 2).is_err());
    }

    #[test]
    fn test_query_cache_evicts_least_recently_used() {
        let mut cache = QueryVecCache::new(2);
        cache.insert("a".into(), vec![1.0]);
        cache.insert("b".into(), vec![2.0]);
        // Touch "a" so "b" becomes the oldest entry.
        assert_eq!(cache.get("a"), Some(vec![1.0]));
        cache.insert("c".into(), vec![3.0]);

        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get("a").is_some(), "recently used entry must survive");
        assert!(
            cache.get("b").is_none(),
            "least recently used entry is evicted"
        );
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn test_query_cache_overwrites_in_place() {
        let mut cache = QueryVecCache::new(2);
        cache.insert("a".into(), vec![1.0]);
        cache.insert("a".into(), vec![9.0]);
        assert_eq!(cache.entries.len(), 1, "a repeat must not grow the map");
        assert_eq!(cache.get("a"), Some(vec![9.0]));
    }

    #[test]
    fn test_zero_capacity_disables_caching() {
        let mut cache = QueryVecCache::new(0);
        cache.insert("a".into(), vec![1.0]);
        assert!(cache.entries.is_empty());
        assert!(cache.get("a").is_none());
    }

    #[test]
    fn test_query_cache_key_is_stable_and_distinct() {
        assert_eq!(
            query_cache_key("resolve edges"),
            query_cache_key("resolve edges")
        );
        assert_ne!(
            query_cache_key("resolve edges"),
            query_cache_key("resolve  edges")
        );
        // Arbitrarily long queries must still produce a bounded key.
        let long = "x".repeat(100_000);
        assert_eq!(query_cache_key(&long).len(), 32);
    }

    /// A hit must not call the model. `provider = "disabled"` makes `embed_single` fail, so
    /// a cached lookup returning `Ok` proves the model was never reached.
    #[test]
    fn test_cached_query_hit_skips_the_model() {
        let cfg = EmbeddingConfig {
            query_cache_entries: 8,
            ..Default::default()
        };
        let client = EmbeddingClient::new(cfg).unwrap();
        assert_eq!(client.query_cache_len(), 0);

        let mut cache = client.query_cache.lock().unwrap();
        cache.insert(query_cache_key("known query"), vec![0.5, 0.5]);
        drop(cache);

        assert_eq!(client.cached_query("known query"), Some(vec![0.5, 0.5]));
        assert_eq!(client.query_cache_len(), 1);
        assert!(client.cached_query("other query").is_none());
    }
    /// The check gates `sanitize_for_remote`, so a substring match was a data-exposure bug:
    /// `https://localhost.example.com/v1` contains "localhost" and was therefore treated as a
    /// local server, sending unredacted source to a remote host.
    #[test]
    fn test_only_a_loopback_host_counts_as_local() {
        for local in [
            "http://localhost:8080/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:8080/v1",
            "http://api.localhost/v1",
            "https://LOCALHOST/v1",
        ] {
            assert!(url_is_loopback(local), "{local} is loopback");
        }
        for remote in [
            "https://localhost.example.com/v1",
            "https://api.openai.com/v1",
            "http://10.0.0.5:8080/v1",
            "http://proxy.internal/localhost/v1",
            "not a url",
            "",
        ] {
            assert!(
                !url_is_loopback(remote),
                "{remote} must be treated as remote"
            );
        }
    }

    #[test]
    fn test_order_embed_items_rejects_mixed_indexed_and_unindexed_entries() {
        let items = vec![
            EmbedItem {
                index: Some(1),
                embedding: vec![1.0],
            },
            EmbedItem {
                index: None,
                embedding: vec![0.0],
            },
        ];
        assert!(order_embed_items(items, 2).is_err());
    }
}
