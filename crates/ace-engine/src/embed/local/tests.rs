use super::*;

#[test]
fn test_resolve_model_cache_dir_sanitizes_repo_id() {
    let dir = resolve_model_cache_dir("BAAI/bge-small-zh-v1.5");
    let name = dir.file_name().unwrap().to_string_lossy();
    assert_eq!(name, "BAAI_bge-small-zh-v1.5");
}

/// Env vars are process-global: a test that sets one takes this lock and restores the
/// previous value before releasing it.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `XDG_CACHE_HOME=` (set but empty) used to yield an empty `PathBuf` as the base, so
/// the model cache resolved to a *relative* path inside whatever directory the binary
/// happened to start from. Empty means unset, the same rule the config layer follows.
#[test]
fn test_an_empty_xdg_cache_home_falls_through_to_the_next_candidate() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let saved = std::env::var_os("XDG_CACHE_HOME");
    std::env::set_var("XDG_CACHE_HOME", "");
    let resolved = resolve_model_cache_dir("BAAI/bge-small-zh-v1.5");
    match saved {
        Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
        None => std::env::remove_var("XDG_CACHE_HOME"),
    }
    assert!(
        resolved.is_absolute(),
        "an empty XDG_CACHE_HOME must not become the base path: got {}",
        resolved.display()
    );
    assert!(
        resolved.ends_with("local-ace/models/BAAI_bge-small-zh-v1.5"),
        "got {}",
        resolved.display()
    );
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
    let data = vec![1.0, 0.0, 0.0, 0.0, 3.0, 4.0, 10.0, 20.0, 9.0, 9.0, 9.0, 9.0];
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
    assert_eq!(
        onnx_common::resolve_onnx_max_seq_len(32768, Some(4096)),
        4096
    );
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
    assert_eq!(
        onnx_impl::parse_cuda_mem_limit_mb(Some(" 4096 ")),
        Some(4096)
    );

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

#[cfg(all(
    feature = "local-rten",
    not(any(feature = "local-candle", feature = "local-onnx"))
))]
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
