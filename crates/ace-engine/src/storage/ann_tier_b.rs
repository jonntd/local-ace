use crate::storage::simd::{dot_f16_f32, MemoryVectorStore};
use ace_core::config::StorageTierConfig;
use ace_core::error::{AceError, AceResult};
use half::f16;
use rayon::prelude::*;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

const ANN_MAGIC: &[u8; 8] = b"ACEANNB2";

/// Distinguishes concurrent temporary files written by the same process.
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
fn fnv1a(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Fingerprint of the vectors a persisted index was built from.
///
/// The on-disk index is keyed by chunk id, so it is only reusable while the underlying
/// vectors are unchanged. Comparing the fingerprint avoids serving stale chunk ids after a
/// re-index; a mismatch simply triggers a rebuild.
fn store_fingerprint(store: &MemoryVectorStore) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (cid, bits) in store.iter_raw_f16() {
        h = fnv1a(h, &cid.to_le_bytes());
        h = fnv1a(h, &(bits.len() as u32).to_le_bytes());
        for &b in bits {
            h = fnv1a(h, &b.to_le_bytes());
        }
    }
    h
}

/// Tier B Pure-Rust Coarse Centroid-Partitioned ANN Index for >=20,000 chunks.
/// Groups normalized f16 vectors into K spherical k-means partitions, persists
/// to `.local-ace/ann_tier_b.bin`, and probes top-P centroids with exact f16 reranking.
pub struct TierBPartitionedIndex {
    dim: usize,
    probe: usize,
    fingerprint: u64,
    centroids: Vec<Vec<f32>>,
    /// Per-bucket `(start_item_idx, item_len)` slice into `chunk_ids` and `vectors`.
    bucket_ranges: Vec<(usize, usize)>,
    chunk_ids: Vec<i64>,
    /// Flattened row-major normalized f16 bit patterns (`len == chunk_ids.len() * dim`).
    vectors: Vec<u16>,
}

