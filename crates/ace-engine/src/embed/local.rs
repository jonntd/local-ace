use ace_core::config::EmbeddingConfig;
#[cfg(not(any(
    feature = "local-candle",
    feature = "local-onnx",
    feature = "local-rten"
)))]
use ace_core::error::AceError;
use ace_core::error::AceResult;
use std::path::PathBuf;

/// Local offline embedding runtime handle (thread-safe for `tokio::task::spawn_blocking`).
///
/// Backend precedence: `local-candle` > `local-onnx` > `local-rten` (pure-Rust CPU).
pub struct LocalEmbedder {
    model_id: String,
    dim: usize,
    #[cfg(feature = "local-candle")]
    inner: candle_impl::CandleBackend,
    #[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
    inner: onnx_impl::OnnxBackend,
    #[cfg(all(
        feature = "local-rten",
        not(any(feature = "local-candle", feature = "local-onnx"))
    ))]
    inner: rten_impl::RtenBackend,
}

impl std::fmt::Debug for LocalEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalEmbedder")
            .field("model_id", &self.model_id)
            .field("dim", &self.dim)
            .finish()
    }
}

impl LocalEmbedder {
    /// Load a local model directory (air-gapped) or fetch & cache from Hugging Face Hub.
    #[allow(clippy::needless_return)]
    pub fn load(cfg: &EmbeddingConfig) -> AceResult<Self> {
        #[cfg(feature = "local-candle")]
        {
            return candle_impl::load(cfg);
        }
        #[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
        {
            return onnx_impl::load(cfg);
        }
        #[cfg(all(
            feature = "local-rten",
            not(any(feature = "local-candle", feature = "local-onnx"))
        ))]
        {
            return rten_impl::load(cfg);
        }
        #[cfg(not(any(
            feature = "local-candle",
            feature = "local-onnx",
            feature = "local-rten"
        )))]
        {
            let _ = cfg;
            Err(AceError::Internal(
                "Local embedding backend is not compiled in. \
                 Rebuild with `--features local-candle`, `--features local-onnx`, or \
                 `--features local-rten` (pure-Rust CPU, no onnxruntime.dll needed), \
                 or switch provider to `ollama` / `openai`."
                    .into(),
            ))
        }
    }

    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn dimension(&self) -> usize {
        self.dim
    }

    /// Synchronous batch inference returning attention-masked mean-pooled, L2-normalized vectors.
    #[allow(clippy::needless_return)]
    pub fn embed_batch(&self, texts: &[String]) -> AceResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(feature = "local-candle")]
        {
            return self.inner.embed_batch(texts);
        }
        #[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
        {
            return self.inner.embed_batch(texts);
        }
        #[cfg(all(
            feature = "local-rten",
            not(any(feature = "local-candle", feature = "local-onnx"))
        ))]
        {
            return self.inner.embed_batch(texts);
        }
        #[cfg(not(any(
            feature = "local-candle",
            feature = "local-onnx",
            feature = "local-rten"
        )))]
        {
            unreachable!("LocalEmbedder::load fails when no local embedding feature is enabled")
        }
    }
}

/// Resolve local model cache directory: `<cache>/local-ace/models/<sanitized_model_id>`.
pub fn resolve_model_cache_dir(model_id: &str) -> PathBuf {
    let safe_name = model_id.replace(['/', '\\', ':'], "_");
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("local-ace").join("models").join(safe_name)
}

#[cfg(feature = "local-candle")]
mod candle_impl {
    use super::{resolve_model_cache_dir, LocalEmbedder};
    use ace_core::config::EmbeddingConfig;
    use ace_core::error::{AceError, AceResult};
    use candle_core::{DType, Device, Tensor};
    use candle_nn::VarBuilder;
    use candle_transformers::models::bert::{BertModel, Config as BertConfig};
    use hf_hub::{api::sync::ApiBuilder, Repo, RepoType};
    use std::path::{Path, PathBuf};
    use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

    pub(super) struct CandleBackend {
        model: BertModel,
        tokenizer: Tokenizer,
        device: Device,
    }

    struct ModelFiles {
        config: PathBuf,
        tokenizer: PathBuf,
        weights: PathBuf,
    }

    fn resolve_model_files(model_id: &str) -> AceResult<ModelFiles> {
        let local_dir = Path::new(model_id);
        if local_dir.is_dir() {
            let config = local_dir.join("config.json");
            let tokenizer = local_dir.join("tokenizer.json");
            let weights = local_dir.join("model.safetensors");
            for p in [&config, &tokenizer, &weights] {
                if !p.exists() {
                    return Err(AceError::Internal(format!(
                        "Local model directory '{}' missing required file: {}",
                        local_dir.display(),
                        p.display()
                    )));
                }
            }
            return Ok(ModelFiles {
                config,
                tokenizer,
                weights,
            });
        }

        let cache_dir = resolve_model_cache_dir(model_id);
        std::fs::create_dir_all(&cache_dir)?;
        let api = ApiBuilder::new()
            .with_cache_dir(cache_dir)
            .build()
            .map_err(|e| AceError::Internal(format!("hf-hub init failed: {}", e)))?;
        let repo = api.repo(Repo::new(model_id.to_string(), RepoType::Model));

        let config = repo
            .get("config.json")
            .map_err(|e| AceError::Internal(format!("Failed to fetch config.json: {}", e)))?;
        let tokenizer = repo
            .get("tokenizer.json")
            .map_err(|e| AceError::Internal(format!("Failed to fetch tokenizer.json: {}", e)))?;
        let weights = repo
            .get("model.safetensors")
            .map_err(|e| AceError::Internal(format!("Failed to fetch model.safetensors: {}", e)))?;

        Ok(ModelFiles {
            config,
            tokenizer,
            weights,
        })
    }

    pub(super) fn load(cfg: &EmbeddingConfig) -> AceResult<LocalEmbedder> {
        let model_id = if cfg.model.trim().is_empty() {
            "BAAI/bge-small-zh-v1.5"
        } else {
            cfg.model.as_str()
        };
        let files = resolve_model_files(model_id)?;

        let config_str = std::fs::read_to_string(&files.config)?;
        let bert_cfg: BertConfig = serde_json::from_str(&config_str)
            .map_err(|e| AceError::Internal(format!("Invalid BERT config.json: {}", e)))?;
        let hidden_size = bert_cfg.hidden_size;
        let max_len = bert_cfg.max_position_embeddings.min(512);

        let mut tokenizer = Tokenizer::from_file(&files.tokenizer)
            .map_err(|e| AceError::Internal(format!("Invalid tokenizer.json: {}", e)))?;
        tokenizer.with_padding(Some(PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            ..Default::default()
        }));
        let _ = tokenizer.with_truncation(Some(TruncationParams {
            max_length: max_len,
            ..Default::default()
        }));

