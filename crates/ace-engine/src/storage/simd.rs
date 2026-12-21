use half::f16;
use std::collections::HashMap;

#[derive(Clone)]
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
        self.chunk_ids
            .iter()
            .enumerate()
            .map(|(slot, &cid)| (cid, &self.data_f16[slot * self.dim..(slot + 1) * self.dim]))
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
        if vec.is_empty() || (self.dim != 0 && vec.len() != self.dim) {
            return false;
        }
        let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
        if !norm_sq.is_finite() || norm_sq < 1e-12 {
            return false;
        }
        if self.dim == 0 {
            self.dim = vec.len();
        }
        let inv_norm = 1.0 / norm_sq.sqrt();
        let encoded: Vec<u16> = vec
            .iter()
            .map(|&x| f16::from_f32((x as f64 * inv_norm) as f32).to_bits())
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

        scored.sort_by(|a, b| {
            // `total_cmp` keeps a strict total order even if a score is NaN, avoiding
            // Rust's sort_by order-consistency panic.
            b.1.total_cmp(&a.1)
                // Duplicate chunks share one vector and score identically; tie-break by chunk id
                // so the reply order does not depend on load order.
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(k);
        scored
    }
}

/// Exact dot product between an f16 bit slice and an f32 slice.
///
/// Dispatches at runtime to the widest kernel the CPU offers: AVX2+FMA+F16C on x86_64
/// (`VCVTPH2PS` + `VFMADD`), NEON `FCVTL` on aarch64, 4-way unrolled scalar everywhere
/// else. Both hardware conversions are exact for every f16 value including subnormals,
/// so only accumulation order differs between kernels; `dot_f16_f32_scalar` stays the
/// reference implementation the tests compare against.
#[inline]
pub fn dot_f16_f32(a_bits: &[u16], b: &[f32]) -> f32 {
    assert_eq!(
        a_bits.len(),
        b.len(),
        "dot_f16_f32 operands must have equal length"
    );
    #[cfg(target_arch = "x86_64")]
    {
        if x86_kernel_is_avx2() {
            // SAFETY: the probe above verified avx2, fma and f16c are present, which is
            // exactly the feature set `dot_f16_f32_avx2` is compiled for.
            return unsafe { dot_f16_f32_avx2(a_bits, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: ARMv8-A AArch64 mandates Advanced SIMD, and FCVTL (the f16 -> f32
        // widening conversion) is a v8.0 base instruction -- the *optional* fp16
        // extension only covers scalar half-precision arithmetic. No probe needed.
        unsafe { dot_f16_f32_neon(a_bits, b) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        dot_f16_f32_scalar(a_bits, b)
    }
    #[cfg(target_arch = "x86_64")]
    {
        dot_f16_f32_scalar(a_bits, b)
    }
}

fn dot_f16_f32_scalar(a_bits: &[u16], b: &[f32]) -> f32 {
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

// The CPUID probe is ~100 ns but `dot_f16_f32` runs per vector (per chunk, per query),
// so the verdict is cached in an atomic after the first call. Relaxed ordering is fine:
// every value it can hold is a final, idempotent answer.
#[cfg(target_arch = "x86_64")]
static X86_KERNEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(target_arch = "x86_64")]
fn x86_kernel_is_avx2() -> bool {
    use std::sync::atomic::Ordering;
    const SCALAR: u8 = 1;
    const AVX2: u8 = 2;
    match X86_KERNEL.load(Ordering::Relaxed) {
        AVX2 => true,
        SCALAR => false,
        _ => {
            let has = std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
                && std::arch::is_x86_feature_detected!("f16c");
            X86_KERNEL.store(if has { AVX2 } else { SCALAR }, Ordering::Relaxed);
            has
        }
    }
}

/// 16 lanes per iteration: two `VCVTPH2PS` widen f16 pairs to f32, two `VFMADD`
/// accumulate against the query vector. The tail runs on the scalar reference loop.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn dot_f16_f32_avx2(a_bits: &[u16], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let mut acc = _mm256_setzero_ps();
    let chunks16 = a_bits.len() / 16;
    for i in 0..chunks16 {
        let base = i * 16;
        let a_lo = _mm_loadu_si128(a_bits.as_ptr().add(base) as *const __m128i);
        let a_hi = _mm_loadu_si128(a_bits.as_ptr().add(base + 8) as *const __m128i);
        let v_lo = _mm256_cvtph_ps(a_lo);
        let v_hi = _mm256_cvtph_ps(a_hi);
        acc = _mm256_fmadd_ps(v_lo, _mm256_loadu_ps(b.as_ptr().add(base)), acc);
        acc = _mm256_fmadd_ps(v_hi, _mm256_loadu_ps(b.as_ptr().add(base + 8)), acc);
    }
    let lo128 = _mm256_castps256_ps128(acc);
    let hi128 = _mm256_extractf128_ps(acc, 1);
    let s = _mm_add_ps(lo128, hi128);
    let s = _mm_hadd_ps(s, s);
    let s = _mm_hadd_ps(s, s);
    let head = _mm_cvtss_f32(s);
    let tail = chunks16 * 16;
    head + dot_f16_f32_scalar(&a_bits[tail..], &b[tail..])
}

/// Widen the low/high halves of eight f16 lanes to two f32 vectors in one go.
///
/// Rust's `float16x4_t` / `vcvt_f32_f16` intrinsics are still gated on unstable
/// `stdarch_neon_f16` (rust#136306), but the instruction itself -- FCVTL/FCVTL2 -- is
/// base ARMv8-A, so inline asm reaches the same codegen on stable. A shift-based
/// conversion is not an alternative: f16 and f32 exponent fields have different
/// widths/biases, so only the hardware conversion is exact for subnormals.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn fcvtl_pair(
    h: std::arch::aarch64::uint16x8_t,
) -> (
    std::arch::aarch64::float32x4_t,
    std::arch::aarch64::float32x4_t,
) {
    let lo: std::arch::aarch64::float32x4_t;
    let hi: std::arch::aarch64::float32x4_t;
    std::arch::asm!(
        "fcvtl {lo:v}.4s, {h:v}.4h",
        "fcvtl2 {hi:v}.4s, {h:v}.8h",
        lo = out(vreg) lo,
        hi = out(vreg) hi,
        h = in(vreg) h,
    );
    (lo, hi)
}

/// 8 lanes per iteration: one FCVTL pair widens the f16 block, two FMLA accumulate
/// against the query vector. The tail runs on the scalar reference loop.
#[cfg(target_arch = "aarch64")]
unsafe fn dot_f16_f32_neon(a_bits: &[u16], b: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let mut acc = vdupq_n_f32(0.0);
    let chunks8 = a_bits.len() / 8;
    for i in 0..chunks8 {
        let base = i * 8;
        let h = vld1q_u16(a_bits.as_ptr().add(base));
        let (lo, hi) = fcvtl_pair(h);
        acc = vfmaq_f32(acc, lo, vld1q_f32(b.as_ptr().add(base)));
        acc = vfmaq_f32(acc, hi, vld1q_f32(b.as_ptr().add(base + 4)));
    }
    let head = vaddvq_f32(acc);
    let tail = chunks8 * 8;
    head + dot_f16_f32_scalar(&a_bits[tail..], &b[tail..])
}

pub fn encode_f32_to_f16_bytes(vec: &[f32]) -> Vec<u8> {
    let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
    let inv_norm = if norm_sq.is_finite() && norm_sq > 1e-12 {
        1.0 / norm_sq.sqrt()
    } else {
        1.0
    };
    let mut out = Vec::with_capacity(vec.len() * 2);
    for &x in vec {
        let bits = f16::from_f32((x as f64 * inv_norm) as f32).to_bits();
        out.extend_from_slice(&bits.to_le_bytes());
    }
    out
}

pub fn decode_f16_bytes_to_u16(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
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

    /// A cheap deterministic LCG keeps this test free of a rand dependency while still
    /// exercising full-precision and denormal-producing mantissas.
    fn lcg() -> impl FnMut() -> f32 {
        let mut state = 0x853c_49e6_748f_ea9bu64;
        move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }

    /// Every dispatched kernel must agree with the scalar reference within the PRD's
    /// 1e-6 relative tolerance. Dimension choices deliberately hit both SIMD widths
    /// (8/16) plus tails: a dim that skips the tail would never execute the scalar
    /// remainder loop that trims the last odd lanes.
    #[test]
    fn test_dispatched_dot_matches_the_scalar_reference_within_1e6() {
        let mut next = lcg();
        for dim in [1usize, 3, 7, 8, 9, 15, 16, 17, 64, 1024, 1027] {
            let a: Vec<f32> = (0..dim).map(|_| next()).collect();
            let b: Vec<f32> = (0..dim).map(|_| next()).collect();
            let a_bits: Vec<u16> = a.iter().map(|&x| f16::from_f32(x).to_bits()).collect();
            let scalar = dot_f16_f32_scalar(&a_bits, &b);
            let dispatched = dot_f16_f32(&a_bits, &b);
            assert!(
                (dispatched - scalar).abs() <= scalar.abs().max(1e-6) * 1e-6,
                "dim={dim}: scalar={scalar} dispatched={dispatched}"
            );
        }
    }

    /// 0x0003 is an f16 subnormal (3 * 2^-24). A bit-shift conversion or a
    /// flush-to-zero path would return 0 (or a wildly wrong exponent) for it; the
    /// hardware conversions FCVTL / VCVTPH2PS are exact, and so must the kernels be.
    /// 16 lanes guarantee the value sits inside an AVX2 block, not the scalar tail.
    #[test]
    fn test_a_subnormal_f16_lane_contributes_exactly_not_zero() {
        let mut a_bits = [0u16; 16];
        a_bits[0] = 0x0003;
        let b = [2.0f32; 16];
        let expect = f16::from_bits(0x0003).to_f32() * 2.0;
        assert_eq!(dot_f16_f32(&a_bits, &b), expect);
        assert_eq!(dot_f16_f32_scalar(&a_bits, &b), expect);
    }

    /// Negative zero and the largest finite f16 must survive the widening too: the
    /// sign of zero is observable through `is_sign_negative`, and 0x7bff is the value
    /// closest to overflowing the f16 range, where a sloppy exponent fixup would flip
    /// it to infinity. 0x0400 is the smallest *normal* f16, the exponent-1 edge.
    #[test]
    fn test_negative_zero_and_max_f16_survive_the_widening() {
        let a_bits = [0x8000u16, 0x7bff, 0x0000, 0x0400, 0, 0, 0, 0];
        let b = [1.0f32; 8];
        let simd = dot_f16_f32(&a_bits, &b);
        let scalar = dot_f16_f32_scalar(&a_bits, &b);
        assert_eq!(simd, scalar, "kernels must agree on finite lanes");
        assert_eq!(
            simd,
            f16::from_bits(0x7bff).to_f32() + f16::from_bits(0x0400).to_f32(),
            "expected max f16 plus min normal f16, got {simd}"
        );
    }

    /// A dimension that is not a multiple of the SIMD width must still rank correctly
    /// through `search_top_k`, exercising the tail path under the store's own plumbing.
    #[test]
    fn test_search_ranks_correctly_with_an_unaligned_dimension() {
        let dim = 13;
        let mut store = MemoryVectorStore::new(dim);
        let mut axis0 = vec![0.0f32; dim];
        axis0[0] = 1.0;
        let mut axis12 = vec![0.0f32; dim];
        axis12[12] = 1.0;
        assert!(store.upsert_f32(10, &axis0));
        assert!(store.upsert_f32(20, &axis12));
        let mut query = vec![0.0f32; dim];
        query[12] = 0.9;
        query[0] = 0.1;
        let top = store.search_top_k(&query, 1);
        assert_eq!(top[0].0, 20, "the tail-region vector must win");
    }

    /// Identical vectors (duplicate chunks share one cached vector) score exactly the same,
    /// so the order must not depend on which chunk id happened to be loaded first.
    #[test]
    fn test_equal_scoring_vectors_tie_break_by_chunk_id() {
        let mut store = MemoryVectorStore::new(4);
        assert!(store.upsert_f32(20, &[1.0, 0.0, 0.0, 0.0]));
        assert!(store.upsert_f32(10, &[1.0, 0.0, 0.0, 0.0]));
        let top = store.search_top_k(&[1.0, 0.0, 0.0, 0.0], 2);
        let ids: Vec<i64> = top.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![10, 20]);
    }

    #[test]
    fn test_large_finite_vectors_normalize_without_f16_infinity() {
        let bytes = encode_f32_to_f16_bytes(&[1e20, 0.0, 0.0, 0.0]);
        let bits = decode_f16_bytes_to_u16(&bytes);
        assert_eq!(bits.len(), 4);
        assert!((f16::from_bits(bits[0]).to_f32() - 1.0).abs() < 1e-3);
        assert!(bits.iter().all(|&b| f16::from_bits(b).to_f32().is_finite()));

        let mut store = MemoryVectorStore::new(0);
        assert!(!store.upsert_f32(1, &[0.0, 0.0, 0.0, 0.0]));
        assert!(store.upsert_f32(2, &[1.0, 0.0]));
    }
}