impl TierBPartitionedIndex {
    pub fn build_from_store(
        store: &MemoryVectorStore,
        num_partitions: usize,
        probe: usize,
    ) -> Self {
        let dim = store.dim();
        let n = store.len();
        if n == 0 || dim == 0 {
            return Self {
                dim,
                probe,
                fingerprint: store_fingerprint(store),
                centroids: Vec::new(),
                bucket_ranges: Vec::new(),
                chunk_ids: Vec::new(),
                vectors: Vec::new(),
            };
        }
        let k = num_partitions.max(1).min(n);
        let items: Vec<(i64, Vec<u16>)> = store
            .iter_raw_f16()
            .map(|(cid, bits)| (cid, bits.to_vec()))
            .collect();

        // Deterministic stride-based centroid initialization
        let stride = (n / k).max(1);
        let mut centroids: Vec<Vec<f32>> = (0..k)
            .map(|i| {
                let idx = (i * stride).min(n - 1);
                items[idx]
                    .1
                    .iter()
                    .map(|&b| f16::from_bits(b).to_f32())
                    .collect()
            })
            .collect();

        // 4 iterations of spherical k-means assignment + centroid update. The assignment step
        // is O(n*k*dim) and dominates build time, so it runs in parallel; the centroid update
        // is O(n*dim) and stays sequential.
        let mut assignments = vec![0usize; n];
        for _iter in 0..4 {
            items
                .par_iter()
                .zip(assignments.par_iter_mut())
                .for_each(|((_, bits), slot)| {
                    let mut best_c = 0usize;
                    let mut best_sim = f32::NEG_INFINITY;
                    for (c_idx, cent) in centroids.iter().enumerate() {
                        let sim = dot_f16_f32(bits, cent);
                        if sim > best_sim {
                            best_sim = sim;
                            best_c = c_idx;
                        }
                    }
                    *slot = best_c;
                });
            let mut sums = vec![vec![0.0f32; dim]; k];
            let mut counts = vec![0usize; k];
            for (idx, (_, bits)) in items.iter().enumerate() {
                let c = assignments[idx];
                counts[c] += 1;
                for d in 0..dim {
                    sums[c][d] += f16::from_bits(bits[d]).to_f32();
                }
            }
            for c in 0..k {
                if counts[c] > 0 {
                    let norm = sums[c].iter().map(|x| x * x).sum::<f32>().sqrt();
                    if norm > 1e-12 {
                        for d in 0..dim {
                            centroids[c][d] = sums[c][d] / norm;
                        }
                    }
                }
            }
        }

        // Pack items into contiguous `chunk_ids` + `vectors` buffers grouped by bucket,
        // avoiding one heap allocation per vector while preserving within-bucket order.
        let mut counts = vec![0usize; k];
        for &c in &assignments {
            counts[c] += 1;
        }
        let mut bucket_ranges = Vec::with_capacity(k);
        let mut cursor = vec![0usize; k];
        let mut offset = 0usize;
        for c in 0..k {
            bucket_ranges.push((offset, counts[c]));
            cursor[c] = offset;
            offset += counts[c];
        }
        let mut chunk_ids = vec![0i64; n];
        let mut vectors = vec![0u16; n * dim];
        for (idx, (cid, bits)) in items.into_iter().enumerate() {
            let slot = cursor[assignments[idx]];
            cursor[assignments[idx]] = slot + 1;
            chunk_ids[slot] = cid;
            let vec_start = slot * dim;
            vectors[vec_start..vec_start + dim].copy_from_slice(&bits);
        }

        Self {
            dim,
            probe: probe.max(1).min(k),
            fingerprint: store_fingerprint(store),
            centroids,
            bucket_ranges,
            chunk_ids,
            vectors,
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.chunk_ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.centroids.is_empty()
    }

    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// True when this index was built from exactly the vectors in `store`.
    /// `true` when the persisted index was built from exactly these vectors *and* the same
    /// partition count. `centroids.len()` is the `k` read back from the file, so omitting it
    /// meant changing `storage_tier.tier_b_partitions` had no effect: the old file kept
    /// matching and was reused forever.
    pub fn matches_store(&self, store: &MemoryVectorStore, partitions: usize) -> bool {
        // `build_from_store` clamps k to the vector count (`partitions.min(n)`), so compare
        // against the effective partition count rather than the raw config value. Comparing
        // the raw value made a configured `partitions > n` mismatch forever: every open
        // rebuilt, persisted the same clamped k, and mismatched again.
        let expected_partitions = if store.is_empty() || store.dim() == 0 {
            0
        } else {
            partitions.max(1).min(store.len())
        };
        self.centroids.len() == expected_partitions
            && self.dim == store.dim()
            && self.len() == store.len()
            && self.fingerprint == store_fingerprint(store)
    }

    pub fn save_to_disk(&self, path: &Path) -> AceResult<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // PID alone collides when two threads of the same process save at once, which turns a
        // cache write into a truncated file read by whichever thread loads it next.
        let tmp_name = format!(
            "{}.tmp.{}.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("ann_tier_b.bin"),
            std::process::id(),
            TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let tmp_path = path.with_file_name(tmp_name);
        let write_result = (|| -> AceResult<()> {
            {
                let file = std::fs::File::create(&tmp_path)?;
                let mut f = BufWriter::with_capacity(256 * 1024, file);
                f.write_all(ANN_MAGIC)?;
                f.write_all(&(self.dim as u32).to_le_bytes())?;
                f.write_all(&(self.centroids.len() as u32).to_le_bytes())?;
                f.write_all(&self.fingerprint.to_le_bytes())?;
                for (cent, &(start, len)) in self.centroids.iter().zip(self.bucket_ranges.iter()) {
                    for &v in cent {
                        f.write_all(&v.to_le_bytes())?;
                    }
                    f.write_all(&(len as u32).to_le_bytes())?;
                    for idx in start..start + len {
                        f.write_all(&self.chunk_ids[idx].to_le_bytes())?;
                        let vec_start = idx * self.dim;
                        for &b in &self.vectors[vec_start..vec_start + self.dim] {
                            f.write_all(&b.to_le_bytes())?;
                        }
                    }
                }
                f.flush()?;
            }
            // `rename` refuses to replace an existing file on Windows. The error was swallowed
            // at the call site, so the old index stayed in place, the `.tmp.<pid>` file leaked,
            // and every launch rebuilt k-means for nothing.
            #[cfg(windows)]
            if path.exists() {
                std::fs::remove_file(path)?;
            }
            std::fs::rename(&tmp_path, path)?;
            Ok(())
        })();
        // A write or rename that fails used to leak the partial temp file next to the index,
        // and every retry left another one behind (disk-full runs made the leak worse).
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result
    }

    pub fn load_from_disk(path: &Path, probe: usize) -> AceResult<Self> {
        let file = std::fs::File::open(path)?;
        let file_len = file.metadata()?.len();
        // Stream through a bounded buffer instead of `std::fs::read` so loading a large
        // Tier B file does not keep a full raw byte copy alongside the parsed vectors.
        let mut reader = BufReader::with_capacity(256 * 1024, file);

        let mut header = [0u8; 24];
        if file_len < header.len() as u64 {
            return Err(AceError::Storage("Invalid Tier B ANN header".into()));
        }
        reader
            .read_exact(&mut header)
            .map_err(|_| AceError::Storage("Invalid Tier B ANN header".into()))?;
        if &header[0..8] != ANN_MAGIC {
            return Err(AceError::Storage("Invalid Tier B ANN header".into()));
        }
        let dim = u32::from_le_bytes(
            header[8..12]
                .try_into()
                .map_err(|_| AceError::Storage("Invalid Tier B ANN header".into()))?,
        ) as usize;
        let k = u32::from_le_bytes(
            header[12..16]
                .try_into()
                .map_err(|_| AceError::Storage("Invalid Tier B ANN header".into()))?,
        ) as usize;
        let fingerprint = u64::from_le_bytes(
            header[16..24]
                .try_into()
                .map_err(|_| AceError::Storage("Invalid Tier B ANN header".into()))?,
        );
        let mut pos = header.len() as u64;

        let cent_bytes = (dim as u64)
            .checked_mul(4)
            .and_then(|b| b.checked_add(4))
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN dimension".into()))?;
        let min_all_centroids = (k as u64)
            .checked_mul(cent_bytes)
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN partition count".into()))?;
        if pos
            .checked_add(min_all_centroids)
            .is_none_or(|end| end > file_len)
        {
            return Err(AceError::Storage("Truncated Tier B ANN file".into()));
        }
        let item_bytes = (dim as u64)
            .checked_mul(2)
            .and_then(|b| b.checked_add(8))
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN item size".into()))?;
        let item_bytes_usize = usize::try_from(item_bytes)
            .map_err(|_| AceError::Storage("Invalid Tier B ANN item size".into()))?;

        // Reserve the exact upper bound implied by remaining bytes after centroid headers so
        // `chunk_ids` and `vectors` grow at most once without risking OOM on corrupt headers.
        let payload_budget = file_len.saturating_sub(pos + min_all_centroids);
        let est_items = (payload_budget / item_bytes) as usize;
        let mut centroids = Vec::with_capacity(k);
        let mut bucket_ranges = Vec::with_capacity(k);
        let mut chunk_ids = Vec::with_capacity(est_items);
        let mut vectors = Vec::with_capacity(est_items.saturating_mul(dim));
        let mut item_buf = vec![0u8; item_bytes_usize];
        let mut u32_buf = [0u8; 4];

        for _ in 0..k {
            if pos.checked_add(cent_bytes).is_none_or(|end| end > file_len) {
                return Err(AceError::Storage("Truncated Tier B ANN file".into()));
            }
            let mut cent = Vec::with_capacity(dim);
            for _ in 0..dim {
                reader
                    .read_exact(&mut u32_buf)
                    .map_err(|_| AceError::Storage("Truncated Tier B ANN file".into()))?;
                let v = f32::from_le_bytes(u32_buf);
                if !v.is_finite() {
                    return Err(AceError::Storage(
                        "Corrupt Tier B ANN centroid (non-finite float)".into(),
                    ));
                }
                cent.push(v);
                pos += 4;
            }
            reader
                .read_exact(&mut u32_buf)
                .map_err(|_| AceError::Storage("Truncated Tier B ANN file".into()))?;
            let b_len = u32::from_le_bytes(u32_buf) as usize;
            pos += 4;
            let bucket_bytes = (b_len as u64)
                .checked_mul(item_bytes)
                .ok_or_else(|| AceError::Storage("Invalid Tier B bucket size".into()))?;
            if pos
                .checked_add(bucket_bytes)
                .is_none_or(|end| end > file_len)
            {
                return Err(AceError::Storage("Truncated Tier B bucket".into()));
            }
            let start = chunk_ids.len();
            for _ in 0..b_len {
                reader
                    .read_exact(&mut item_buf)
                    .map_err(|_| AceError::Storage("Truncated Tier B bucket".into()))?;
                let cid = i64::from_le_bytes(
                    item_buf[0..8]
                        .try_into()
                        .map_err(|_| AceError::Storage("Truncated Tier B bucket".into()))?,
                );
                chunk_ids.push(cid);
                let vec_bytes = &item_buf[8..];
                for pair in vec_bytes.chunks_exact(2) {
                    let b = u16::from_le_bytes([pair[0], pair[1]]);
                    if !f16::from_bits(b).to_f32().is_finite() {
                        return Err(AceError::Storage(
                            "Corrupt Tier B ANN vector (non-finite f16)".into(),
                        ));
                    }
                    vectors.push(b);
                }
                pos += item_bytes;
            }
            centroids.push(cent);
            bucket_ranges.push((start, b_len));
        }

        Ok(Self {
            dim,
            probe: probe.max(1).min(k.max(1)),
            fingerprint,
            centroids,
            bucket_ranges,
            chunk_ids,
            vectors,
        })
    }

    pub fn search_top_k(&self, query: &[f32], k: usize) -> Vec<(i64, f32)> {
        self.search_top_k_filtered(query, k, |_| true)
    }

    pub fn search_top_k_filtered<F>(&self, query: &[f32], k: usize, mut allow: F) -> Vec<(i64, f32)>
    where
        F: FnMut(i64) -> bool,
    {
        if self.centroids.is_empty() || query.len() != self.dim || k == 0 {
            return Vec::new();
        }
        let norm_sq: f32 = query.iter().map(|x| x * x).sum();
        if !norm_sq.is_finite() || norm_sq < 1e-12 {
            return Vec::new();
        }
        let inv_norm = 1.0 / norm_sq.sqrt();
        let q_norm: Vec<f32> = query.iter().map(|&x| x * inv_norm).collect();

        let mut cent_scores: Vec<(usize, f32)> = self
            .centroids
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let dot: f32 = c.iter().zip(q_norm.iter()).map(|(a, b)| a * b).sum();
                (idx, dot)
            })
            .collect();
        cent_scores.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut hits = Vec::new();
        for (probe_pos, &(bucket_idx, _)) in cent_scores.iter().enumerate() {
            let (start, len) = self.bucket_ranges[bucket_idx];
            for idx in start..start + len {
                let cid = self.chunk_ids[idx];
                if allow(cid) {
                    let vec_start = idx * self.dim;
                    let bits = &self.vectors[vec_start..vec_start + self.dim];
                    hits.push((cid, dot_f16_f32(bits, &q_norm)));
                }
            }
            if probe_pos + 1 >= self.probe && hits.len() >= k {
                break;
            }
        }
        hits.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                // Duplicate chunks score identically; tie-break by chunk id so the reply
                // does not depend on the order the snapshot was loaded in.
                .then_with(|| a.0.cmp(&b.0))
        });
        hits.truncate(k);
        hits
    }
}

