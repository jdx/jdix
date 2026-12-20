//! IEEE-754 binary64 to JSON decimal conversion matching `nlohmann/json`'s
//! `detail::to_chars` (Grisu2 digits plus fixed/exponent layout).
//!
//! # Provenance and License
//!
//! Ported from `include/nlohmann/detail/conversions/to_chars.hpp` in
//! `nlohmann/json` (<https://github.com/nlohmann/json>), tag `v3.12.0`,
//! commit `55f93686c01528224f448c19128836e7df245f72`, which adapts Florian
//! Loitsch's Grisu2 reference implementation ("Printing Floating-Point Numbers
//! Quickly and Accurately with Integers", PLDI 2010).
//!
//! SPDX-FileCopyrightText: 2009 Florian Loitsch <https://florian.loitsch.com/>
//! SPDX-FileCopyrightText: 2013 - 2025 Niels Lohmann <https://nlohmann.me>
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//!
//! Local changes: specialized from C++ templates to `f64` in safe Rust, writing
//! directly into a `String` instead of raw pointer buffers (`memset`/`memmove`),
//! while preserving the exact `diyfp` 64-bit Grisu2 arithmetic, 79-entry cached
//! power table, `grisu2_round`, and `format_buffer` (`min_exp = -4`,
//! `max_exp = 15`) layout.

const ALPHA: i32 = -60;
const GAMMA: i32 = -32;

#[derive(Clone, Copy)]
struct DiyFp {
    f: u64,
    e: i32,
}

impl DiyFp {
    const fn new(f: u64, e: i32) -> Self {
        Self { f, e }
    }

    fn sub(x: Self, y: Self) -> Self {
        debug_assert_eq!(x.e, y.e);
        debug_assert!(x.f >= y.f);
        Self::new(x.f - y.f, x.e)
    }

    fn mul(x: Self, y: Self) -> Self {
        let u_lo = x.f & 0xFFFF_FFFF;
        let u_hi = x.f >> 32;
        let v_lo = y.f & 0xFFFF_FFFF;
        let v_hi = y.f >> 32;

        let p0 = u_lo * v_lo;
        let p1 = u_lo * v_hi;
        let p2 = u_hi * v_lo;
        let p3 = u_hi * v_hi;

        let p0_hi = p0 >> 32;
        let p1_lo = p1 & 0xFFFF_FFFF;
        let p1_hi = p1 >> 32;
        let p2_lo = p2 & 0xFFFF_FFFF;
        let p2_hi = p2 >> 32;

        let mut q = p0_hi + p1_lo + p2_lo;
        q += 1_u64 << 31; // round, ties up

        let h = p3 + p2_hi + p1_hi + (q >> 32);
        Self::new(h, x.e + y.e + 64)
    }

    fn normalize(mut x: Self) -> Self {
        debug_assert_ne!(x.f, 0);
        let shift = x.f.leading_zeros();
        x.f <<= shift;
        x.e -= shift as i32;
        x
    }

    fn normalize_to(x: Self, target_exponent: i32) -> Self {
        let delta = x.e - target_exponent;
        debug_assert!(delta >= 0);
        let shift = delta as u32;
        debug_assert_eq!((x.f << shift) >> shift, x.f);
        Self::new(x.f << shift, target_exponent)
    }
}

struct Boundaries {
    w: DiyFp,
    minus: DiyFp,
    plus: DiyFp,
}

fn compute_boundaries(value: f64) -> Boundaries {
    debug_assert!(value.is_finite() && value > 0.0);

    const PRECISION: u32 = f64::MANTISSA_DIGITS; // 53 (includes hidden bit)
    const BIAS: i32 = f64::MAX_EXP - 1 + (PRECISION as i32 - 1); // 1075
    const MIN_EXP: i32 = 1 - BIAS; // -1074
    const HIDDEN_BIT: u64 = 1_u64 << (PRECISION - 1);

    let bits = value.to_bits();
    let e = bits >> (PRECISION - 1);
    let f = bits & (HIDDEN_BIT - 1);

    let v = if e == 0 {
        DiyFp::new(f, MIN_EXP)
    } else {
        DiyFp::new(f + HIDDEN_BIT, e as i32 - BIAS)
    };

    let lower_boundary_is_closer = f == 0 && e > 1;
    let m_plus = DiyFp::new((2 * v.f) + 1, v.e - 1);
    let m_minus = if lower_boundary_is_closer {
        DiyFp::new((4 * v.f) - 1, v.e - 2)
    } else {
        DiyFp::new((2 * v.f) - 1, v.e - 1)
    };

    let w_plus = DiyFp::normalize(m_plus);
    let w_minus = DiyFp::normalize_to(m_minus, w_plus.e);

    Boundaries {
        w: DiyFp::normalize(v),
        minus: w_minus,
        plus: w_plus,
    }
}

