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
        if batch_size == 0 {
            return Ok(Vec::new());
        }
        let seq_len = encodings.first().map(|e| e.len()).unwrap_or(0);
        if seq_len == 0 {
            return Ok(vec![vec![0.0f32; self.hidden_size]; batch_size]);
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