pub enum VectorIndex {
    TierA(MemoryVectorStore),
    TierB(TierBPartitionedIndex),
}

impl VectorIndex {
    pub fn is_empty(&self) -> bool {
        match self {
            VectorIndex::TierA(s) => s.is_empty(),
            VectorIndex::TierB(b) => b.centroids.is_empty(),
        }
    }

    pub fn search_top_k(&self, query: &[f32], k: usize) -> Vec<(i64, f32)> {
        match self {
            VectorIndex::TierA(s) => s.search_top_k(query, k),
            VectorIndex::TierB(b) => b.search_top_k(query, k),
        }
    }

    pub fn search_top_k_filtered<F>(&self, query: &[f32], k: usize, allow: F) -> Vec<(i64, f32)>
    where
        F: FnMut(i64) -> bool,
    {
        match self {
            VectorIndex::TierA(s) => s.search_top_k_filtered(query, k, allow),
            VectorIndex::TierB(b) => b.search_top_k_filtered(query, k, allow),
        }
    }

    pub fn build_with_hysteresis(
        store: MemoryVectorStore,
        currently_tier_b: bool,
        cfg: &StorageTierConfig,
        tier_b_path: &Path,
    ) -> TierOutcome {
        let count = store.len();
        let use_tier_b = if currently_tier_b {
            count >= cfg.downgrade_chunk_threshold
        } else {
            count >= cfg.upgrade_chunk_threshold
        };
        if use_tier_b {
            // Reuse the persisted index when it was built from exactly these vectors.
            // Without this check the file was written on every start but never read, so the
            // k-means build ran again on every launch.
            if let Ok(loaded) = TierBPartitionedIndex::load_from_disk(tier_b_path, cfg.tier_b_probe)
            {
                if loaded.matches_store(&store, cfg.tier_b_partitions) {
                    return TierOutcome {
                        index: VectorIndex::TierB(loaded),
                        rebuild: None,
                    };
                }
            }
            // PRD 4.14: a missing/corrupt/stale `ann_tier_b.bin` must not block startup on
            // a k-means rebuild that can take minutes. Serve Tier A now and hand the
            // snapshot back so the caller can rebuild it in the background (`serve`) or
            // synchronously when there is no latency budget (CLI `index`, bench).
            TierOutcome {
                index: VectorIndex::TierA(store.clone()),
                rebuild: Some(store),
            }
        } else {
            if tier_b_path.exists() {
                let _ = std::fs::remove_file(tier_b_path);
            }
            TierOutcome {
                index: VectorIndex::TierA(store),
                rebuild: None,
            }
        }
    }
}

