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
    // An empty variable value is not a directory: `XDG_CACHE_HOME=` used to become an
    // empty `PathBuf`, and the models landed in whatever the current directory was --
    // the same "empty means unset" rule the config layer already follows.
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("local-ace").join("models").join(safe_name)
}

#[cfg(feature = "local-candle")]
mod candle_impl;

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
mod onnx_common;

#[cfg(all(feature = "local-onnx", not(feature = "local-candle")))]
mod onnx_impl;

/// Pure-Rust CPU embedding backend backed by the RTen runtime. Loads the same `.onnx`
/// model files as the ORT backend (including external-data weights) but links no C/C++
/// inference library, so the binary stays self-contained on every platform.
#[cfg(all(
    feature = "local-rten",
    not(any(feature = "local-candle", feature = "local-onnx"))
))]
mod rten_impl;

#[cfg(test)]
mod tests;