// (f, e, k) where c = f * 2^e ~= 10^k.
const CACHED_POWERS: [(u64, i32, i32); 79] = [
    (0xAB70_FE17_C79A_C6CA, -1060, -300),
    (0xFF77_B1FC_BEBC_DC4F, -1034, -292),
    (0xBE56_91EF_416B_D60C, -1007, -284),
    (0x8DD0_1FAD_907F_FC3C, -980, -276),
    (0xD351_5C28_3155_9A83, -954, -268),
    (0x9D71_AC8F_ADA6_C9B5, -927, -260),
    (0xEA9C_2277_23EE_8BCB, -901, -252),
    (0xAECC_4991_4078_536D, -874, -244),
    (0x823C_1279_5DB6_CE57, -847, -236),
    (0xC210_9436_4DFB_5637, -821, -228),
    (0x9096_EA6F_3848_984F, -794, -220),
    (0xD774_85CB_2582_3AC7, -768, -212),
    (0xA086_CFCD_97BF_97F4, -741, -204),
    (0xEF34_0A98_172A_ACE5, -715, -196),
    (0xB238_67FB_2A35_B28E, -688, -188),
    (0x84C8_D4DF_D2C6_3F3B, -661, -180),
    (0xC5DD_4427_1AD3_CDBA, -635, -172),
    (0x936B_9FCE_BB25_C996, -608, -164),
    (0xDBAC_6C24_7D62_A584, -582, -156),
    (0xA3AB_6658_0D5F_DAF6, -555, -148),
    (0xF3E2_F893_DEC3_F126, -529, -140),
    (0xB5B5_ADA8_AAFF_80B8, -502, -132),
    (0x8762_5F05_6C7C_4A8B, -475, -124),
    (0xC9BC_FF60_34C1_3053, -449, -116),
    (0x964E_858C_91BA_2655, -422, -108),
    (0xDFF9_7724_7029_7EBD, -396, -100),
    (0xA6DF_BD9F_B8E5_B88F, -369, -92),
    (0xF8A9_5FCF_8874_7D94, -343, -84),
    (0xB944_7093_8FA8_9BCF, -316, -76),
    (0x8A08_F0F8_BF0F_156B, -289, -68),
    (0xCDB0_2555_6531_31B6, -263, -60),
    (0x993F_E2C6_D07B_7FAC, -236, -52),
    (0xE45C_10C4_2A2B_3B06, -210, -44),
    (0xAA24_2499_6973_92D3, -183, -36),
    (0xFD87_B5F2_8300_CA0E, -157, -28),
    (0xBCE5_0864_9211_1AEB, -130, -20),
    (0x8CBC_CC09_6F50_88CC, -103, -12),
    (0xD1B7_1758_E219_652C, -77, -4),
    (0x9C40_0000_0000_0000, -50, 4),
    (0xE8D4_A510_0000_0000, -24, 12),
    (0xAD78_EBC5_AC62_0000, 3, 20),
    (0x813F_3978_F894_0984, 30, 28),
    (0xC097_CE7B_C907_15B3, 56, 36),
    (0x8F7E_32CE_7BEA_5C70, 83, 44),
    (0xD5D2_38A4_ABE9_8068, 109, 52),
    (0x9F4F_2726_179A_2245, 136, 60),
    (0xED63_A231_D4C4_FB27, 162, 68),
    (0xB0DE_6538_8CC8_ADA8, 189, 76),
    (0x83C7_088E_1AAB_65DB, 216, 84),
    (0xC45D_1DF9_4271_1D9A, 242, 92),
    (0x924D_692C_A61B_E758, 269, 100),
    (0xDA01_EE64_1A70_8DEA, 295, 108),
    (0xA26D_A399_9AEF_774A, 322, 116),
    (0xF209_787B_B47D_6B85, 348, 124),
    (0xB454_E4A1_79DD_1877, 375, 132),
    (0x865B_8692_5B9B_C5C2, 402, 140),
    (0xC835_53C5_C896_5D3D, 428, 148),
    (0x952A_B45C_FA97_A0B3, 455, 156),
    (0xDE46_9FBD_99A0_5FE3, 481, 164),
    (0xA59B_C234_DB39_8C25, 508, 172),
    (0xF6C6_9A72_A398_9F5C, 534, 180),
    (0xB7DC_BF53_54E9_BECE, 561, 188),
    (0x88FC_F317_F222_41E2, 588, 196),
    (0xCC20_CE9B_D35C_78A5, 614, 204),
    (0x9816_5AF3_7B21_53DF, 641, 212),
    (0xE2A0_B5DC_971F_303A, 667, 220),
    (0xA8D9_D153_5CE3_B396, 694, 228),
    (0xFB9B_7CD9_A4A7_443C, 720, 236),
    (0xBB76_4C4C_A7A4_4410, 747, 244),
    (0x8BAB_8EEF_B640_9C1A, 774, 252),
    (0xD01F_EF10_A657_842C, 800, 260),
    (0x9B10_A4E5_E991_3129, 827, 268),
    (0xE710_9BFB_A19C_0C9D, 853, 276),
    (0xAC28_20D9_623B_F429, 880, 284),
    (0x8044_4B5E_7AA7_CF85, 907, 292),
    (0xBF21_E440_03AC_DD2D, 933, 300),
    (0x8E67_9C2F_5E44_FF8F, 960, 308),
    (0xD433_179D_9C8C_B841, 986, 316),
    (0x9E19_DB92_B4E3_1BA9, 1013, 324),
];