/// What `build_with_hysteresis` decided: the index to serve right now, plus -- when Tier B
/// was warranted but could not be loaded from disk -- the vector snapshot a rebuild should
/// start from. The caller owns the rebuild policy (background thread vs. synchronous).
pub struct TierOutcome {
    pub index: VectorIndex,
    pub rebuild: Option<MemoryVectorStore>,
}

impl TierOutcome {
    /// Finish a degraded outcome in place: build Tier B from the snapshot and persist it.
    /// For callers with no latency budget (CLI `index`, `bench`), where leaving the index
    /// degraded would contradict what an explicit indexing run promises. Also settles the
    /// durable tier marker: the next start must know which tier it was in even when
    /// `ann_tier_b.bin` is later deleted by hand (PRD 4.14).
    pub fn finish_synchronously(
        self,
        store: &crate::storage::sqlite::SqliteStore,
        cfg: &StorageTierConfig,
        tier_b_path: &Path,
    ) -> VectorIndex {
        let index = match self.rebuild {
            None => self.index,
            Some(snapshot) => {
                let idx = TierBPartitionedIndex::build_from_store(
                    &snapshot,
                    cfg.tier_b_partitions,
                    cfg.tier_b_probe,
                );
                // Not `let _ =`: a failed save used to be invisible, so the index was
                // rebuilt on every start with nothing in the log to say why.
                if let Err(e) = idx.save_to_disk(tier_b_path) {
                    tracing::warn!(
                        "could not persist the Tier B index to {}: {:#}; it will be rebuilt next start",
                        tier_b_path.display(),
                        e
                    );
                }
                VectorIndex::TierB(idx)
            }
        };
        settle_tier_marker(store, &index);
        index
    }
}

/// `meta_state` key holding the tier the workspace last settled in ("tier_b" / "tier_a").
/// The file's existence alone cannot answer "were we Tier B?" once someone deletes
/// `ann_tier_b.bin` -- exactly the crash-recovery case PRD 4.14 handles.
pub const STORAGE_TIER_META_KEY: &str = "storage_tier";

