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
