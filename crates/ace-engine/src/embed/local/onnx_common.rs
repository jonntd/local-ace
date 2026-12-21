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

pub(super) fn resolve_onnx_max_seq_len(
    config_max_pos: usize,
    env_override: Option<usize>,
) -> usize {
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

/// Inactivity bound for HF downloads. The client already has a connect timeout, but
/// without a read timeout a server that stalls mid-stream would hang `index` forever
/// with no diagnostic -- this bounds each read, not the total transfer, so a slow but
/// progressing download of a large model is never cut off.
const DEFAULT_HF_READ_TIMEOUT_SECS: u64 = 120;

pub(super) fn hf_read_timeout() -> std::time::Duration {
    let secs = std::env::var("LOCAL_ACE_HF_READ_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_HF_READ_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs)
}

fn build_hf_http_client() -> AceResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("local-ace/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(hf_read_timeout());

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

fn fetch_optional_hf_file(
    client: &reqwest::Client,
    endpoint: &str,
    model_id: &str,
    rel_path: &str,
    cache_dir: &Path,
) -> AceResult<Option<PathBuf>> {
    let dst = cache_dir.join(rel_path);
    // A real cached artifact always wins over a stale absence marker.
    if dst.is_file()
        && std::fs::metadata(&dst)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return Ok(Some(dst));
    }
    let absent_marker = dst.with_file_name(format!(
        "{}.absent",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    if absent_marker.is_file() {
        return Ok(None);
    }
    let fetched = fetch_hf_file(client, endpoint, model_id, rel_path, cache_dir)?;
    if fetched.is_none() {
        // Remember confirmed 404s for optional sidecar files (e.g. `model_quantized.onnx_data`)
        // so subsequent offline or warm startups do not repeat the network probe.
        let _ = std::fs::write(&absent_marker, b"");
    }
    Ok(fetched)
}

fn fetch_hf_file(
    client: &reqwest::Client,
    endpoint: &str,
    model_id: &str,
    rel_path: &str,
    cache_dir: &Path,
) -> AceResult<Option<PathBuf>> {
    let dst = cache_dir.join(rel_path);
    if dst.is_file()
        && std::fs::metadata(&dst)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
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
    static PART_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let client = client.clone();
    let part_name = format!(
        "{}.part.{}.{}",
        dst.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download"),
        std::process::id(),
        PART_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
            let mut resp = req
                .send()
                .await
                .map_err(|e| AceError::Internal(format!("Request failed for '{}': {}", url, e)))?;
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
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| AceError::Internal(format!("Stream error for '{}': {}", url, e)))?
            {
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
    // A failed rename (destination is a directory, permissions, cross-device swap) used to
    // return early with `?` and leave the complete `.part.<pid>` file next to the cache;
    // nothing ever reads or cleans it up, so every retry leaked another model-sized file.
    if let Err(e) = std::fs::rename(&part, &dst) {
        let _ = std::fs::remove_file(&part);
        return Err(e.into());
    }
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
    let data = fetch_optional_hf_file(&client, &endpoint, model_id, &ext_repo_name, &cache_dir)?;

    Ok(OnnxModelFiles {
        tokenizer,
        model,
        data,
        config,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A download whose stream stalls mid-body must fail with an error instead of
    /// hanging the whole `index` run forever -- the client's read timeout is the only
    /// guard, and this test pins it to the env override so the suite stays fast.
    #[test]
    fn test_a_stalled_hf_download_times_out_instead_of_hanging() {
        std::env::set_var("LOCAL_ACE_HF_READ_TIMEOUT_SECS", "1");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            // Accept, answer the request with headers and half a body, then go quiet.
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut sock, &mut buf);
            use std::io::Write as _;
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nContent-Type: application/octet-stream\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(&[0u8; 16]);
            std::thread::sleep(std::time::Duration::from_secs(30));
        });

        let dir = std::env::temp_dir().join(format!(
            "ace_hf_stall_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let client = build_hf_http_client().unwrap();
        let started = std::time::Instant::now();
        let res = fetch_hf_file(
            &client,
            &format!("http://127.0.0.1:{port}"),
            "stub/model",
            "model.onnx",
            &dir,
        );
        std::env::remove_var("LOCAL_ACE_HF_READ_TIMEOUT_SECS");

        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "a stalled stream must not block for {elapsed:?}"
        );
        assert!(res.is_err(), "a stalled stream must surface an error");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.iter().all(|n| !n.contains(".part.")),
            "a failed download must not leave its .part file behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        // Keep the stalled socket thread from outliving the test binary by forcing a
        // drop path it can observe: nothing to join (it sleeps 30s), so just detach.
        drop(server);
    }

    /// A finished download whose final rename fails (destination is a directory, permissions,
    /// cross-device swap) must not leave its `.part.<pid>` file behind: nothing ever reads or
    /// deletes it, so every retry leaks another full-size model artifact next to the cache.
    #[test]
    fn test_a_failed_rename_does_not_leave_the_part_file_behind() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut sock, &mut buf);
            use std::io::Write as _;
            let body = b"onnx";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(body);
        });

        let dir = std::env::temp_dir().join(format!(
            "ace_hf_rename_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Destination exists as a directory: `rename(file, dir)` fails on every platform.
        std::fs::create_dir_all(dir.join("model.onnx")).unwrap();

        let client = build_hf_http_client().unwrap();
        let res = fetch_hf_file(
            &client,
            &format!("http://127.0.0.1:{port}"),
            "stub/model",
            "model.onnx",
            &dir,
        );
        server.join().unwrap();

        assert!(res.is_err(), "renaming over a directory must fail");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.iter().all(|n| !n.contains(".part.")),
            "a failed rename must not leave its .part file behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_optional_hf_file_caches_404_absence_without_reprobing() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        });

        let dir = std::env::temp_dir().join(format!(
            "ace_hf_absent_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let client = build_hf_http_client().unwrap();
        let endpoint = format!("http://127.0.0.1:{port}");

        assert!(
            fetch_optional_hf_file(&client, &endpoint, "stub/m", "model.onnx_data", &dir)
                .unwrap()
                .is_none()
        );
        // Second call must hit the `.absent` marker and not connect again.
        assert!(
            fetch_optional_hf_file(&client, &endpoint, "stub/m", "model.onnx_data", &dir)
                .unwrap()
                .is_none()
        );
        server.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // If the real file later appears in cache, it wins over the marker.
        let real = dir.join("model.onnx_data");
        std::fs::write(&real, b"weights").unwrap();
        assert_eq!(
            fetch_optional_hf_file(&client, &endpoint, "stub/m", "model.onnx_data", &dir).unwrap(),
            Some(real)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