fn get_cached_power_for_binary_exponent(e: i32) -> (DiyFp, i32) {
    const MIN_DEC_EXP: i32 = -300;
    const DEC_STEP: i32 = 8;

    debug_assert!((-1500..=1500).contains(&e));
    let f = ALPHA - e - 1;
    let k = ((f * 78913) / (1 << 18)) + i32::from(f > 0);
    let index = (-MIN_DEC_EXP + k + (DEC_STEP - 1)) / DEC_STEP;
    debug_assert!(index >= 0 && (index as usize) < CACHED_POWERS.len());

    let (cf, ce, ck) = CACHED_POWERS[index as usize];
    debug_assert!(ALPHA <= ce + e + 64);
    debug_assert!(GAMMA >= ce + e + 64);
    (DiyFp::new(cf, ce), ck)
}

fn find_largest_pow10(n: u32) -> (i32, u32) {
    if n >= 1_000_000_000 {
        (10, 1_000_000_000)
    } else if n >= 100_000_000 {
        (9, 100_000_000)
    } else if n >= 10_000_000 {
        (8, 10_000_000)
    } else if n >= 1_000_000 {
        (7, 1_000_000)
    } else if n >= 100_000 {
        (6, 100_000)
    } else if n >= 10_000 {
        (5, 10_000)
    } else if n >= 1_000 {
        (4, 1_000)
    } else if n >= 100 {
        (3, 100)
    } else if n >= 10 {
        (2, 10)
    } else {
        (1, 1)
    }
}

fn grisu2_round(buf: &mut [u8], len: usize, dist: u64, delta: u64, mut rest: u64, ten_k: u64) {
    debug_assert!(len >= 1);
    debug_assert!(dist <= delta);
    debug_assert!(rest <= delta);
    debug_assert!(ten_k > 0);

    while rest < dist
        && delta - rest >= ten_k
        && (rest + ten_k < dist || dist - rest > rest + ten_k - dist)
    {
        debug_assert_ne!(buf[len - 1], b'0');
        buf[len - 1] -= 1;
        rest += ten_k;
    }
}

