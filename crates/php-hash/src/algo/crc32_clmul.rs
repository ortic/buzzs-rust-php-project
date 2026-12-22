// Derived from php-src ext/standard/crc32_x86.c. Similarity metric to original: 42%
//   Copyright © The PHP Group and Contributors. Author: Frank Du <frank.du@intel.com>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The CRC-32 flavours by folding 16-byte blocks with the carry-less
//! multiplication (`crc32_x86_simd_update`; "Fast CRC Computation for
//! Generic Polynomials Using PCLMULQDQ", V. Gopal, E. Ozturk, et al.,
//! 2009). The table loops of `checksum.rs` take the bytes left over, and
//! everything on a CPU without the instruction.

use std::arch::x86_64::{
    __m128i, _mm_clmulepi64_si128, _mm_cvtsi32_si128, _mm_extract_epi32, _mm_loadu_si128,
    _mm_move_epi64, _mm_set_epi64x, _mm_set_epi8, _mm_shuffle_epi32, _mm_shuffle_epi8,
    _mm_slli_si128, _mm_srli_si128, _mm_xor_si128,
};

/// `crc32_pclmul_consts`: the folding constants of a polynomial, each pair
/// low half first.
pub(crate) struct Consts {
    k1k2: [i64; 2],
    k3k4: [i64; 2],
    k5k6: [i64; 2],
    /// The Barrett constant and the polynomial.
    u_px: [i64; 2],
}

/// `X86_CRC32`: polynomial 0x04C11DB7, most significant bit first.
pub(crate) static CRC32: Consts = Consts {
    k1k2: [0x0000_e622_8b11, 0x0000_8833_794c],
    k3k4: [0x0000_e8a4_5605, 0x0000_c5b9_cd4c],
    k5k6: [0x0000_490d_678d, 0x0000_f200_aa66],
    u_px: [0x0001_04d1_01df, 0x0001_04c1_1db7],
};

/// `X86_CRC32B`: the same polynomial reflected.
pub(crate) static CRC32B: Consts = Consts {
    k1k2: [0x0001_5444_2bd4, 0x0001_c6e4_1596],
    k3k4: [0x0001_7519_97d0, 0x0000_ccaa_009e],
    k5k6: [0x0001_63cd_6124, 0x0001_db71_0640],
    u_px: [0x0001_f701_1641, 0x0001_db71_0641],
};

/// `X86_CRC32C`: polynomial 0x1EDC6F41 reflected.
pub(crate) static CRC32C: Consts = Consts {
    k1k2: [0x0000_740e_ef02, 0x0000_9e4a_ddf8],
    k3k4: [0x0000_f20c_0dfe, 0x0001_4cd0_0bd6],
    k5k6: [0x0000_dd45_aab8, 0],
    u_px: [0x0000_dea7_13f1, 0x0001_05ec_76f0],
};

/// Whether this CPU has what [`fold`] needs.
#[inline]
pub(crate) fn available() -> bool {
    std::arch::is_x86_feature_detected!("pclmulqdq")
        && std::arch::is_x86_feature_detected!("sse4.2")
}

/// Block `i` of `p`, its bytes turned around for the CRC that takes the
/// most significant bit first.
#[inline]
#[target_feature(enable = "sse2,ssse3")]
fn load<const REFLECTED: bool>(p: &[[u8; 16]], i: usize) -> __m128i {
    // SAFETY: 16 bytes are read from a `[u8; 16]`, at any alignment.
    let x = unsafe { _mm_loadu_si128(p[i].as_ptr().cast()) };
    if REFLECTED {
        x
    } else {
        _mm_shuffle_epi8(
            x,
            _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15),
        )
    }
}

/// `x` moved on by the distance of the constants `k`, onto `next`.
#[inline]
#[target_feature(enable = "sse2,pclmulqdq")]
fn onto(x: __m128i, k: __m128i, next: __m128i) -> __m128i {
    let low = _mm_clmulepi64_si128::<0x00>(x, k);
    let high = _mm_clmulepi64_si128::<0x11>(x, k);
    _mm_xor_si128(_mm_xor_si128(high, next), low)
}

/// The CRC register `crc` after `blocks` (`crc32_pclmul_reflected_batch`,
/// or `crc32_pclmul_batch` when not `REFLECTED`); as it is for none.
#[target_feature(enable = "sse2,ssse3,sse4.1,pclmulqdq")]
pub(crate) fn fold<const REFLECTED: bool>(crc: u32, blocks: &[[u8; 16]], c: &Consts) -> u32 {
    let pair = |k: &[i64; 2]| _mm_set_epi64x(k[1], k[0]);
    let Some((first, mut rest)) = blocks.split_first() else {
        return crc;
    };
    let start = _mm_cvtsi32_si128(crc.cast_signed());
    let start = if REFLECTED {
        start
    } else {
        _mm_slli_si128::<12>(start)
    };
    let mut x = _mm_xor_si128(load::<REFLECTED>(std::slice::from_ref(first), 0), start);
    let k34 = pair(&c.k3k4);
    if let Some((next, more)) = rest.split_at_checked(3) {
        // Four blocks side by side, then one onto the next.
        let mut y = [0, 1, 2].map(|i| load::<REFLECTED>(next, i));
        let k12 = pair(&c.k1k2);
        let mut fours = more.chunks_exact(4);
        for four in &mut fours {
            x = onto(x, k12, load::<REFLECTED>(four, 0));
            y[0] = onto(y[0], k12, load::<REFLECTED>(four, 1));
            y[1] = onto(y[1], k12, load::<REFLECTED>(four, 2));
            y[2] = onto(y[2], k12, load::<REFLECTED>(four, 3));
        }
        for y in y {
            x = onto(x, k34, y);
        }
        rest = fours.remainder();
    }
    for i in 0..rest.len() {
        x = onto(x, k34, load::<REFLECTED>(rest, i));
    }
    let (k56, u) = (pair(&c.k5k6), pair(&c.u_px));
    if REFLECTED {
        // 128 bits to 96, to 64, and the Barrett reduction to 32.
        let x = _mm_xor_si128(_mm_srli_si128::<8>(x), _mm_clmulepi64_si128::<0x10>(x, k34));
        let x = _mm_xor_si128(
            _mm_shuffle_epi32::<0xf9>(x),
            _mm_clmulepi64_si128::<0x00>(_mm_shuffle_epi32::<0xfc>(x), k56),
        );
        let q = _mm_clmulepi64_si128::<0x00>(_mm_shuffle_epi32::<0xf3>(x), u);
        let q = _mm_clmulepi64_si128::<0x10>(q, u);
        _mm_extract_epi32::<2>(_mm_xor_si128(q, _mm_slli_si128::<4>(x))).cast_unsigned()
    } else {
        let x = _mm_xor_si128(
            _mm_srli_si128::<4>(_mm_slli_si128::<8>(x)),
            _mm_clmulepi64_si128::<0x11>(x, k56),
        );
        let x = _mm_xor_si128(x, _mm_clmulepi64_si128::<0x01>(x, k56));
        let q = _mm_srli_si128::<4>(_mm_move_epi64(x));
        let q = _mm_srli_si128::<4>(_mm_clmulepi64_si128::<0x00>(q, u));
        let q = _mm_clmulepi64_si128::<0x10>(q, u);
        _mm_extract_epi32::<0>(_mm_xor_si128(q, x)).cast_unsigned()
    }
}