        let device = Device::Cpu;
        // SAFETY: safetensors file is read-only for the lifetime of LocalEmbedder.
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[files.weights], DType::F32, &device)
                .map_err(|e| AceError::Internal(format!("Failed to mmap safetensors: {}", e)))?
        };
        let model = BertModel::load(vb, &bert_cfg)
            .map_err(|e| AceError::Internal(format!("Failed to load BertModel: {}", e)))?;

        Ok(LocalEmbedder {
            model_id: model_id.to_string(),
            dim: hidden_size,
            inner: CandleBackend {
                model,
                tokenizer,
                device,
            },
        })
    }

    impl CandleBackend {
        pub(super) fn embed_batch(&self, texts: &[String]) -> AceResult<Vec<Vec<f32>>> {
            let inputs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
            let encodings = self
                .tokenizer
                .encode_batch(inputs, true)
                .map_err(|e| AceError::Internal(format!("Tokenization failed: {}", e)))?;

            let batch_size = encodings.len();
            let seq_len = encodings.first().map(|e| e.len()).unwrap_or(0);
            if batch_size == 0 || seq_len == 0 {
                return Ok(Vec::new());
            }

            let mut ids_flat = Vec::with_capacity(batch_size * seq_len);
            let mut mask_flat = Vec::with_capacity(batch_size * seq_len);
            let mut type_ids_flat = Vec::with_capacity(batch_size * seq_len);

            for enc in &encodings {
                ids_flat.extend_from_slice(enc.get_ids());
                mask_flat.extend_from_slice(enc.get_attention_mask());
                type_ids_flat.extend_from_slice(enc.get_type_ids());
            }

            let token_ids = Tensor::from_vec(ids_flat, (batch_size, seq_len), &self.device)
                .map_err(|e| AceError::Internal(format!("token_ids tensor error: {}", e)))?;
            let attention_mask = Tensor::from_vec(mask_flat, (batch_size, seq_len), &self.device)
                .map_err(|e| AceError::Internal(format!("attention_mask tensor error: {}", e)))?;
            let token_type_ids =
                Tensor::from_vec(type_ids_flat, (batch_size, seq_len), &self.device)
                    .map_err(|e| AceError::Internal(format!("token_type_ids tensor error: {}", e)))?;

            let hidden = self
                .model
                .forward(&token_ids, &token_type_ids, Some(&attention_mask))
                .map_err(|e| AceError::Internal(format!("BERT forward failed: {}", e)))?;

            let mask_f32 = attention_mask
                .to_dtype(DType::F32)
                .and_then(|m| m.unsqueeze(2))
                .map_err(|e| AceError::Internal(format!("mask unsqueeze failed: {}", e)))?;
            let sum_embeddings = hidden
                .broadcast_mul(&mask_f32)
                .and_then(|t| t.sum(1))
                .map_err(|e| AceError::Internal(format!("mean pool sum failed: {}", e)))?;
            let sum_mask = mask_f32
                .sum(1)
                .and_then(|m| m.clamp(1e-9, f64::MAX))
                .map_err(|e| AceError::Internal(format!("mask sum failed: {}", e)))?;
            let pooled = sum_embeddings
                .broadcast_div(&sum_mask)
                .map_err(|e| AceError::Internal(format!("mean pool div failed: {}", e)))?;

            let norm = pooled
                .sqr()
                .and_then(|t| t.sum_keepdim(1))
                .and_then(|t| t.sqrt())
                .and_then(|t| t.clamp(1e-12, f64::MAX))
                .map_err(|e| AceError::Internal(format!("L2 norm failed: {}", e)))?;
            let normalized = pooled
                .broadcast_div(&norm)
                .map_err(|e| AceError::Internal(format!("L2 div failed: {}", e)))?;

            normalized
                .to_vec2::<f32>()
                .map_err(|e| AceError::Internal(format!("tensor to_vec2 failed: {}", e)))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolingStrategy {
    Mean,
    LastToken,
}

pub fn resolve_pooling_strategy(
    configured: &str,
    model_id: &str,
    model_type: Option<&str>,
) -> PoolingStrategy {
    match configured.trim().to_ascii_lowercase().as_str() {
        "last_token" | "eos" | "last" => PoolingStrategy::LastToken,
        "mean" | "avg" => PoolingStrategy::Mean,
        _ => {
            let id_lc = model_id.to_ascii_lowercase();
            let ty_lc = model_type.unwrap_or_default().to_ascii_lowercase();
            if id_lc.contains("f2llm")
                || id_lc.contains("qwen")
                || ty_lc.starts_with("qwen")
                || ty_lc.starts_with("llama")
                || ty_lc.starts_with("mistral")
                || ty_lc.starts_with("gemma")
            {
                PoolingStrategy::LastToken
            } else {
                PoolingStrategy::Mean
            }
        }
    }
}

/// Pool hidden states `[batch, seq, hidden_dim]`, apply optional MRL truncation, then L2-normalize.
pub fn pool_and_normalize(
    data: &[f32],
    mask: &[i64],
    batch_size: usize,
    seq_len: usize,
    hidden_dim: usize,
    pooling: PoolingStrategy,
    mrl_dim: usize,
) -> Vec<Vec<f32>> {
    let out_dim = if mrl_dim > 0 && mrl_dim < hidden_dim {
        mrl_dim
    } else {
        hidden_dim
    };
    let mut out = Vec::with_capacity(batch_size);
    for b in 0..batch_size {
        let mut pooled = vec![0.0f32; out_dim];
        match pooling {
            PoolingStrategy::Mean => {
                let mut mask_sum = 0.0f32;
                for s in 0..seq_len {
                    let m = mask[b * seq_len + s] as f32;
                    if m > 0.0 {
                        mask_sum += m;
                        let offset = (b * seq_len + s) * hidden_dim;
                        for d in 0..out_dim {
                            pooled[d] += data[offset + d] * m;
                        }
                    }
                }
                let denom = mask_sum.max(1e-9);
                for v in &mut pooled {
                    *v /= denom;
                }
            }
            PoolingStrategy::LastToken => {
                if let Some(last_s) = (0..seq_len).rev().find(|&s| mask[b * seq_len + s] > 0) {
                    let offset = (b * seq_len + last_s) * hidden_dim;
                    pooled.copy_from_slice(&data[offset..offset + out_dim]);
                }
            }
        }
        let norm = pooled.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-12 {
            for v in &mut pooled {
                *v /= norm;
            }
        }
        out.push(pooled);
    }
    out
}

/// Helpers shared by the local ONNX-model backends: `local-onnx` (ONNX Runtime, C++ dylib)
/// and `local-rten` (pure-Rust RTen). Both consume the same ONNX model files, tokenizer
/// and batching pipeline, so model assets stay interchangeable between the two backends.
#[cfg(any(feature = "local-onnx", feature = "local-rten"))]
#[allow(dead_code)]
mod onnx_common {
    use super::resolve_model_cache_dir;
    use ace_core::error::{AceError, AceResult};
    use std::path::{Path, PathBuf};

    pub(super) const DEFAULT_ONNX_MAX_SEQ_LEN: usize = 2048;
    pub(super) const DEFAULT_ONNX_BATCH_SIZE: usize = 8;
    pub(super) const DEFAULT_ONNX_MAX_BATCH_TOKENS: usize = 2048;

    pub(super) fn env_usize_positive(name: &str) -> Option<usize> {
        std::env::var(name)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&v| v > 0)
    }

    pub(super) fn resolve_onnx_max_seq_len(config_max_pos: usize, env_override: Option<usize>) -> usize {
        let model_cap = config_max_pos.max(1);
        match env_override {
            Some(v) => v.max(1).min(model_cap),
            None => model_cap.min(DEFAULT_ONNX_MAX_SEQ_LEN),
        }
    }

    /// Sort items by ascending token length and pack them into micro-batches bounded by
    /// both item count and padded token budget (`batch_len * max_seq_in_batch`).
    pub(super) fn plan_length_sorted_microbatches(
        lengths: &[usize],
        max_batch_size: usize,
        max_batch_tokens: usize,
    ) -> Vec<Vec<usize>> {
        if lengths.is_empty() {
            return Vec::new();
        }
        let max_bs = max_batch_size.max(1);
        let max_toks = max_batch_tokens.max(1);

        let mut order: Vec<(usize, usize)> = lengths.iter().copied().enumerate().collect();
        order.sort_by_key(|&(idx, len)| (len, idx));

        let mut batches: Vec<Vec<usize>> = Vec::new();
        let mut current: Vec<usize> = Vec::new();
        for (idx, len) in order {
            let effective_len = len.max(1);
            let next_padded = (current.len() + 1).saturating_mul(effective_len);
            if !current.is_empty() && (current.len() >= max_bs || next_padded > max_toks) {
                batches.push(std::mem::take(&mut current));
            }
            current.push(idx);
        }
        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }

    #[derive(Debug)]
    pub(super) struct OnnxModelFiles {
        pub(super) tokenizer: PathBuf,
        pub(super) model: PathBuf,
        pub(super) data: Option<PathBuf>,
        pub(super) config: Option<PathBuf>,
    }

    pub(super) fn external_data_path(model_path: &Path) -> Option<PathBuf> {
        let ext_name = format!("{}_data", model_path.file_name()?.to_string_lossy());
        Some(model_path.with_file_name(ext_name))
    }

    pub(super) fn external_data_repo_name(candidate_name: &str) -> String {
        format!("{}_data", candidate_name)
    }

    fn build_hf_http_client() -> AceResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("local-ace/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(30));

        let no_proxy = std::env::var("NO_PROXY")
            .or_else(|_| std::env::var("no_proxy"))
            .ok()
            .and_then(|s| reqwest::NoProxy::from_string(&s));

        let env_non_empty = |upper: &str, lower: &str| {
            std::env::var(upper)
                .or_else(|_| std::env::var(lower))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        if let Some(p) = env_non_empty("HTTPS_PROXY", "https_proxy") {
            let proxy = reqwest::Proxy::https(&p)
                .map_err(|e| AceError::Internal(format!("Invalid HTTPS_PROXY '{}': {}", p, e)))?
                .no_proxy(no_proxy.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(p) = env_non_empty("HTTP_PROXY", "http_proxy") {
            let proxy = reqwest::Proxy::http(&p)
                .map_err(|e| AceError::Internal(format!("Invalid HTTP_PROXY '{}': {}", p, e)))?
                .no_proxy(no_proxy.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(p) = env_non_empty("ALL_PROXY", "all_proxy") {
            let proxy = reqwest::Proxy::all(&p)
                .map_err(|e| AceError::Internal(format!("Invalid ALL_PROXY '{}': {}", p, e)))?
                .no_proxy(no_proxy);
            builder = builder.proxy(proxy);
        }

        builder
            .build()
            .map_err(|e| AceError::Internal(format!("Failed to build HF HTTP client: {}", e)))
    }

    fn hf_endpoint() -> String {
        std::env::var("HF_ENDPOINT")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://huggingface.co".to_string())
    }

    fn fetch_hf_file(
        client: &reqwest::Client,
        endpoint: &str,
        model_id: &str,
        rel_path: &str,
        cache_dir: &Path,
    ) -> AceResult<Option<PathBuf>> {
        let dst = cache_dir.join(rel_path);
        if dst.is_file() && std::fs::metadata(&dst).map(|m| m.len() > 0).unwrap_or(false) {
            return Ok(Some(dst));
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let url = format!("{}/{}/resolve/main/{}", endpoint, model_id, rel_path);
        let token = std::env::var("HF_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let client = client.clone();
        let part_name = format!(
            "{}.part.{}",
            dst.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("download"),
            std::process::id()
        );
        let part = dst.with_file_name(part_name);
        let part_clone = part.clone();

        tracing::info!(url = %url, dst = %dst.display(), "Downloading ONNX model artifact");
        let status_res: AceResult<bool> = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| AceError::Internal(format!("Tokio runtime init failed: {}", e)))?;
            rt.block_on(async move {
                let mut req = client.get(&url);
                if let Some(tok) = token {
                    req = req.bearer_auth(tok);
                }
                let mut resp = req.send().await.map_err(|e| {
                    AceError::Internal(format!("Request failed for '{}': {}", url, e))
                })?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(false);
                }
                if !resp.status().is_success() {
                    return Err(AceError::Internal(format!(
                        "HTTP {} while fetching '{}'",
                        resp.status(),
                        url
                    )));
                }
                let mut file = tokio::fs::File::create(&part_clone).await?;
                use tokio::io::AsyncWriteExt;
                while let Some(chunk) = resp.chunk().await.map_err(|e| {
                    AceError::Internal(format!("Stream error for '{}': {}", url, e))
                })? {
                    file.write_all(&chunk).await?;
                }
                file.flush().await?;
                Ok(true)
            })
        })
        .join()
        .map_err(|_| AceError::Internal("HF download thread panicked".to_string()))?;

        let ok = match status_res {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
        };
        if !ok {
            let _ = std::fs::remove_file(&part);
            return Ok(None);
        }
        std::fs::rename(&part, &dst)?;
        Ok(Some(dst))
    }

    pub(super) fn build_position_ids(mask: &[i64], batch_size: usize, seq_len: usize) -> Vec<i64> {
        let mut pos_ids = Vec::with_capacity(batch_size * seq_len);
        for b in 0..batch_size {
            let mut pos = 0i64;
            for s in 0..seq_len {
                if mask[b * seq_len + s] > 0 {
                    pos_ids.push(pos);
                    pos += 1;
                } else {
                    pos_ids.push(0);
                }
            }
        }
        pos_ids
    }

    pub(super) fn resolve_onnx_files(model_id: &str) -> AceResult<OnnxModelFiles> {
        let local_dir = Path::new(model_id);
        if local_dir.is_dir() {
            let tokenizer = local_dir.join("tokenizer.json");
            if !tokenizer.exists() {
                return Err(AceError::Internal(format!(
                    "Local ONNX model directory '{}' missing tokenizer.json",
                    local_dir.display()
                )));
            }
            let explicit_file = std::env::var("LOCAL_ACE_ONNX_MODEL_FILE")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let model = if let Some(rel) = explicit_file {
                let candidate = local_dir.join(&rel);
                if !candidate.exists() {
                    return Err(AceError::Internal(format!(
                        "LOCAL_ACE_ONNX_MODEL_FILE '{}' not found under '{}'",
                        rel,
                        local_dir.display()
                    )));
                }
                candidate
            } else {
                let rten_only = cfg!(all(
                    feature = "local-rten",
                    not(any(feature = "local-candle", feature = "local-onnx"))
                ));
                let model_candidates: &[&str] = if rten_only {
                    &[
                        "model_quantized.onnx",
                        "model.onnx",
                        "onnx/model_quantized.onnx",
                        "onnx/model.onnx",
                    ]
                } else {
                    &[
                        "model_quantized.onnx",
                        "model.onnx",
                        "onnx/model_quantized.onnx",
                        "onnx/model.onnx",
                        "model_fp16.onnx",
                        "onnx/model_fp16.onnx",
                    ]
                };
                model_candidates
                    .iter()
                    .map(|rel| local_dir.join(rel))
                    .find(|p| p.exists())
                    .ok_or_else(|| {
                        if rten_only {
                            AceError::Internal(format!(
                                "Local ONNX model directory '{}' missing model_quantized.onnx or model.onnx (RTen CPU does not support fp16 weights)",
                                local_dir.display()
                            ))
                        } else {
                            AceError::Internal(format!(
                                "Local ONNX model directory '{}' missing model_quantized.onnx, model_fp16.onnx or model.onnx",
                                local_dir.display()
                            ))
                        }
                    })?
            };
            let data = external_data_path(&model).filter(|p| p.exists());
            let config = local_dir.join("config.json");
            return Ok(OnnxModelFiles {
                tokenizer,
                model,
                data,
                config: config.exists().then_some(config),
            });
        }

        let cache_dir = resolve_model_cache_dir(model_id);
        std::fs::create_dir_all(&cache_dir)?;
        let client = build_hf_http_client()?;
        let endpoint = hf_endpoint();

        let tokenizer = fetch_hf_file(&client, &endpoint, model_id, "tokenizer.json", &cache_dir)?
            .ok_or_else(|| {
                AceError::Internal(format!(
                    "Model '{}' is missing tokenizer.json at {}",
                    model_id, endpoint
                ))
            })?;
        let config = fetch_hf_file(&client, &endpoint, model_id, "config.json", &cache_dir)?;
        let rten_only = cfg!(all(
            feature = "local-rten",
            not(any(feature = "local-candle", feature = "local-onnx"))
        ));
        let model_candidates: &[&str] = if rten_only {
            &[
                "onnx/model_quantized.onnx",
                "model_quantized.onnx",
                "onnx/model.onnx",
                "model.onnx",
            ]
        } else {
            &[
                "onnx/model_quantized.onnx",
                "model_quantized.onnx",
                "onnx/model.onnx",
                "model.onnx",
                "onnx/model_fp16.onnx",
                "model_fp16.onnx",
            ]
        };
        let mut found_model: Option<(&str, PathBuf)> = None;
        for name in model_candidates {
            if let Some(path) = fetch_hf_file(&client, &endpoint, model_id, name, &cache_dir)? {
                found_model = Some((name, path));
                break;
            }
        }
        let (candidate_name, model) = found_model.ok_or_else(|| {
            AceError::Internal(format!(
                "Failed to fetch ONNX weights (model_quantized.onnx / model.onnx) for '{}' from {}",
                model_id, endpoint
            ))
        })?;
        let ext_repo_name = external_data_repo_name(candidate_name);
        let data = fetch_hf_file(&client, &endpoint, model_id, &ext_repo_name, &cache_dir)?;

        Ok(OnnxModelFiles {
            tokenizer,
            model,
            data,
            config,
        })
    }
}

#[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
mod onnx_impl {
    use super::{
        onnx_common::{
            build_position_ids, env_usize_positive, plan_length_sorted_microbatches,
            resolve_onnx_files, resolve_onnx_max_seq_len, DEFAULT_ONNX_BATCH_SIZE,
            DEFAULT_ONNX_MAX_BATCH_TOKENS,
        },
        pool_and_normalize, resolve_pooling_strategy, LocalEmbedder, PoolingStrategy,
    };
    use ace_core::config::EmbeddingConfig;
    use ace_core::error::{AceError, AceResult};
    use ort::environment::Environment;
    use ort::session::Session;
    use ort::value::Tensor;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use tokenizers::{Tokenizer, TruncationParams};

    /// Minimum plausible size for a real ONNX Runtime shared library on Windows.
    /// Windows ships a ~2.8 KB inbox WinML stub at `C:\Windows\System32\onnxruntime.dll`
    /// that does not export `OrtGetApiBase` and would otherwise panic inside `ort`.
    const MIN_VALID_ORT_DLL_BYTES: u64 = 64 * 1024;

    static ORT_ENV: OnceLock<Environment> = OnceLock::new();

    pub(super) fn is_windows_ort_stub(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        meta.is_file() && meta.len() < MIN_VALID_ORT_DLL_BYTES
    }

    pub(super) fn resolve_ort_dylib_path() -> AceResult<Option<PathBuf>> {
        if let Ok(raw) = std::env::var("ORT_DYLIB_PATH") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if !p.is_file() {
                    return Err(AceError::Internal(format!(
                        "ORT_DYLIB_PATH='{}' does not exist or is not a file. \
                         Point ORT_DYLIB_PATH to a valid onnxruntime shared library (v1.17+ / API v17+).",
                        p.display()
                    )));
                }
                if cfg!(windows) && is_windows_ort_stub(&p) {
                    return Err(AceError::Internal(format!(
                        "ORT_DYLIB_PATH='{}' looks like a Windows inbox stub (< 64 KB) without OrtGetApiBase. \
                         Point ORT_DYLIB_PATH to a full ONNX Runtime DLL (v1.17+ / API v17+).",
                        p.display()
                    )));
                }
                return Ok(Some(p));
            }
        }

        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let beside_exe = dir.join("onnxruntime.dll");
                    if beside_exe.is_file() && !is_windows_ort_stub(&beside_exe) {
                        return Ok(Some(beside_exe));
                    }
                }
            }

            let mut stub_hit: Option<PathBuf> = None;
            if let Some(path_os) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path_os) {
                    let candidate = dir.join("onnxruntime.dll");
                    if candidate.is_file() {
                        if is_windows_ort_stub(&candidate) {
                            stub_hit.get_or_insert(candidate);
                        } else {
                            return Ok(Some(candidate));
                        }
                    }
                }
            }

            let sys32 = std::env::var_os("SystemRoot")
                .map(|r| PathBuf::from(r).join("System32").join("onnxruntime.dll"))
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\onnxruntime.dll"));
            if stub_hit.is_none() && is_windows_ort_stub(&sys32) {
                stub_hit = Some(sys32);
            }

            if let Some(stub) = stub_hit {
                let sz = std::fs::metadata(&stub).map(|m| m.len()).unwrap_or(0);
                return Err(AceError::Internal(format!(
                    "Cannot initialize local-onnx: default DLL search would load Windows stub '{}' ({} bytes), \
                     which does not export OrtGetApiBase. Set ORT_DYLIB_PATH to a full onnxruntime.dll \
                     (v1.17+ / API v17+) or place onnxruntime.dll next to the executable.",
                    stub.display(),
                    sz
                )));
            }
        }

        Ok(None)
    }

    fn get_or_init_ort_env(dylib_path: Option<&Path>) -> AceResult<Environment> {
        if let Some(env) = ORT_ENV.get() {
            return Ok(env.clone());
        }
        let builder = match dylib_path {
            Some(p) => ort::init_from(p).map_err(|e| {
                AceError::Internal(format!(
                    "Failed to load ONNX Runtime dylib '{}': {}",
                    p.display(),
                    e
                ))
            })?,
            None => ort::init(),
        };
        let env = builder
            .with_name("local-ace")
            .build()
            .map_err(|e| AceError::Internal(format!("ORT env init failed: {}", e)))?;
        let _ = ORT_ENV.set(env.clone());
        Ok(env)
    }

    #[cfg(any(feature = "local-onnx-cuda", test))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum CudaArenaMode {
        SameAsRequested,
        NextPowerOfTwo,
    }

    #[cfg(feature = "local-onnx-cuda")]
    impl CudaArenaMode {
        pub(super) fn as_str(self) -> &'static str {
            match self {
                Self::SameAsRequested => "same_as_requested",
                Self::NextPowerOfTwo => "next_power_of_two",
            }
        }
    }

    #[cfg(any(feature = "local-onnx-cuda", test))]
    pub(super) fn parse_cuda_mem_limit_mb(raw: Option<&str>) -> Option<usize> {
        raw.map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&mb| mb > 0)
    }

    #[cfg(any(feature = "local-onnx-cuda", test))]
    pub(super) fn parse_cuda_arena_strategy(raw: Option<&str>) -> CudaArenaMode {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("next_power_of_two" | "power_of_two" | "pow2" | "next") => {
                CudaArenaMode::NextPowerOfTwo
            }
            _ => CudaArenaMode::SameAsRequested,
        }
    }

    #[cfg(feature = "local-onnx-cuda")]
    fn configure_cuda_ep(
        builder: ort::session::builder::SessionBuilder,
        dylib_path: Option<&Path>,
    ) -> AceResult<(ort::session::builder::SessionBuilder, &'static str)> {
        let device_pref = std::env::var("LOCAL_ACE_ONNX_DEVICE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if device_pref == "cpu" {
            tracing::info!("LOCAL_ACE_ONNX_DEVICE=cpu; using CPUExecutionProvider");
            return Ok((builder, "CPUExecutionProvider"));
        }

        if let Some(dir) = dylib_path.and_then(|p| p.parent()) {
            if let Err(e) = ort::ep::cuda::preload_dylibs(Some(dir), Some(dir)) {
                tracing::debug!(
                    dir = %dir.display(),
                    "Co-located CUDA/cuDNN preload skipped or incomplete: {}",
                    e
                );
            }
        }

        let device_id = std::env::var("LOCAL_ACE_ONNX_CUDA_DEVICE_ID")
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(0);
        let mem_limit_mb = parse_cuda_mem_limit_mb(
            std::env::var("LOCAL_ACE_ONNX_CUDA_MEM_LIMIT_MB").ok().as_deref(),
        );
        let arena_mode = parse_cuda_arena_strategy(
            std::env::var("LOCAL_ACE_ONNX_CUDA_ARENA_STRATEGY").ok().as_deref(),
        );
        let arena_strategy = match arena_mode {
            CudaArenaMode::SameAsRequested => ort::ep::ArenaExtendStrategy::SameAsRequested,
            CudaArenaMode::NextPowerOfTwo => ort::ep::ArenaExtendStrategy::NextPowerOfTwo,
        };
        let mut cuda_builder = ort::ep::CUDA::default()
            .with_device_id(device_id)
            .with_arena_extend_strategy(arena_strategy);
        if let Some(mb) = mem_limit_mb {
            cuda_builder = cuda_builder.with_memory_limit(mb.saturating_mul(1024 * 1024));
        }
        let cuda_ep = cuda_builder.build();
        let mut builder = builder;
        match cuda_ep.register(&mut builder) {
            Ok(()) => {
                tracing::info!(
                    device_id,
                    arena_strategy = arena_mode.as_str(),
                    mem_limit_mb = ?mem_limit_mb,
                    "Registered CUDAExecutionProvider for local-onnx"
                );
                Ok((builder, "CUDAExecutionProvider"))
            }
            Err(e) if device_pref == "cuda" => Err(AceError::Internal(format!(
                "CUDAExecutionProvider requested via LOCAL_ACE_ONNX_DEVICE=cuda but failed to register: {}",
                e
            ))),
            Err(e) => {
                tracing::warn!(
                    "CUDAExecutionProvider unavailable ({}); falling back to CPUExecutionProvider",
                    e
                );
                Ok((builder, "CPUExecutionProvider"))
            }
        }
    }

    #[cfg(feature = "local-onnx-coreml")]
    fn configure_coreml_ep(
        mut builder: ort::session::builder::SessionBuilder,
    ) -> AceResult<(ort::session::builder::SessionBuilder, &'static str)> {
        let device_pref = std::env::var("LOCAL_ACE_ONNX_DEVICE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if device_pref == "cpu" {
            tracing::info!("LOCAL_ACE_ONNX_DEVICE=cpu; using CPUExecutionProvider");
            return Ok((builder, "CPUExecutionProvider"));
        }
        let ep = ort::ep::CoreML::default()
            .with_subgraphs(true)
            .build();
        match ep.register(&mut builder) {
            Ok(()) => {
                tracing::info!("Registered CoreMLExecutionProvider for local-onnx");
                Ok((builder, "CoreMLExecutionProvider"))
            }
            Err(e) if device_pref == "coreml" => Err(AceError::Internal(format!(
                "CoreMLExecutionProvider requested via LOCAL_ACE_ONNX_DEVICE=coreml but failed to register: {}",
                e
            ))),
            Err(e) => {
                tracing::warn!(
                    "CoreMLExecutionProvider unavailable ({}); falling back to CPUExecutionProvider",
                    e
                );
                Ok((builder, "CPUExecutionProvider"))
            }
        }
    }

    pub(super) struct OnnxBackend {
        session: Mutex<Session>,
        tokenizer: Tokenizer,
        has_token_type_ids: bool,
        has_position_ids: bool,
        pooling: PoolingStrategy,
        mrl_dim: usize,
        effective_dim: usize,
        pad_id: i64,
        max_batch_size: usize,
        max_batch_tokens: usize,
    }

    pub(super) fn load(cfg: &EmbeddingConfig) -> AceResult<LocalEmbedder> {
        let dylib_path = resolve_ort_dylib_path()?;
        let model_id = if cfg.model.trim().is_empty() {
            "BAAI/bge-small-zh-v1.5"
        } else {
            cfg.model.as_str()
        };
        let files = resolve_onnx_files(model_id)?;

        let (hidden_size, config_max_pos, model_type, config_pad_id) = files
            .config
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|v| {
                let h = v
                    .get("hidden_size")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(512) as usize;
                let m = v
                    .get("max_position_embeddings")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(512) as usize;
                let mt = v
                    .get("model_type")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let pad = v.get("pad_token_id").and_then(|x| x.as_i64());
                (h, m, mt, pad)
            })
            .unwrap_or((512, 512, None, None));

        let max_len = resolve_onnx_max_seq_len(
            config_max_pos,
            env_usize_positive("LOCAL_ACE_ONNX_MAX_SEQ_LEN"),
        );
        let max_batch_size =
            env_usize_positive("LOCAL_ACE_ONNX_BATCH_SIZE").unwrap_or(DEFAULT_ONNX_BATCH_SIZE);
        let max_batch_tokens = env_usize_positive("LOCAL_ACE_ONNX_MAX_BATCH_TOKENS")
            .unwrap_or(DEFAULT_ONNX_MAX_BATCH_TOKENS);

        let pooling = resolve_pooling_strategy(&cfg.pooling, model_id, model_type.as_deref());
        let mrl_dim = if cfg.dimensions > 0 && cfg.dimensions < hidden_size {
            cfg.dimensions
        } else {
            0
        };
        let effective_dim = if mrl_dim > 0 { mrl_dim } else { hidden_size };

        let mut tokenizer = Tokenizer::from_file(&files.tokenizer)
            .map_err(|e| AceError::Internal(format!("Invalid tokenizer.json: {}", e)))?;
        let pad_id = config_pad_id
            .or_else(|| tokenizer.get_padding().map(|p| p.pad_id as i64))
            .unwrap_or(0);
        // Encode without global padding so we can bucket by exact token length per micro-batch.
        tokenizer.with_padding(None);
        let _ = tokenizer.with_truncation(Some(TruncationParams {
            max_length: max_len,
            ..Default::default()
        }));

        let env = get_or_init_ort_env(dylib_path.as_deref())?;
        let mut builder = Session::builder(&env)
            .map_err(|e| AceError::Internal(format!("ORT session builder failed: {}", e)))?;
        builder = builder
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3)
            .map_err(|e| AceError::Internal(format!("ORT optimization level failed: {}", e)))?;
        if let Some(intra_threads) = env_usize_positive("LOCAL_ACE_ONNX_INTRA_THREADS") {
            builder = builder
                .with_intra_threads(intra_threads)
                .map_err(|e| AceError::Internal(format!("ORT intra_threads failed: {}", e)))?;
        }
        builder = builder
            .with_inter_threads(1)
            .map_err(|e| AceError::Internal(format!("ORT inter_threads failed: {}", e)))?;
        #[cfg(feature = "local-onnx-cuda")]
        let (mut builder, active_ep) = configure_cuda_ep(builder, dylib_path.as_deref())?;
        #[cfg(all(feature = "local-onnx-coreml", not(feature = "local-onnx-cuda")))]
        let (mut builder, active_ep) = configure_coreml_ep(builder)?;
        #[cfg(not(any(feature = "local-onnx-cuda", feature = "local-onnx-coreml")))]
        let (mut builder, active_ep) = (builder, "CPUExecutionProvider");

        tracing::info!(
            model = %files.model.display(),
            external_data = ?files.data.as_ref().map(|p| p.display().to_string()),
            dylib = ?dylib_path.as_ref().map(|p| p.display().to_string()),
            ep = active_ep,
            max_seq_len = max_len,
            max_batch_size,
            max_batch_tokens,
            "Loading local ONNX embedding model"
        );
        let session = builder
            .commit_from_file(&files.model)
            .map_err(|e| AceError::Internal(format!("ORT model load failed: {}", e)))?;
        let has_token_type_ids = session.inputs().iter().any(|i| i.name() == "token_type_ids");
        let has_position_ids = session.inputs().iter().any(|i| i.name() == "position_ids");

        Ok(LocalEmbedder {
            model_id: model_id.to_string(),
            dim: effective_dim,
            inner: OnnxBackend {
                session: Mutex::new(session),
                tokenizer,
                has_token_type_ids,
                has_position_ids,
                pooling,
                mrl_dim,
                effective_dim,
                pad_id,
                max_batch_size,
                max_batch_tokens,
            },
        })
    }

    impl OnnxBackend {
        fn run_microbatch(
            &self,
            session: &mut Session,
            encodings: &[tokenizers::Encoding],
            indices: &[usize],
        ) -> AceResult<Vec<Vec<f32>>> {
            let batch_size = indices.len();
            let seq_len = indices
                .iter()
                .map(|&i| encodings[i].len())
                .max()
                .unwrap_or(0);
            if batch_size == 0 {
                return Ok(Vec::new());
            }
            if seq_len == 0 {
                return Ok(vec![vec![0.0f32; self.effective_dim]; batch_size]);
            }

            let mut ids = Vec::with_capacity(batch_size * seq_len);
            let mut mask = Vec::with_capacity(batch_size * seq_len);
            let mut type_ids = Vec::with_capacity(batch_size * seq_len);
            for &idx in indices {
                let enc = &encodings[idx];
                let enc_ids = enc.get_ids();
                let enc_mask = enc.get_attention_mask();
                let enc_types = enc.get_type_ids();
                let pad = seq_len.saturating_sub(enc_ids.len());

                ids.extend(enc_ids.iter().map(|&x| x as i64));
                ids.extend(std::iter::repeat_n(self.pad_id, pad));

                mask.extend(enc_mask.iter().map(|&x| x as i64));
                mask.extend(std::iter::repeat_n(0i64, pad));

                if self.has_token_type_ids {
                    type_ids.extend(enc_types.iter().map(|&x| x as i64));
                    type_ids.extend(std::iter::repeat_n(0i64, pad));
                }
            }

            let ids_tensor = Tensor::from_array(([batch_size, seq_len], ids))
                .map_err(|e| AceError::Internal(format!("input_ids tensor error: {}", e)))?;
            let mask_tensor = Tensor::from_array(([batch_size, seq_len], mask.clone()))
                .map_err(|e| AceError::Internal(format!("attention_mask tensor error: {}", e)))?;

            let mut session_inputs = ort::inputs![
                "input_ids" => ids_tensor,
                "attention_mask" => mask_tensor,
            ];
            if self.has_token_type_ids {
                let type_tensor = Tensor::from_array(([batch_size, seq_len], type_ids))
                    .map_err(|e| AceError::Internal(format!("token_type_ids tensor error: {}", e)))?;
                session_inputs.push(("token_type_ids".into(), type_tensor.into()));
            }
            if self.has_position_ids {
                let pos_ids = build_position_ids(&mask, batch_size, seq_len);
                let pos_tensor = Tensor::from_array(([batch_size, seq_len], pos_ids))
                    .map_err(|e| AceError::Internal(format!("position_ids tensor error: {}", e)))?;
                session_inputs.push(("position_ids".into(), pos_tensor.into()));
            }

            let outputs = session
                .run(session_inputs)
                .map_err(|e| AceError::Internal(format!("ORT run failed: {}", e)))?;

            let (shape, data_cow): (Vec<i64>, std::borrow::Cow<'_, [f32]>) =
                match outputs[0].try_extract_tensor::<f32>() {
                    Ok((shape, slice)) => (shape.to_vec(), std::borrow::Cow::Borrowed(slice)),
                    Err(f32_err) => match outputs[0].try_extract_tensor::<half::f16>() {
                        Ok((shape, slice)) => {
                            let converted: Vec<f32> = slice.iter().map(|v| v.to_f32()).collect();
                            (shape.to_vec(), std::borrow::Cow::Owned(converted))
                        }
                        Err(f16_err) => {
                            return Err(AceError::Internal(format!(
                                "ORT output extract failed (f32: {}; f16: {})",
                                f32_err, f16_err
                            )));
                        }
                    },
                };
            if shape.len() != 3 || shape[0] as usize != batch_size || shape[1] as usize != seq_len {
                return Err(AceError::Internal(format!(
                    "Unexpected ONNX output shape: {:?}",
                    shape
                )));
            }
            let hidden_dim = shape[2] as usize;
            Ok(pool_and_normalize(
                &data_cow,
                &mask,
                batch_size,
                seq_len,
                hidden_dim,
                self.pooling,
                self.mrl_dim,
            ))
        }

        pub(super) fn embed_batch(&self, texts: &[String]) -> AceResult<Vec<Vec<f32>>> {
            let inputs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
            let encodings = self
                .tokenizer
                .encode_batch(inputs, true)
                .map_err(|e| AceError::Internal(format!("Tokenization failed: {}", e)))?;

            if encodings.is_empty() {
                return Ok(Vec::new());
            }

            let lengths: Vec<usize> = encodings.iter().map(|e| e.len()).collect();
            let microbatches = plan_length_sorted_microbatches(
                &lengths,
                self.max_batch_size,
                self.max_batch_tokens,
            );

            let mut ordered = vec![Vec::new(); encodings.len()];
            let mut session = self
                .session
                .lock()
                .map_err(|_| AceError::Internal("ORT session lock poisoned".into()))?;
            for mb in &microbatches {
                let vecs = self.run_microbatch(&mut session, &encodings, mb)?;
                for (&orig_idx, vec) in mb.iter().zip(vecs) {
                    ordered[orig_idx] = vec;
                }
            }
            Ok(ordered)
        }
    }
}

