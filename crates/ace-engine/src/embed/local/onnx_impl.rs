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