fn settle_tier_marker(store: &crate::storage::sqlite::SqliteStore, index: &VectorIndex) {
    let value = match index {
        VectorIndex::TierB(_) => "tier_b",
        VectorIndex::TierA(_) => "tier_a",
    };
    if let Err(e) = store.set_meta(STORAGE_TIER_META_KEY, value) {
        tracing::warn!("could not record storage_tier={value} in meta_state: {e:#}");
    }
}

/// The serving state of the vector index plus everything a degraded session needs to
/// recover in the background and explain itself in `ace_workspace_status`.
pub struct TierState {
    pub index: VectorIndex,
    /// Set when a background Tier B rebuild was spawned; yields the finished index once.
    /// Dropping the receiver abandons the rebuild (the thread sends into a closed channel
    /// and exits).
    pub rebuild_rx: Option<std::sync::mpsc::Receiver<TierBPartitionedIndex>>,
    /// Human-readable reason shown by `ace_workspace_status` while serving degraded.
    pub degraded_reason: Option<String>,
}

/// Decides the serving tier for a non-empty vector snapshot (PRD 4.14 / 4.15).
///
/// Two degradation triggers, both ending in Tier A service with a reason:
/// - PRD 4.15: the outbox holds more than `storage_tier.outbox_degrade_threshold`
///   un-embedded events, so Tier B would serve stale vectors as if they were current.
/// - PRD 4.14: Tier B is warranted but `ann_tier_b.bin` is missing/corrupt/mismatched;
///   the k-means rebuild runs on a background thread instead of blocking the first
///   `tools/call`.
///
/// `store` must be a writable connection: the tier marker in `meta_state` is both read
/// (the durable "were we Tier B?" answer) and settled here.
pub fn open_vector_index(
    store: &crate::storage::sqlite::SqliteStore,
    mem_store: MemoryVectorStore,
    cfg: &ace_core::config::AceConfig,
    tier_b_path: &Path,
) -> TierState {
    let backlog = match store.outbox_pending_count() {
        Ok(n) => n,
        Err(e) => {
            // An unreadable queue is not an empty one: without the count the outbox
            // degradation check cannot run, so serve Tier A and say why instead of
            // pretending the backlog is zero.
            return TierState {
                index: VectorIndex::TierA(mem_store),
                rebuild_rx: None,
                degraded_reason: Some(format!(
                    "could not read the outbox backlog ({e:#}); serving Tier A until it can be checked"
                )),
            };
        }
    };
    if backlog > cfg.storage_tier.outbox_degrade_threshold {
        return TierState {
            index: VectorIndex::TierA(mem_store),
            rebuild_rx: None,
            degraded_reason: Some(format!(
                "outbox backlog {} > storage_tier.outbox_degrade_threshold ({}); \
                 serving Tier A until the queue drains",
                backlog, cfg.storage_tier.outbox_degrade_threshold
            )),
        };
    }

    let meta_says_b = matches!(
        store.get_meta(STORAGE_TIER_META_KEY),
        Ok(Some(v)) if v == "tier_b"
    );
    let currently_tier_b = meta_says_b || tier_b_path.exists();
    let outcome = VectorIndex::build_with_hysteresis(
        mem_store,
        currently_tier_b,
        &cfg.storage_tier,
        tier_b_path,
    );
    match outcome.rebuild {
        None => {
            // Settled: stamp the marker so the next start knows the tier even without
            // the file. A degraded rebuild-in-flight deliberately leaves the marker
            // untouched -- logically the workspace is still Tier B.
            settle_tier_marker(store, &outcome.index);
            TierState {
                index: outcome.index,
                rebuild_rx: None,
                degraded_reason: None,
            }
        }
        Some(snapshot) => {
            let rebuild_rx = Some(spawn_tier_b_rebuild(
                snapshot,
                &cfg.storage_tier,
                tier_b_path,
            ));
            TierState {
                index: outcome.index,
                rebuild_rx,
                degraded_reason: Some(
                    "ann_tier_b.bin is missing or stale; serving Tier A while it is rebuilt in the background"
                        .to_string(),
                ),
            }
        }
    }
}