/// Pure-Rust CPU embedding backend backed by the RTen runtime. Loads the same `.onnx`
/// model files as the ORT backend (including external-data weights) but links no C/C++
/// inference library, so the binary stays self-contained on every platform.
#[cfg(all(
    feature = "local-rten",
    not(any(feature = "local-candle", feature = "local-onnx"))
))]
mod rten_impl {
    use super::{
        onnx_common::{
            build_position_ids, env_usize_positive, plan_length_sorted_microbatches,
            resolve_onnx_files, resolve_onnx_max_seq_len, DEFAULT_ONNX_BATCH_SIZE,
            DEFAULT_ONNX_MAX_BATCH_TOKENS,
        },
        pool_and_normalize, resolve_pooling_strategy, LocalEmbedder, PoolingStrategy,
    };
    use ace_core::config::EmbeddingConfig;
    use ace_core::error::{AceError, AceResult};
    use rten::{Model, NodeId, ValueView};
    use tokenizers::{Tokenizer, TruncationParams};

    /// RTen 0.28 exhibits cross-sample hidden-state drift on causal decoder graphs
    /// (e.g. Qwen3 / F2LLM-v2 with LastToken pooling) when batch_size > 1, causing
    /// batched index vectors to diverge from single-query vectors. Default to batch_size = 1
    /// for causal/LastToken models while keeping batching for Mean-pooled encoders.
    pub(super) fn resolve_rten_max_batch_size(
        pooling: PoolingStrategy,
        model_id: &str,
        model_type: Option<&str>,
        env_override: Option<usize>,
    ) -> usize {
        if let Some(bs) = env_override {
            return bs;
        }
        let id_lc = model_id.to_ascii_lowercase();
        let ty_lc = model_type.unwrap_or_default().to_ascii_lowercase();
        let is_causal_decoder = matches!(pooling, PoolingStrategy::LastToken)
            || id_lc.contains("f2llm")
            || id_lc.contains("qwen")
            || ty_lc.starts_with("qwen")
            || ty_lc.starts_with("llama")
            || ty_lc.starts_with("mistral")
            || ty_lc.starts_with("gemma");
        if is_causal_decoder {
            1
        } else {
            DEFAULT_ONNX_BATCH_SIZE
        }
    }