fn grisu2_digit_gen(
    buffer: &mut [u8; 24],
    m_minus: DiyFp,
    w: DiyFp,
    m_plus: DiyFp,
    mut decimal_exponent: i32,
) -> (usize, i32) {
    debug_assert!(m_plus.e >= ALPHA && m_plus.e <= GAMMA);

    let mut delta = DiyFp::sub(m_plus, m_minus).f;
    let mut dist = DiyFp::sub(m_plus, w).f;

    let shift = (-m_plus.e) as u32;
    let one_f = 1_u64 << shift;

    let mut p1 = (m_plus.f >> shift) as u32;
    let mut p2 = m_plus.f & (one_f - 1);
    debug_assert!(p1 > 0);

    let (k, mut pow10) = find_largest_pow10(p1);
    let mut length = 0;
    let mut n = k;
    while n > 0 {
        let d = p1 / pow10;
        let r = p1 % pow10;
        debug_assert!(d <= 9);
        buffer[length] = b'0' + d as u8;
        length += 1;

        p1 = r;
        n -= 1;

        let rest = (u64::from(p1) << shift) + p2;
        if rest <= delta {
            decimal_exponent += n;
            let ten_n = u64::from(pow10) << shift;
            grisu2_round(buffer, length, dist, delta, rest, ten_n);
            return (length, decimal_exponent);
        }

        pow10 /= 10;
    }

    debug_assert!(p2 > delta);
    let mut m = 0;
    loop {
        debug_assert!(p2 <= u64::MAX / 10);
        p2 *= 10;
        let d = p2 >> shift;
        let r = p2 & (one_f - 1);
        debug_assert!(d <= 9);
        buffer[length] = b'0' + d as u8;
        length += 1;

        p2 = r;
        m += 1;

        delta *= 10;
        dist *= 10;
        if p2 <= delta {
            break;
        }
    }

    decimal_exponent -= m;
    grisu2_round(buffer, length, dist, delta, p2, one_f);
    (length, decimal_exponent)
}

fn grisu2(buf: &mut [u8; 24], value: f64) -> (usize, i32) {
    let bounds = compute_boundaries(value);
    debug_assert_eq!(bounds.plus.e, bounds.minus.e);
    debug_assert_eq!(bounds.plus.e, bounds.w.e);

    let (c_minus_k, cached_k) = get_cached_power_for_binary_exponent(bounds.plus.e);

    let w = DiyFp::mul(bounds.w, c_minus_k);
    let w_minus = DiyFp::mul(bounds.minus, c_minus_k);
    let w_plus = DiyFp::mul(bounds.plus, c_minus_k);

    let m_minus = DiyFp::new(w_minus.f + 1, w_minus.e);
    let m_plus = DiyFp::new(w_plus.f - 1, w_plus.e);

    grisu2_digit_gen(buf, m_minus, w, m_plus, -cached_k)
}

fn append_exponent(out: &mut String, mut e: i32) {
    debug_assert!(e > -1000 && e < 1000);
    if e < 0 {
        e = -e;
        out.push('-');
    } else {
        out.push('+');
    }
    let k = e as u32;
    if k < 10 {
        out.push('0');
        out.push(char::from(b'0' + k as u8));
    } else if k < 100 {
        out.push(char::from(b'0' + (k / 10) as u8));
        out.push(char::from(b'0' + (k % 10) as u8));
    } else {
        out.push(char::from(b'0' + (k / 100) as u8));
        let rem = k % 100;
        out.push(char::from(b'0' + (rem / 10) as u8));
        out.push(char::from(b'0' + (rem % 10) as u8));
    }
}

/// Format a finite `f64` into `out` using `nlohmann/json`'s Grisu2 digits and
/// fixed/exponent layout (`min_exp = -4`, `max_exp = 15`).
pub(crate) fn write_float(out: &mut String, mut value: f64) {
    debug_assert!(value.is_finite());
    if value.is_sign_negative() {
        value = -value;
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return;
    }

    let mut buf = [0_u8; 24];
    let (len, decimal_exponent) = grisu2(&mut buf, value);
    let digits = std::str::from_utf8(&buf[..len]).expect("ASCII decimal digits");

    const MIN_EXP: i32 = -4;
    const MAX_EXP: i32 = f64::DIGITS as i32; // 15

    let k = len as i32;
    let n = k + decimal_exponent;

    if k <= n && n <= MAX_EXP {
        out.push_str(digits);
        out.extend(std::iter::repeat_n('0', (n - k) as usize));
        out.push_str(".0");
    } else if 0 < n && n <= MAX_EXP {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if MIN_EXP < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-n) as usize));
        out.push_str(digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        append_exponent(out, n - 1);
    }
}