/// Builds and persists a Tier B index off the request path. The returned receiver yields
/// the finished index once; on spawn failure there is nothing to poll and the session
/// stays degraded until its next revision refresh retries.
pub fn spawn_tier_b_rebuild(
    snapshot: MemoryVectorStore,
    cfg: &StorageTierConfig,
    tier_b_path: &Path,
) -> std::sync::mpsc::Receiver<TierBPartitionedIndex> {
    let (tx, rx) = std::sync::mpsc::channel();
    let path = tier_b_path.to_path_buf();
    let partitions = cfg.tier_b_partitions;
    let probe = cfg.tier_b_probe;
    // A detached builder-spawn failure must not take `serve` down with it; the caller
    // treats the empty receiver as "still degraded", which is the honest state.
    let spawned = std::thread::Builder::new()
        .name("local-ace-tier-b-rebuild".into())
        .spawn(move || {
            let idx = TierBPartitionedIndex::build_from_store(&snapshot, partitions, probe);
            if let Err(e) = idx.save_to_disk(&path) {
                tracing::warn!(
                    "could not persist the rebuilt Tier B index to {}: {:#}; it will be rebuilt next start",
                    path.display(),
                    e
                );
            }
            // Send last: a dropped receiver means a newer rebuild superseded this one.
            let _ = tx.send(idx);
        });
    if spawned.is_err() {
        tracing::warn!("could not spawn the Tier B background rebuild thread");
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tier_b_partitioned_roundtrip_and_search() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        store.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        store.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 2, 2);
        let tmp_file = std::env::temp_dir().join(format!("test_ann_b_{}.bin", std::process::id()));
        idx.save_to_disk(&tmp_file).unwrap();
        let loaded = TierBPartitionedIndex::load_from_disk(&tmp_file, 2).unwrap();
        let res = loaded.search_top_k(&[0.0, 0.95, 0.05, 0.0], 1);
        assert_eq!(res[0].0, 2);
        let _ = std::fs::remove_file(&tmp_file);
    }

    /// A failed save must not leave its temporary file behind. A write that fails partway
    /// (disk full) or a rename that fails used to leak a partial `ann_tier_b.bin.tmp.*` next
    /// to the index, and every retry leaked another one.
    #[test]
    fn test_a_failed_save_leaves_no_temporary_index_file() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 1, 1);
        let dir = std::env::temp_dir().join(format!(
            "ace_ann_fail_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("ann_tier_b.bin");
        // A directory at the destination makes the final rename (or the Windows pre-delete)
        // fail on every platform.
        std::fs::create_dir(&target).unwrap();
        assert!(idx.save_to_disk(&target).is_err());
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed save leaked temporary file(s): {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `matches_store` compared dim, len and fingerprint but not the partition count, so
    /// changing `storage_tier.tier_b_partitions` had no effect: the file built with the old
    /// `k` kept matching and was reused forever.
    #[test]
    fn test_persisted_index_is_not_reused_after_the_partition_count_changes() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        store.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        store.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 2, 2);
        let tmp_file =
            std::env::temp_dir().join(format!("test_ann_parts_{}.bin", std::process::id()));
        idx.save_to_disk(&tmp_file).unwrap();
        let loaded = TierBPartitionedIndex::load_from_disk(&tmp_file, 2).unwrap();

        assert!(loaded.matches_store(&store, 2), "same k must reuse");
        assert!(
            !loaded.matches_store(&store, 4),
            "a different configured partition count must force a rebuild"
        );
        let _ = std::fs::remove_file(&tmp_file);
    }

    /// `build_from_store` clamps `k` to the vector count. When the configured partition count
    /// exceeds that count, the saved index must still match: otherwise every open saw
    /// `k != partitions`, served Tier A, and spawned another background rebuild forever.
    #[test]
    fn test_persisted_index_reuses_when_configured_partitions_exceed_the_vector_count() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        store.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        store.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 8, 2);
        assert_eq!(idx.centroids.len(), 3, "k must clamp to the vector count");
        let tmp_file = std::env::temp_dir().join(format!(
            "test_ann_clamped_{}_{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        idx.save_to_disk(&tmp_file).unwrap();
        let loaded = TierBPartitionedIndex::load_from_disk(&tmp_file, 2).unwrap();

        assert!(
            loaded.matches_store(&store, 8),
            "an index whose k was clamped to n must be reused for the same config"
        );
        assert!(
            !loaded.matches_store(&store, 2),
            "a genuinely different partition count still requires a rebuild"
        );
        let _ = std::fs::remove_file(&tmp_file);
    }

    #[test]
    fn test_persisted_index_is_reused_only_for_matching_vectors() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        store.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        store.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 2, 2);
        let tmp_file =
            std::env::temp_dir().join(format!("test_ann_reuse_{}.bin", std::process::id()));
        idx.save_to_disk(&tmp_file).unwrap();

        let loaded = TierBPartitionedIndex::load_from_disk(&tmp_file, 2).unwrap();
        assert_eq!(loaded.len(), 3);
        assert!(
            loaded.matches_store(&store, 2),
            "same vectors must reuse the index"
        );

        // Changing a vector must invalidate the persisted index.
        let mut changed = MemoryVectorStore::new(4);
        changed.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        changed.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        changed.upsert_f32(3, &[0.0, 0.0, 0.0, 1.0]);
        assert!(!loaded.matches_store(&changed, 2));

        // So must adding one.
        let mut grown = MemoryVectorStore::new(4);
        grown.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        grown.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        grown.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        grown.upsert_f32(4, &[0.5, 0.5, 0.0, 0.0]);
        assert!(!loaded.matches_store(&grown, 2));

        let _ = std::fs::remove_file(&tmp_file);
    }

    #[test]
    fn test_rejects_old_index_format() {
        let tmp_file =
            std::env::temp_dir().join(format!("test_ann_old_{}.bin", std::process::id()));
        std::fs::write(&tmp_file, b"ACEANNB1\x04\x00\x00\x00\x00\x00\x00\x00").unwrap();
        assert!(TierBPartitionedIndex::load_from_disk(&tmp_file, 1).is_err());
        let _ = std::fs::remove_file(&tmp_file);
    }

    /// Same tie as Tier A: duplicate vectors land in one bucket with equal scores, so the
    /// reply order must come from chunk id rather than the order they were indexed in.
    #[test]
    fn test_equal_scoring_tier_b_hits_tie_break_by_chunk_id() {
        let mut store = MemoryVectorStore::new(4);
        assert!(store.upsert_f32(20, &[1.0, 0.0, 0.0, 0.0]));
        assert!(store.upsert_f32(10, &[1.0, 0.0, 0.0, 0.0]));
        let idx = TierBPartitionedIndex::build_from_store(&store, 1, 1);
        let hits = idx.search_top_k(&[1.0, 0.0, 0.0, 0.0], 2);
        let ids: Vec<i64> = hits.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![10, 20]);
    }

    #[test]
    fn test_rejects_corrupted_header_without_oom() {
        let tmp_file =
            std::env::temp_dir().join(format!("test_ann_corrupt_{}.bin", std::process::id()));
        let mut buf = Vec::new();
        buf.extend_from_slice(ANN_MAGIC);
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        std::fs::write(&tmp_file, &buf).unwrap();
        assert!(TierBPartitionedIndex::load_from_disk(&tmp_file, 1).is_err());
        let _ = std::fs::remove_file(&tmp_file);
    }

    // ---- PRD 4.14 / 4.15: degradation, background rebuild, outbox threshold -------------

    use crate::storage::sqlite::SqliteStore;
    use ace_core::config::AceConfig;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tier_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_tier_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tier_cfg(chunk_threshold: usize, outbox_threshold: usize) -> AceConfig {
        let mut cfg = AceConfig::default();
        cfg.storage_tier.downgrade_chunk_threshold = chunk_threshold;
        cfg.storage_tier.upgrade_chunk_threshold = chunk_threshold;
        cfg.storage_tier.tier_b_partitions = 4;
        cfg.storage_tier.tier_b_probe = 2;
        cfg.storage_tier.outbox_degrade_threshold = outbox_threshold;
        cfg
    }

    fn vectors(n: usize, dim: usize) -> MemoryVectorStore {
        let mut s = MemoryVectorStore::new(dim);
        for i in 0..n as i64 {
            let mut v = vec![0.0f32; dim];
            v[(i as usize) % dim] = 1.0;
            s.upsert_f32(i, &v);
        }
        s
    }

    /// PRD 4.14: a corrupt `ann_tier_b.bin` must not block the first request on a k-means
    /// rebuild. The session opens instantly on Tier A with a reason, and the background
    /// rebuild lands the persisted file and yields a working Tier B index.
    #[test]
    fn test_a_corrupt_tier_b_file_serves_tier_a_and_rebuilds_in_the_background() {
        let dir = tier_test_dir("corrupt");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        std::fs::write(&tier_b_path, b"garbage not an index").unwrap();
        let cfg = tier_cfg(4, 5000);

        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(
            matches!(state.index, VectorIndex::TierA(_)),
            "a corrupt file must degrade to Tier A, not block on a rebuild"
        );
        let reason = state
            .degraded_reason
            .expect("degradation must be explained");
        assert!(reason.contains("background"), "got {reason}");
        let rx = state.rebuild_rx.expect("a rebuild must be in flight");

        let rebuilt = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the background rebuild must finish");
        assert!(tier_b_path.is_file(), "the rebuilt index must be persisted");
        let hits = rebuilt.search_top_k(&[0.0, 0.0, 1.0, 0.0], 1);
        assert_eq!(hits[0].0, 2, "the rebuilt index must be searchable");

        // Settle the marker the way the session does when it polls the finished rebuild,
        // then reopen: the persisted file must serve Tier B on the fast path.
        store.set_meta(STORAGE_TIER_META_KEY, "tier_b").unwrap();
        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(matches!(state.index, VectorIndex::TierB(_)));
        assert!(state.rebuild_rx.is_none());
        assert!(state.degraded_reason.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dispatch doc's core crash-recovery scenario: `ann_tier_b.bin` is deleted by
    /// hand while the workspace is Tier B. The `meta_state` marker -- not the file --
    /// answers "were we Tier B?", so the rebuild still happens and the chunk count never
    /// has to cross the higher upgrade threshold for it.
    #[test]
    fn test_a_deleted_tier_b_file_is_rebuilt_when_the_meta_marker_remembers_tier_b() {
        let dir = tier_test_dir("deleted");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        let cfg = tier_cfg(4, 5000);

        // A workspace that settled in Tier B: marker stamped, file on disk.
        store.set_meta(STORAGE_TIER_META_KEY, "tier_b").unwrap();
        let outcome = VectorIndex::build_with_hysteresis(
            vectors(8, 4),
            true,
            &cfg.storage_tier,
            &tier_b_path,
        );
        outcome.finish_synchronously(&store, &cfg.storage_tier, &tier_b_path);
        assert!(tier_b_path.is_file());

        // The crash: the file is gone; only the marker survives.
        std::fs::remove_file(&tier_b_path).unwrap();

        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(
            matches!(state.index, VectorIndex::TierA(_)),
            "a deleted Tier B file must degrade, not serve Tier B from nothing"
        );
        let rx = state
            .rebuild_rx
            .expect("the meta marker must trigger a rebuild");
        let rebuilt = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the background rebuild must finish");
        assert!(rebuilt.search_top_k(&[0.0, 1.0, 0.0, 0.0], 1)[0].0 == 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PRD 4.15: an outbox backlog over the configured threshold forces Tier A even when
    /// a perfectly good Tier B file is sitting on disk.
    #[test]
    fn test_an_outbox_backlog_over_the_threshold_forces_tier_a() {
        let dir = tier_test_dir("outbox");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        let cfg = tier_cfg(4, 4);

        // A valid Tier B file on disk that would otherwise be served.
        let idx = TierBPartitionedIndex::build_from_store(&vectors(8, 4), 4, 2);
        idx.save_to_disk(&tier_b_path).unwrap();
        store.set_meta(STORAGE_TIER_META_KEY, "tier_b").unwrap();

        for i in 0..5 {
            store
                .conn()
                .execute(
                    "INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (?1, 'embed', 0)",
                    rusqlite::params![i],
                )
                .unwrap();
        }
        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(
            matches!(state.index, VectorIndex::TierA(_)),
            "a backlogged outbox must force Tier A regardless of the file on disk"
        );
        assert!(
            state.rebuild_rx.is_none(),
            "no rebuild must be spawned while degraded on outbox"
        );
        let reason = state
            .degraded_reason
            .expect("degradation must be explained");
        assert!(reason.contains("outbox"), "got {reason}");
        // Logically still Tier B: the marker must survive the degradation.
        assert_eq!(
            store.get_meta(STORAGE_TIER_META_KEY).unwrap().as_deref(),
            Some("tier_b")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An outbox count that cannot be read is not "zero backlog". Serving Tier B from a
    /// database whose queue state is unknown would violate PRD 4.15's degradation guarantee
    /// (a backlogged outbox must force Tier A), so the failure degrades with a reason.
    #[test]
    fn test_an_unreadable_outbox_backlog_degrades_instead_of_serving_tier_b() {
        let dir = tier_test_dir("outbox_unreadable");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        let cfg = tier_cfg(4, 5000);
        let idx = TierBPartitionedIndex::build_from_store(&vectors(8, 4), 4, 2);
        idx.save_to_disk(&tier_b_path).unwrap();
        store.set_meta(STORAGE_TIER_META_KEY, "tier_b").unwrap();
        store
            .conn()
            .execute_batch("DROP TABLE outbox_events")
            .unwrap();

        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(
            matches!(state.index, VectorIndex::TierA(_)),
            "an unreadable outbox must not be treated as an empty one"
        );
        let reason = state
            .degraded_reason
            .expect("the degradation must be explained");
        assert!(reason.contains("outbox"), "got {reason}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Below the threshold the backlog must not interfere: the persisted file serves as usual.
    #[test]
    fn test_a_small_outbox_backlog_does_not_degrade() {
        let dir = tier_test_dir("small_backlog");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        let cfg = tier_cfg(4, 5000);
        let idx = TierBPartitionedIndex::build_from_store(&vectors(8, 4), 4, 2);
        idx.save_to_disk(&tier_b_path).unwrap();
        store.set_meta(STORAGE_TIER_META_KEY, "tier_b").unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO outbox_events(chunk_id, op, created_at) VALUES (1, 'embed', 0)",
                rusqlite::params![],
            )
            .unwrap();

        let state = open_vector_index(&store, vectors(8, 4), &cfg, &tier_b_path);
        assert!(matches!(state.index, VectorIndex::TierB(_)));
        assert!(state.degraded_reason.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Leaving Tier B (chunk count under the downgrade threshold) settles the marker to
    /// `tier_a`; the next open must not resurrect Tier B from a stale marker.
    #[test]
    fn test_a_downgrade_to_tier_a_settles_the_meta_marker() {
        let dir = tier_test_dir("downgrade");
        let store = SqliteStore::open(&dir.join("index.db")).unwrap();
        let tier_b_path = dir.join("ann_tier_b.bin");
        let cfg = tier_cfg(4, 5000);

        // Settled in Tier B first.
        VectorIndex::build_with_hysteresis(vectors(8, 4), true, &cfg.storage_tier, &tier_b_path)
            .finish_synchronously(&store, &cfg.storage_tier, &tier_b_path);
        assert!(tier_b_path.is_file());

        // The workspace shrinks below the threshold: reopen settles the marker.
        let state = open_vector_index(&store, vectors(2, 4), &cfg, &tier_b_path);
        assert!(matches!(state.index, VectorIndex::TierA(_)));
        assert!(
            !tier_b_path.exists(),
            "the stale Tier B file must be removed"
        );
        assert_eq!(
            store.get_meta(STORAGE_TIER_META_KEY).unwrap().as_deref(),
            Some("tier_a")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