    pub(super) struct RtenBackend {
        model: Model,
        tokenizer: Tokenizer,
        input_ids: NodeId,
        attention_mask: NodeId,
        token_type_ids: Option<NodeId>,
        position_ids: Option<NodeId>,
        output: NodeId,
        pooling: PoolingStrategy,
        mrl_dim: usize,
        effective_dim: usize,
        pad_id: i64,
        max_batch_size: usize,
        max_batch_tokens: usize,
    }

    pub(super) fn load(cfg: &EmbeddingConfig) -> AceResult<LocalEmbedder> {
        let model_id = if cfg.model.trim().is_empty() {
            "BAAI/bge-small-zh-v1.5"
        } else {
            cfg.model.as_str()
        };
        let files = resolve_onnx_files(model_id)?;

        let (hidden_size, config_max_pos, model_type, config_pad_id) = files
            .config
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|v| {
                let h = v
                    .get("hidden_size")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(512) as usize;
                let m = v
                    .get("max_position_embeddings")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(512) as usize;
                let mt = v
                    .get("model_type")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let pad = v.get("pad_token_id").and_then(|x| x.as_i64());
                (h, m, mt, pad)
            })
            .unwrap_or((512, 512, None, None));

        let max_len = resolve_onnx_max_seq_len(
            config_max_pos,
            env_usize_positive("LOCAL_ACE_ONNX_MAX_SEQ_LEN"),
        );
        let max_batch_tokens = env_usize_positive("LOCAL_ACE_ONNX_MAX_BATCH_TOKENS")
            .unwrap_or(DEFAULT_ONNX_MAX_BATCH_TOKENS);

