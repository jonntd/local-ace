use half::f16;
use std::collections::HashMap;

pub struct MemoryVectorStore {
    dim: usize,
    chunk_ids: Vec<i64>,
    id_to_slot: HashMap<i64, usize>,
    data_f16: Vec<u16>,
}

impl MemoryVectorStore {
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            chunk_ids: Vec::new(),
            id_to_slot: HashMap::new(),
            data_f16: Vec::new(),
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.chunk_ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunk_ids.is_empty()
    }

    pub fn iter_raw_f16(&self) -> impl Iterator<Item = (i64, &[u16])> {
        self.chunk_ids.iter().enumerate().map(|(slot, &cid)| {
            (cid, &self.data_f16[slot * self.dim..(slot + 1) * self.dim])
        })
    }

    pub fn upsert_f16_bits(&mut self, chunk_id: i64, bits: &[u16]) -> bool {
        if self.dim == 0 {
            self.dim = bits.len();
        }
        if bits.len() != self.dim || self.dim == 0 {
            return false;
        }
        if let Some(&slot) = self.id_to_slot.get(&chunk_id) {
            let start = slot * self.dim;
            self.data_f16[start..start + self.dim].copy_from_slice(bits);
        } else {
            let slot = self.chunk_ids.len();
            self.chunk_ids.push(chunk_id);
            self.id_to_slot.insert(chunk_id, slot);
            self.data_f16.extend_from_slice(bits);
        }
        true
    }

    pub fn upsert_f32(&mut self, chunk_id: i64, vec: &[f32]) -> bool {
        if self.dim == 0 {
            self.dim = vec.len();
        }
        if vec.len() != self.dim || self.dim == 0 {
            return false;
        }
        let norm_sq: f32 = vec.iter().map(|x| x * x).sum();
        if !norm_sq.is_finite() || norm_sq < 1e-12 {
            return false;
        }
        let inv_norm = 1.0 / norm_sq.sqrt();
        let encoded: Vec<u16> = vec
            .iter()
            .map(|&x| f16::from_f32(x * inv_norm).to_bits())
            .collect();
        self.upsert_f16_bits(chunk_id, &encoded)
    }

    pub fn remove(&mut self, chunk_id: i64) {
        if let Some(slot) = self.id_to_slot.remove(&chunk_id) {
            let last_slot = self.chunk_ids.len() - 1;
            if slot != last_slot {
                let moved_id = self.chunk_ids[last_slot];
                self.chunk_ids[slot] = moved_id;
                self.id_to_slot.insert(moved_id, slot);
                let dst = slot * self.dim;
                let src = last_slot * self.dim;
                for i in 0..self.dim {
                    self.data_f16[dst + i] = self.data_f16[src + i];
                }
            }
            self.chunk_ids.pop();
            self.data_f16.truncate(self.chunk_ids.len() * self.dim);
        }
    }

    pub fn search_top_k(&self, query: &[f32], k: usize) -> Vec<(i64, f32)> {
        self.search_top_k_filtered(query, k, |_| true)
    }

    pub fn search_top_k_filtered<F>(&self, query: &[f32], k: usize, mut allow: F) -> Vec<(i64, f32)>
    where
        F: FnMut(i64) -> bool,
    {
        if self.is_empty() || query.len() != self.dim || k == 0 {
            return Vec::new();
        }
        let norm_sq: f32 = query.iter().map(|x| x * x).sum();
        if !norm_sq.is_finite() || norm_sq < 1e-12 {
            return Vec::new();
        }
        let inv_norm = 1.0 / norm_sq.sqrt();
        let q_norm: Vec<f32> = query.iter().map(|&x| x * inv_norm).collect();

        let mut scored: Vec<(i64, f32)> = self
            .chunk_ids
            .iter()
            .enumerate()
            .filter_map(|(slot, &cid)| {
                if !allow(cid) {
                    return None;
                }
                let slice = &self.data_f16[slot * self.dim..(slot + 1) * self.dim];
                let score = dot_f16_f32(slice, &q_norm);
                Some((cid, score))
            })
            .collect();

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(k);
        scored
    }
}

#[inline]
pub fn dot_f16_f32(a_bits: &[u16], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let chunks = a_bits.len() / 4;
    for i in 0..chunks {
        let base = i * 4;
        s0 += f16::from_bits(a_bits[base]).to_f32() * b[base];
        s1 += f16::from_bits(a_bits[base + 1]).to_f32() * b[base + 1];
        s2 += f16::from_bits(a_bits[base + 2]).to_f32() * b[base + 2];
        s3 += f16::from_bits(a_bits[base + 3]).to_f32() * b[base + 3];
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    for i in (chunks * 4)..a_bits.len() {
        sum += f16::from_bits(a_bits[i]).to_f32() * b[i];
    }
    sum
}

pub fn encode_f32_to_f16_bytes(vec: &[f32]) -> Vec<u8> {
    let norm_sq: f32 = vec.iter().map(|x| x * x).sum();
    let inv_norm = if norm_sq.is_finite() && norm_sq > 1e-12 {
        1.0 / norm_sq.sqrt()
    } else {
        1.0
    };
    let mut out = Vec::with_capacity(vec.len() * 2);
    for &x in vec {
        let bits = f16::from_f32(x * inv_norm).to_bits();
        out.extend_from_slice(&bits.to_le_bytes());
    }
    out
}

pub fn decode_f16_bytes_to_u16(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>().0.iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simd_store_upsert_and_remove() {
        let mut store = MemoryVectorStore::new(4);
        assert!(store.upsert_f32(10, &[1.0, 0.0, 0.0, 0.0]));
        assert!(store.upsert_f32(20, &[0.0, 1.0, 0.0, 0.0]));
        let top = store.search_top_k(&[0.9, 0.1, 0.0, 0.0], 1);
        assert_eq!(top[0].0, 10);
        store.remove(10);
        assert_eq!(store.len(), 1);
        let top2 = store.search_top_k(&[0.9, 0.1, 0.0, 0.0], 1);
        assert_eq!(top2[0].0, 20);
    }
}
