// Derived from vp8-decoder 0.1.3 src/idct.rs. See LICENSE-MIT and NOTICE.
// Preserve the signed result immediately before the predictor add and clip.

const COSPI8SQRT2MINUS1: i32 = 20091;
const SINPI8SQRT2: i32 = 35468;

#[inline(always)]
fn mul_sin(x: i32) -> i32 {
    (x * SINPI8SQRT2) >> 16
}

#[inline(always)]
fn mul_cos(x: i32) -> i32 {
    x + ((x * COSPI8SQRT2MINUS1) >> 16)
}

pub(super) fn residual(coeffs: &[i16; 16]) -> [i32; 16] {
    let mut result = [0; 16];
    let mut tmp = [0i16; 16];
    // Vertical pass (columns).
    for i in 0..4 {
        let ip0 = coeffs[i] as i32;
        let ip4 = coeffs[4 + i] as i32;
        let ip8 = coeffs[8 + i] as i32;
        let ip12 = coeffs[12 + i] as i32;
        let a1 = ip0 + ip8;
        let b1 = ip0 - ip8;
        let c1 = mul_sin(ip4) - mul_cos(ip12);
        let d1 = mul_cos(ip4) + mul_sin(ip12);
        tmp[i] = (a1 + d1) as i16;
        tmp[12 + i] = (a1 - d1) as i16;
        tmp[4 + i] = (b1 + c1) as i16;
        tmp[8 + i] = (b1 - c1) as i16;
    }
    // Horizontal pass (rows).
    for r in 0..4 {
        let ip = &tmp[r * 4..r * 4 + 4];
        let a1 = ip[0] as i32 + ip[2] as i32;
        let b1 = ip[0] as i32 - ip[2] as i32;
        let c1 = mul_sin(ip[1] as i32) - mul_cos(ip[3] as i32);
        let d1 = mul_cos(ip[1] as i32) + mul_sin(ip[3] as i32);
        let o0 = ((a1 + d1 + 4) >> 3) as i16 as i32;
        let o3 = ((a1 - d1 + 4) >> 3) as i16 as i32;
        let o1 = ((b1 + c1 + 4) >> 3) as i16 as i32;
        let o2 = ((b1 - c1 + 4) >> 3) as i16 as i32;
        result[r * 4..r * 4 + 4].copy_from_slice(&[o0, o1, o2, o3]);
    }
    result
}
