//! Eight-lane vectors. The kernels are written once against `Simd` and compiled for AVX2
//! and for plain arrays, which run anywhere.

/// # Safety
/// Every method needs the CPU features of the implementing type, and pointer arguments
/// must be valid for eight elements. Methods are `inline(always)` so that they take on the
/// features of the `#[target_feature]` function they end up in.
pub trait Simd: Copy {
    /// Eight `f32`.
    type F: Copy;
    /// Eight `f64`.
    type D: Copy;

    unsafe fn splat(v: f32) -> Self::F;
    unsafe fn load(p: *const f32) -> Self::F;
    unsafe fn store(p: *mut f32, v: Self::F);
    unsafe fn add(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn sub(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn mul(a: Self::F, b: Self::F) -> Self::F;
    /// a * b + c
    unsafe fn mul_add(a: Self::F, b: Self::F, c: Self::F) -> Self::F;
    /// c - a * b
    unsafe fn neg_mul_add(a: Self::F, b: Self::F, c: Self::F) -> Self::F;
    unsafe fn max(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn sqrt(a: Self::F) -> Self::F;
    /// 1 / sqrt(a) where a >= floor, otherwise 0.
    unsafe fn inv_sqrt(a: Self::F, floor: Self::F) -> Self::F;
    /// Bit i is set where a >= b.
    unsafe fn ge(a: Self::F, b: Self::F) -> u32;
    /// Eight RGBA pixels to luma * 1000 - 127500.
    unsafe fn luma(p: *const u8) -> Self::F;
    unsafe fn transpose(rows: &mut [Self::F; 8]);

    unsafe fn widen(v: Self::F) -> Self::D;
    unsafe fn narrow(v: Self::D) -> Self::F;
    unsafe fn dsplat(v: f64) -> Self::D;
    unsafe fn dload(p: *const f64) -> Self::D;
    unsafe fn dstore(p: *mut f64, v: Self::D);
    unsafe fn dadd(a: Self::D, b: Self::D) -> Self::D;
    unsafe fn dsub(a: Self::D, b: Self::D) -> Self::D;
    unsafe fn dmul(a: Self::D, b: Self::D) -> Self::D;
}

pub fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[derive(Clone, Copy)]
pub struct Portable;

macro_rules! lanes {
    ($i:ident => $e:expr) => {{
        let mut out = [Default::default(); 8];
        let mut $i = 0;
        while $i < 8 {
            out[$i] = $e;
            $i += 1;
        }
        out
    }};
}

impl Simd for Portable {
    type F = [f32; 8];
    type D = [f64; 8];

    #[inline(always)]
    unsafe fn splat(v: f32) -> [f32; 8] {
        [v; 8]
    }
    #[inline(always)]
    unsafe fn load(p: *const f32) -> [f32; 8] {
        unsafe { p.cast::<[f32; 8]>().read_unaligned() }
    }
    #[inline(always)]
    unsafe fn store(p: *mut f32, v: [f32; 8]) {
        unsafe { p.cast::<[f32; 8]>().write_unaligned(v) }
    }
    #[inline(always)]
    unsafe fn add(a: [f32; 8], b: [f32; 8]) -> [f32; 8] {
        lanes!(i => a[i] + b[i])
    }
    #[inline(always)]
    unsafe fn sub(a: [f32; 8], b: [f32; 8]) -> [f32; 8] {
        lanes!(i => a[i] - b[i])
    }
    #[inline(always)]
    unsafe fn mul(a: [f32; 8], b: [f32; 8]) -> [f32; 8] {
        lanes!(i => a[i] * b[i])
    }
    #[inline(always)]
    unsafe fn mul_add(a: [f32; 8], b: [f32; 8], c: [f32; 8]) -> [f32; 8] {
        lanes!(i => a[i] * b[i] + c[i])
    }
    #[inline(always)]
    unsafe fn neg_mul_add(a: [f32; 8], b: [f32; 8], c: [f32; 8]) -> [f32; 8] {
        lanes!(i => c[i] - a[i] * b[i])
    }
    #[inline(always)]
    unsafe fn max(a: [f32; 8], b: [f32; 8]) -> [f32; 8] {
        lanes!(i => if a[i] > b[i] { a[i] } else { b[i] })
    }
    #[inline(always)]
    unsafe fn sqrt(a: [f32; 8]) -> [f32; 8] {
        lanes!(i => a[i].sqrt())
    }
    #[inline(always)]
    unsafe fn inv_sqrt(a: [f32; 8], floor: [f32; 8]) -> [f32; 8] {
        lanes!(i => if a[i] >= floor[i] { 1.0 / a[i].sqrt() } else { 0.0 })
    }
    #[inline(always)]
    unsafe fn ge(a: [f32; 8], b: [f32; 8]) -> u32 {
        let mut mask = 0;
        for i in 0..8 {
            mask |= u32::from(a[i] >= b[i]) << i;
        }
        mask
    }
    #[inline(always)]
    unsafe fn luma(p: *const u8) -> [f32; 8] {
        let p = unsafe { p.cast::<[[u8; 4]; 8]>().read_unaligned() };
        lanes!(i => {
            let [r, g, b, _] = p[i];
            (299 * r as i32 + 587 * g as i32 + 114 * b as i32 - 127_500) as f32
        })
    }
    #[inline(always)]
    unsafe fn transpose(rows: &mut [[f32; 8]; 8]) {
        let old = *rows;
        *rows = lanes!(i => lanes!(j => old[j][i]));
    }

    #[inline(always)]
    unsafe fn widen(v: [f32; 8]) -> [f64; 8] {
        lanes!(i => v[i] as f64)
    }
    #[inline(always)]
    unsafe fn narrow(v: [f64; 8]) -> [f32; 8] {
        lanes!(i => v[i] as f32)
    }
    #[inline(always)]
    unsafe fn dsplat(v: f64) -> [f64; 8] {
        [v; 8]
    }
    #[inline(always)]
    unsafe fn dload(p: *const f64) -> [f64; 8] {
        unsafe { p.cast::<[f64; 8]>().read_unaligned() }
    }
    #[inline(always)]
    unsafe fn dstore(p: *mut f64, v: [f64; 8]) {
        unsafe { p.cast::<[f64; 8]>().write_unaligned(v) }
    }
    #[inline(always)]
    unsafe fn dadd(a: [f64; 8], b: [f64; 8]) -> [f64; 8] {
        lanes!(i => a[i] + b[i])
    }
    #[inline(always)]
    unsafe fn dsub(a: [f64; 8], b: [f64; 8]) -> [f64; 8] {
        lanes!(i => a[i] - b[i])
    }
    #[inline(always)]
    unsafe fn dmul(a: [f64; 8], b: [f64; 8]) -> [f64; 8] {
        lanes!(i => a[i] * b[i])
    }
}

#[cfg(target_arch = "x86_64")]
pub use avx::Avx;

#[cfg(target_arch = "x86_64")]
mod avx {
    use super::Simd;
    use std::arch::x86_64::*;

    /// Needs AVX2 and FMA.
    #[derive(Clone, Copy)]
    pub struct Avx;

    // SAFETY of the blocks below: the trait's contract hands the caller both duties, the
    // CPU features and the pointers.
    impl Simd for Avx {
        type F = __m256;
        type D = (__m256d, __m256d);

        #[inline(always)]
        unsafe fn splat(v: f32) -> __m256 {
            unsafe { _mm256_set1_ps(v) }
        }
        #[inline(always)]
        unsafe fn load(p: *const f32) -> __m256 {
            unsafe { _mm256_loadu_ps(p) }
        }
        #[inline(always)]
        unsafe fn store(p: *mut f32, v: __m256) {
            unsafe { _mm256_storeu_ps(p, v) }
        }
        #[inline(always)]
        unsafe fn add(a: __m256, b: __m256) -> __m256 {
            unsafe { _mm256_add_ps(a, b) }
        }
        #[inline(always)]
        unsafe fn sub(a: __m256, b: __m256) -> __m256 {
            unsafe { _mm256_sub_ps(a, b) }
        }
        #[inline(always)]
        unsafe fn mul(a: __m256, b: __m256) -> __m256 {
            unsafe { _mm256_mul_ps(a, b) }
        }
        #[inline(always)]
        unsafe fn mul_add(a: __m256, b: __m256, c: __m256) -> __m256 {
            unsafe { _mm256_fmadd_ps(a, b, c) }
        }
        #[inline(always)]
        unsafe fn neg_mul_add(a: __m256, b: __m256, c: __m256) -> __m256 {
            unsafe { _mm256_fnmadd_ps(a, b, c) }
        }
        #[inline(always)]
        unsafe fn max(a: __m256, b: __m256) -> __m256 {
            unsafe { _mm256_max_ps(a, b) }
        }
        #[inline(always)]
        unsafe fn sqrt(a: __m256) -> __m256 {
            unsafe { _mm256_sqrt_ps(a) }
        }
        #[inline(always)]
        unsafe fn inv_sqrt(a: __m256, floor: __m256) -> __m256 {
            unsafe {
                _mm256_and_ps(
                    _mm256_cmp_ps::<_CMP_GE_OQ>(a, floor),
                    _mm256_div_ps(_mm256_set1_ps(1.0), _mm256_sqrt_ps(a)),
                )
            }
        }
        #[inline(always)]
        unsafe fn ge(a: __m256, b: __m256) -> u32 {
            unsafe { _mm256_movemask_ps(_mm256_cmp_ps::<_CMP_GE_OQ>(a, b)) as u32 }
        }
        #[inline(always)]
        unsafe fn luma(p: *const u8) -> __m256 {
            unsafe {
                let p = _mm256_loadu_si256(p.cast());
                let byte = _mm256_set1_epi32(0x00ff_00ff);
                let rb = _mm256_madd_epi16(
                    _mm256_and_si256(p, byte),
                    _mm256_set1_epi32(114 << 16 | 299),
                );
                // The upper half of each pair is alpha, weighted with zero.
                let g = _mm256_madd_epi16(
                    _mm256_and_si256(_mm256_srli_epi32::<8>(p), byte),
                    _mm256_set1_epi32(587),
                );
                let v = _mm256_add_epi32(rb, g);
                _mm256_cvtepi32_ps(_mm256_sub_epi32(v, _mm256_set1_epi32(127_500)))
            }
        }
        #[inline(always)]
        unsafe fn transpose(r: &mut [__m256; 8]) {
            unsafe {
                let a0 = _mm256_unpacklo_ps(r[0], r[1]);
                let a1 = _mm256_unpackhi_ps(r[0], r[1]);
                let a2 = _mm256_unpacklo_ps(r[2], r[3]);
                let a3 = _mm256_unpackhi_ps(r[2], r[3]);
                let a4 = _mm256_unpacklo_ps(r[4], r[5]);
                let a5 = _mm256_unpackhi_ps(r[4], r[5]);
                let a6 = _mm256_unpacklo_ps(r[6], r[7]);
                let a7 = _mm256_unpackhi_ps(r[6], r[7]);
                let b0 = _mm256_shuffle_ps::<0x44>(a0, a2);
                let b1 = _mm256_shuffle_ps::<0xee>(a0, a2);
                let b2 = _mm256_shuffle_ps::<0x44>(a1, a3);
                let b3 = _mm256_shuffle_ps::<0xee>(a1, a3);
                let b4 = _mm256_shuffle_ps::<0x44>(a4, a6);
                let b5 = _mm256_shuffle_ps::<0xee>(a4, a6);
                let b6 = _mm256_shuffle_ps::<0x44>(a5, a7);
                let b7 = _mm256_shuffle_ps::<0xee>(a5, a7);
                r[0] = _mm256_permute2f128_ps::<0x20>(b0, b4);
                r[1] = _mm256_permute2f128_ps::<0x20>(b1, b5);
                r[2] = _mm256_permute2f128_ps::<0x20>(b2, b6);
                r[3] = _mm256_permute2f128_ps::<0x20>(b3, b7);
                r[4] = _mm256_permute2f128_ps::<0x31>(b0, b4);
                r[5] = _mm256_permute2f128_ps::<0x31>(b1, b5);
                r[6] = _mm256_permute2f128_ps::<0x31>(b2, b6);
                r[7] = _mm256_permute2f128_ps::<0x31>(b3, b7);
            }
        }

        #[inline(always)]
        unsafe fn widen(v: __m256) -> Self::D {
            unsafe {
                (
                    _mm256_cvtps_pd(_mm256_castps256_ps128(v)),
                    _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(v)),
                )
            }
        }
        #[inline(always)]
        unsafe fn narrow(v: Self::D) -> __m256 {
            unsafe { _mm256_set_m128(_mm256_cvtpd_ps(v.1), _mm256_cvtpd_ps(v.0)) }
        }
        #[inline(always)]
        unsafe fn dsplat(v: f64) -> Self::D {
            unsafe { (_mm256_set1_pd(v), _mm256_set1_pd(v)) }
        }
        #[inline(always)]
        unsafe fn dload(p: *const f64) -> Self::D {
            unsafe { (_mm256_loadu_pd(p), _mm256_loadu_pd(p.add(4))) }
        }
        #[inline(always)]
        unsafe fn dstore(p: *mut f64, v: Self::D) {
            unsafe {
                _mm256_storeu_pd(p, v.0);
                _mm256_storeu_pd(p.add(4), v.1);
            }
        }
        #[inline(always)]
        unsafe fn dadd(a: Self::D, b: Self::D) -> Self::D {
            unsafe { (_mm256_add_pd(a.0, b.0), _mm256_add_pd(a.1, b.1)) }
        }
        #[inline(always)]
        unsafe fn dsub(a: Self::D, b: Self::D) -> Self::D {
            unsafe { (_mm256_sub_pd(a.0, b.0), _mm256_sub_pd(a.1, b.1)) }
        }
        #[inline(always)]
        unsafe fn dmul(a: Self::D, b: Self::D) -> Self::D {
            unsafe { (_mm256_mul_pd(a.0, b.0), _mm256_mul_pd(a.1, b.1)) }
        }
    }
}