        let pooling = resolve_pooling_strategy(&cfg.pooling, model_id, model_type.as_deref());
        let max_batch_size = resolve_rten_max_batch_size(
            pooling,
            model_id,
            model_type.as_deref(),
            env_usize_positive("LOCAL_ACE_ONNX_BATCH_SIZE"),
        );
        let mrl_dim = if cfg.dimensions > 0 && cfg.dimensions < hidden_size {
            cfg.dimensions
        } else {
            0
        };
        let effective_dim = if mrl_dim > 0 { mrl_dim } else { hidden_size };

        let mut tokenizer = Tokenizer::from_file(&files.tokenizer)
            .map_err(|e| AceError::Internal(format!("Invalid tokenizer.json: {}", e)))?;
        let pad_id = config_pad_id
            .or_else(|| tokenizer.get_padding().map(|p| p.pad_id as i64))
            .unwrap_or(0);
        // Encode without global padding so we can bucket by exact token length per micro-batch.
        tokenizer.with_padding(None);
        let _ = tokenizer.with_truncation(Some(TruncationParams {
            max_length: max_len,
            ..Default::default()
        }));

        tracing::info!(
            model = %files.model.display(),
            external_data = ?files.data.as_ref().map(|p| p.display().to_string()),
            max_seq_len = max_len,
            max_batch_size,
            max_batch_tokens,
            "Loading local RTen (pure-Rust CPU) embedding model"
        );
        let model = Model::load_file(&files.model).map_err(|e| {
            AceError::Internal(format!(
                "RTen model load failed for '{}': {} (RTen supports f32 and i8/u8 quantized \
                 ONNX models; fp16 weights are not supported on CPU)",
                files.model.display(),
                e
            ))
        })?;

