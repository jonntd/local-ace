use crate::storage::simd::{dot_f16_f32, MemoryVectorStore};
use ace_core::config::StorageTierConfig;
use ace_core::error::{AceError, AceResult};
use half::f16;
use rayon::prelude::*;
use std::io::{BufWriter, Write};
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
    buckets: Vec<Vec<(i64, Vec<u16>)>>,
}

impl TierBPartitionedIndex {
    pub fn build_from_store(store: &MemoryVectorStore, num_partitions: usize, probe: usize) -> Self {
        let dim = store.dim();
        let n = store.len();
        if n == 0 || dim == 0 {
            return Self {
                dim,
                probe,
                fingerprint: store_fingerprint(store),
                centroids: Vec::new(),
                buckets: Vec::new(),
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

        let mut buckets: Vec<Vec<(i64, Vec<u16>)>> = vec![Vec::new(); k];
        for (idx, item) in items.into_iter().enumerate() {
            buckets[assignments[idx]].push(item);
        }

        Self {
            dim,
            probe: probe.max(1).min(k),
            fingerprint: store_fingerprint(store),
            centroids,
            buckets,
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.buckets.iter().map(|b| b.len()).sum()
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
        self.centroids.len() == partitions
            && self.dim == store.dim()
            && self.len() == store.len()
            && self.fingerprint == store_fingerprint(store)
    }

    pub fn save_to_disk(&self, path: &Path) -> AceResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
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
        {
            let file = std::fs::File::create(&tmp_path)?;
            let mut f = BufWriter::with_capacity(256 * 1024, file);
            f.write_all(ANN_MAGIC)?;
            f.write_all(&(self.dim as u32).to_le_bytes())?;
            f.write_all(&(self.centroids.len() as u32).to_le_bytes())?;
            f.write_all(&self.fingerprint.to_le_bytes())?;
            for (cent, bucket) in self.centroids.iter().zip(self.buckets.iter()) {
                for &v in cent {
                    f.write_all(&v.to_le_bytes())?;
                }
                f.write_all(&(bucket.len() as u32).to_le_bytes())?;
                for (cid, bits) in bucket {
                    f.write_all(&cid.to_le_bytes())?;
                    for &b in bits {
                        f.write_all(&b.to_le_bytes())?;
                    }
                }
            }
            f.flush()?;
        }
        // `rename` refuses to replace an existing file on Windows. The error was swallowed at
        // the call site, so the old index stayed in place, the `.tmp.<pid>` file leaked, and
        // every launch rebuilt k-means for nothing.
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn load_from_disk(path: &Path, probe: usize) -> AceResult<Self> {
        let data = std::fs::read(path)?;
        if data.len() < 24 || &data[0..8] != ANN_MAGIC {
            return Err(AceError::Storage("Invalid Tier B ANN header".into()));
        }
        let dim = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let k = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        let fingerprint = u64::from_le_bytes(data[16..24].try_into().unwrap());
        let mut pos = 24usize;

        let cent_bytes = dim
            .checked_mul(4)
            .and_then(|b| b.checked_add(4))
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN dimension".into()))?;
        let min_all_centroids = k
            .checked_mul(cent_bytes)
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN partition count".into()))?;
        if pos.checked_add(min_all_centroids).is_none_or(|end| end > data.len()) {
            return Err(AceError::Storage("Truncated Tier B ANN file".into()));
        }
        let item_bytes = dim
            .checked_mul(2)
            .and_then(|b| b.checked_add(8))
            .ok_or_else(|| AceError::Storage("Invalid Tier B ANN item size".into()))?;

        let mut centroids = Vec::with_capacity(k);
        let mut buckets = Vec::with_capacity(k);

        for _ in 0..k {
            if pos.checked_add(cent_bytes).is_none_or(|end| end > data.len()) {
                return Err(AceError::Storage("Truncated Tier B ANN file".into()));
            }
            let mut cent = Vec::with_capacity(dim);
            for _ in 0..dim {
                let v = f32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                cent.push(v);
                pos += 4;
            }
            let b_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            let bucket_bytes = b_len
                .checked_mul(item_bytes)
                .ok_or_else(|| AceError::Storage("Invalid Tier B bucket size".into()))?;
            if pos.checked_add(bucket_bytes).is_none_or(|end| end > data.len()) {
                return Err(AceError::Storage("Truncated Tier B bucket".into()));
            }
            let mut bucket = Vec::with_capacity(b_len);
            for _ in 0..b_len {
                let cid = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let mut bits = Vec::with_capacity(dim);
                for _ in 0..dim {
                    let b = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                    bits.push(b);
                    pos += 2;
                }
                bucket.push((cid, bits));
            }
            centroids.push(cent);
            buckets.push(bucket);
        }

        Ok(Self {
            dim,
            probe: probe.max(1).min(k.max(1)),
            fingerprint,
            centroids,
            buckets,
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
        cent_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut hits = Vec::new();
        for (probe_pos, &(bucket_idx, _)) in cent_scores.iter().enumerate() {
            for (cid, bits) in &self.buckets[bucket_idx] {
                if allow(*cid) {
                    hits.push((*cid, dot_f16_f32(bits, &q_norm)));
                }
            }
            if probe_pos + 1 >= self.probe && hits.len() >= k {
                break;
            }
        }
        hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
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
    ) -> Self {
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
            if let Ok(loaded) = TierBPartitionedIndex::load_from_disk(tier_b_path, cfg.tier_b_probe) {
                if loaded.matches_store(&store, cfg.tier_b_partitions) {
                    return VectorIndex::TierB(loaded);
                }
            }
            let idx = TierBPartitionedIndex::build_from_store(&store, cfg.tier_b_partitions, cfg.tier_b_probe);
            // Not `let _ =`: a failed save used to be invisible, so the index was rebuilt on
            // every start with nothing in the log to say why.
            if let Err(e) = idx.save_to_disk(tier_b_path) {
                tracing::warn!(
                    "could not persist the Tier B index to {}: {:#}; it will be rebuilt next start",
                    tier_b_path.display(),
                    e
                );
            }
            VectorIndex::TierB(idx)
        } else {
            if tier_b_path.exists() {
                let _ = std::fs::remove_file(tier_b_path);
            }
            VectorIndex::TierA(store)
        }
    }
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

    #[test]
    fn test_persisted_index_is_reused_only_for_matching_vectors() {
        let mut store = MemoryVectorStore::new(4);
        store.upsert_f32(1, &[1.0, 0.0, 0.0, 0.0]);
        store.upsert_f32(2, &[0.0, 1.0, 0.0, 0.0]);
        store.upsert_f32(3, &[0.0, 0.0, 1.0, 0.0]);
        let idx = TierBPartitionedIndex::build_from_store(&store, 2, 2);
        let tmp_file = std::env::temp_dir().join(format!("test_ann_reuse_{}.bin", std::process::id()));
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
        let tmp_file = std::env::temp_dir().join(format!("test_ann_old_{}.bin", std::process::id()));
        std::fs::write(&tmp_file, b"ACEANNB1\x04\x00\x00\x00\x00\x00\x00\x00").unwrap();
        assert!(TierBPartitionedIndex::load_from_disk(&tmp_file, 1).is_err());
        let _ = std::fs::remove_file(&tmp_file);
    }

    #[test]
    fn test_rejects_corrupted_header_without_oom() {
        let tmp_file = std::env::temp_dir().join(format!("test_ann_corrupt_{}.bin", std::process::id()));
        let mut buf = Vec::new();
        buf.extend_from_slice(ANN_MAGIC);
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        std::fs::write(&tmp_file, &buf).unwrap();
        assert!(TierBPartitionedIndex::load_from_disk(&tmp_file, 1).is_err());
        let _ = std::fs::remove_file(&tmp_file);
    }
}