        let input_ids = model.node_id("input_ids").map_err(|e| {
            AceError::Internal(format!("RTen model missing input 'input_ids': {}", e))
        })?;
        let attention_mask = model.node_id("attention_mask").map_err(|e| {
            AceError::Internal(format!(
                "RTen model missing input 'attention_mask': {}",
                e
            ))
        })?;
        let token_type_ids = model.find_node("token_type_ids");
        let position_ids = model.find_node("position_ids");
        let output = model
            .find_node("last_hidden_state")
            .or_else(|| model.find_node("logits"))
            .map(Ok)
            .unwrap_or_else(|| {
                model
                    .output_ids()
                    .first()
                    .copied()
                    .ok_or_else(|| AceError::Internal("RTen model exposes no outputs".into()))
            })?;

        Ok(LocalEmbedder {
            model_id: model_id.to_string(),
            dim: effective_dim,
            inner: RtenBackend {
                model,
                tokenizer,
                input_ids,
                attention_mask,
                token_type_ids,
                position_ids,
                output,
                pooling,
                mrl_dim,
                effective_dim,
                pad_id,
                max_batch_size,
                max_batch_tokens,
            },
        })
    }

    impl RtenBackend {
        /// RTen expects `i32` inputs where ONNX models declare `i64` (token IDs, masks),
        /// so every index buffer is narrowed before the run.
        fn run_microbatch(
            &self,
            encodings: &[tokenizers::Encoding],
            indices: &[usize],
        ) -> AceResult<Vec<Vec<f32>>> {
            let batch_size = indices.len();
            let seq_len = indices
                .iter()
                .map(|&i| encodings[i].len())
                .max()
                .unwrap_or(0);
            if batch_size == 0 {
                return Ok(Vec::new());
            }
            if seq_len == 0 {
                return Ok(vec![vec![0.0f32; self.effective_dim]; batch_size]);
            }

            let mut ids = Vec::with_capacity(batch_size * seq_len);
            let mut mask = Vec::with_capacity(batch_size * seq_len);
            let mut mask64 = Vec::with_capacity(batch_size * seq_len);
            let mut type_ids = Vec::with_capacity(batch_size * seq_len);
            for &idx in indices {
                let enc = &encodings[idx];
                let enc_ids = enc.get_ids();
                let enc_mask = enc.get_attention_mask();
                let enc_types = enc.get_type_ids();
                let pad = seq_len.saturating_sub(enc_ids.len());

                ids.extend(enc_ids.iter().map(|&x| x as i32));
                ids.extend(std::iter::repeat_n(self.pad_id as i32, pad));

                mask.extend(enc_mask.iter().map(|&x| x as i32));
                mask.extend(std::iter::repeat_n(0i32, pad));
                mask64.extend(enc_mask.iter().map(|&x| x as i64));
                mask64.extend(std::iter::repeat_n(0i64, pad));

                if self.token_type_ids.is_some() {
                    type_ids.extend(enc_types.iter().map(|&x| x as i32));
                    type_ids.extend(std::iter::repeat_n(0i32, pad));
                }
            }

            let pos_ids32: Vec<i32> = if self.position_ids.is_some() {
                build_position_ids(&mask64, batch_size, seq_len)
                    .into_iter()
                    .map(|x| x as i32)
                    .collect()
            } else {
                Vec::new()
            };

            let ids_view = ValueView::from_shape([batch_size, seq_len], &ids)
                .map_err(|e| AceError::Internal(format!("input_ids tensor error: {}", e)))?;
            let mask_view = ValueView::from_shape([batch_size, seq_len], &mask)
                .map_err(|e| AceError::Internal(format!("attention_mask tensor error: {}", e)))?;

            let mut inputs = vec![
                (self.input_ids, ids_view.into()),
                (self.attention_mask, mask_view.into()),
            ];
            if let Some(tt_node) = self.token_type_ids {
                let type_view = ValueView::from_shape([batch_size, seq_len], &type_ids)
                    .map_err(|e| AceError::Internal(format!("token_type_ids tensor error: {}", e)))?;
                inputs.push((tt_node, type_view.into()));
            }
            if let Some(pos_node) = self.position_ids {
                let pos_view = ValueView::from_shape([batch_size, seq_len], &pos_ids32)
                    .map_err(|e| AceError::Internal(format!("position_ids tensor error: {}", e)))?;
                inputs.push((pos_node, pos_view.into()));
            }

            let [hidden] = self
                .model
                .run_n(inputs, [self.output], None)
                .map_err(|e| AceError::Internal(format!("RTen run failed: {}", e)))?;
            let (shape, data) = hidden
                .into_shape_vec::<f32, 3>()
                .map_err(|e| AceError::Internal(format!("RTen output extract failed: {}", e)))?;
            if shape[0] != batch_size || shape[1] != seq_len {
                return Err(AceError::Internal(format!(
                    "Unexpected RTen output shape: {:?}",
                    shape
                )));
            }
            let hidden_dim = shape[2];
            Ok(pool_and_normalize(
                &data,
                &mask64,
                batch_size,
                seq_len,
                hidden_dim,
                self.pooling,
                self.mrl_dim,
            ))
        }

        pub(super) fn embed_batch(&self, texts: &[String]) -> AceResult<Vec<Vec<f32>>> {
            let inputs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
            let encodings = self
                .tokenizer
                .encode_batch(inputs, true)
                .map_err(|e| AceError::Internal(format!("Tokenization failed: {}", e)))?;

            if encodings.is_empty() {
                return Ok(Vec::new());
            }

            let lengths: Vec<usize> = encodings.iter().map(|e| e.len()).collect();
            let microbatches = plan_length_sorted_microbatches(
                &lengths,
                self.max_batch_size,
                self.max_batch_tokens,
            );

            let mut ordered = vec![Vec::new(); encodings.len()];
            for mb in &microbatches {
                let vecs = self.run_microbatch(&encodings, mb)?;
                for (&orig_idx, vec) in mb.iter().zip(vecs) {
                    ordered[orig_idx] = vec;
                }
            }
            Ok(ordered)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_model_cache_dir_sanitizes_repo_id() {
        let dir = resolve_model_cache_dir("BAAI/bge-small-zh-v1.5");
        let name = dir.file_name().unwrap().to_string_lossy();
        assert_eq!(name, "BAAI_bge-small-zh-v1.5");
    }

    #[test]
    fn test_resolve_pooling_strategy_auto_and_explicit() {
        assert_eq!(
            resolve_pooling_strategy("auto", "codefuse-ai/F2LLM-v2-0.6B", Some("qwen3")),
            PoolingStrategy::LastToken
        );
        assert_eq!(
            resolve_pooling_strategy("auto", "BAAI/bge-small-zh-v1.5", Some("bert")),
            PoolingStrategy::Mean
        );
        assert_eq!(
            resolve_pooling_strategy("last_token", "BAAI/bge-small-zh-v1.5", Some("bert")),
            PoolingStrategy::LastToken
        );
        assert_eq!(
            resolve_pooling_strategy("mean", "codefuse-ai/F2LLM-v2-0.6B", Some("qwen3")),
            PoolingStrategy::Mean
        );
    }

    #[test]
    fn test_pool_and_normalize_last_token_and_mrl_truncation() {
        // batch=1, seq=3, hidden_dim=4; token 2 is padded (mask=0), so last valid token is index 1: [3, 4, 10, 20]
        let data = vec![
            1.0, 0.0, 0.0, 0.0,
            3.0, 4.0, 10.0, 20.0,
            9.0, 9.0, 9.0, 9.0,
        ];
        let mask = vec![1, 1, 0];
        let out = pool_and_normalize(&data, &mask, 1, 3, 4, PoolingStrategy::LastToken, 2);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 2);
        assert!((out[0][0] - 0.6).abs() < 1e-5);
        assert!((out[0][1] - 0.8).abs() < 1e-5);
    }

    #[cfg(any(feature = "local-onnx", feature = "local-rten"))]
    #[test]
    fn test_onnx_external_data_resolution_and_position_ids() {
        assert_eq!(
            onnx_common::external_data_repo_name("onnx/model.onnx"),
            "onnx/model.onnx_data"
        );
        assert_eq!(
            onnx_common::external_data_path(std::path::Path::new("onnx/model.onnx")),
            Some(PathBuf::from("onnx/model.onnx_data"))
        );

        let dir = std::env::temp_dir().join(format!("ace_onnx_ext_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("onnx")).unwrap();
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.join("onnx").join("model.onnx"), b"onnx").unwrap();

        let without_data = onnx_common::resolve_onnx_files(dir.to_str().unwrap()).unwrap();
        assert!(without_data.data.is_none());

        let ext_file = dir.join("onnx").join("model.onnx_data");
        std::fs::write(&ext_file, b"weights").unwrap();
        let with_data = onnx_common::resolve_onnx_files(dir.to_str().unwrap()).unwrap();
        assert_eq!(with_data.data.as_deref(), Some(ext_file.as_path()));

        let _ = std::fs::remove_dir_all(&dir);

        let pos = onnx_common::build_position_ids(&[1, 1, 1, 0, 1, 1, 0, 0], 2, 4);
        assert_eq!(pos, vec![0, 1, 2, 0, 0, 1, 0, 0]);
    }

    #[cfg(any(feature = "local-onnx", feature = "local-rten"))]
    #[test]
    fn test_length_sorted_microbatches_and_seq_len_cap() {
        assert_eq!(onnx_common::resolve_onnx_max_seq_len(32768, None), 2048);
        assert_eq!(onnx_common::resolve_onnx_max_seq_len(512, None), 512);
        assert_eq!(onnx_common::resolve_onnx_max_seq_len(32768, Some(4096)), 4096);
        assert_eq!(onnx_common::resolve_onnx_max_seq_len(512, Some(4096)), 512);

        // Lengths: [1800, 120, 150, 900, 100, 1400, 130]
        // Sorted order by (len, idx): (4,100), (1,120), (6,130), (2,150), (3,900), (5,1400), (0,1800)
        // With max_batch_size=3, max_batch_tokens=2048:
        //   batch 0: [4, 1, 6] (3 * 130 = 390 <= 2048, hits item cap 3)
        //   batch 1: [2, 3]    (2 * 900 = 1800 <= 2048; adding 1400 would be 3*1400=4200 > 2048)
        //   batch 2: [5]       (1 * 1400; adding 1800 would be 2*1800=3600 > 2048)
        //   batch 3: [0]       (1 * 1800)
        let lengths = [1800, 120, 150, 900, 100, 1400, 130];
        let batches = onnx_common::plan_length_sorted_microbatches(&lengths, 3, 2048);
        assert_eq!(batches, vec![vec![4, 1, 6], vec![2, 3], vec![5], vec![0]]);
    }

    #[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
    #[test]
    fn test_windows_ort_stub_detection() {
        let tmp = std::env::temp_dir().join(format!("ace_ort_stub_{}.dll", std::process::id()));
        std::fs::write(&tmp, vec![0u8; 2832]).unwrap();
        assert!(onnx_impl::is_windows_ort_stub(&tmp));
        std::fs::write(&tmp, vec![0u8; 128 * 1024]).unwrap();
        assert!(!onnx_impl::is_windows_ort_stub(&tmp));
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
    #[test]
    fn test_cuda_mem_limit_and_arena_strategy_parsing() {
        assert_eq!(onnx_impl::parse_cuda_mem_limit_mb(None), None);
        assert_eq!(onnx_impl::parse_cuda_mem_limit_mb(Some("")), None);
        assert_eq!(onnx_impl::parse_cuda_mem_limit_mb(Some("0")), None);
        assert_eq!(onnx_impl::parse_cuda_mem_limit_mb(Some("abc")), None);
        assert_eq!(onnx_impl::parse_cuda_mem_limit_mb(Some(" 4096 ")), Some(4096));

        assert_eq!(
            onnx_impl::parse_cuda_arena_strategy(None),
            onnx_impl::CudaArenaMode::SameAsRequested
        );
        assert_eq!(
            onnx_impl::parse_cuda_arena_strategy(Some("same_as_requested")),
            onnx_impl::CudaArenaMode::SameAsRequested
        );
        assert_eq!(
            onnx_impl::parse_cuda_arena_strategy(Some("next_power_of_two")),
            onnx_impl::CudaArenaMode::NextPowerOfTwo
        );
        assert_eq!(
            onnx_impl::parse_cuda_arena_strategy(Some("POW2")),
            onnx_impl::CudaArenaMode::NextPowerOfTwo
        );
    }

    #[cfg(not(any(
        feature = "local-candle",
        feature = "local-onnx",
        feature = "local-rten"
    )))]
    #[test]
    fn test_local_embedder_stub_reports_missing_feature() {
        let mut cfg = EmbeddingConfig::default();
        cfg.provider = "local".to_string();
        let err = LocalEmbedder::load(&cfg).unwrap_err();
        assert!(
            err.to_string().contains("--features local-candle"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn test_pool_and_normalize_all_zero_mask_returns_zero_vector() {
        let data = vec![5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0];
        let mask = vec![0, 0];
        let out_last = pool_and_normalize(&data, &mask, 1, 2, 4, PoolingStrategy::LastToken, 0);
        assert_eq!(out_last, vec![vec![0.0, 0.0, 0.0, 0.0]]);
        let out_mean = pool_and_normalize(&data, &mask, 1, 2, 4, PoolingStrategy::Mean, 0);
        assert_eq!(out_mean, vec![vec![0.0, 0.0, 0.0, 0.0]]);
    }

    #[cfg(all(feature = "local-rten", not(any(feature = "local-candle", feature = "local-onnx"))))]
    #[test]
    fn test_rten_skips_fp16_only_local_dir() {
        let dir = std::env::temp_dir().join(format!("ace_rten_fp16_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.join("model_fp16.onnx"), b"fp16").unwrap();
        let err = onnx_common::resolve_onnx_files(dir.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("fp16"), "got: {}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "local-rten")]
    #[test]
    fn test_resolve_rten_max_batch_size_avoids_causal_batch_drift() {
        assert_eq!(
            rten_impl::resolve_rten_max_batch_size(
                PoolingStrategy::LastToken,
                "onnx-community/F2LLM-v2-0.6B-ONNX",
                Some("qwen3"),
                None,
            ),
            1
        );
        assert_eq!(
            rten_impl::resolve_rten_max_batch_size(
                PoolingStrategy::Mean,
                "Xenova/multilingual-e5-small",
                Some("xlm-roberta"),
                None,
            ),
            8
        );
        assert_eq!(
            rten_impl::resolve_rten_max_batch_size(
                PoolingStrategy::LastToken,
                "onnx-community/F2LLM-v2-0.6B-ONNX",
                Some("qwen3"),
                Some(4),
            ),
            4
        );
    }
}
