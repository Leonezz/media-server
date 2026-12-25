//! Pure-Rust ITU-T G.722 two-band SB-ADPCM encoder and decoder with 24-tap QMF filter bank.

#[cfg(feature = "decode")]
use crate::G722Mode;

/// ITU-T G.722 24-tap symmetric QMF even-indexed taps (`g[0], g[2], ..., g[22]`, sum = 4096).
const QMF_EVEN: [i32; 12] = [3, -11, 12, 32, -210, 951, 3876, -805, 362, -156, 53, -11];
/// ITU-T G.722 24-tap symmetric QMF odd-indexed taps (`g[1], g[3], ..., g[23]`, sum = 4096).
const QMF_ODD: [i32; 12] = [-11, 53, -156, 362, -805, 3876, 951, -210, 32, 12, -11, 3];

/// Lower sub-band decision thresholds (`Q6`, ITU-T G.722 Table 5).
const Q6: [i32; 32] = [
    0, 35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940,
    1023, 1121, 1219, 1339, 1458, 1612, 1765, 1980, 2195, 2557, 2919, 0, 0,
];

/// 6-bit lower quantizer scale factor adaptation (`WL`, ITU-T G.722 Table 8).
const WL: [i32; 8] = [-60, 3042, 1198, 538, 334, 172, 58, -30];

/// Map 4-bit code to 3-bit index for `WL` (`RL42`, ITU-T G.722 Table 8).
const RL42: [usize; 16] = [0, 7, 6, 5, 4, 3, 2, 1, 7, 6, 5, 4, 3, 2, 1, 0];

/// Upper sub-band 2-bit quantizer levels (`QQ2`, ITU-T G.722 Table 9).
const QQ2: [i32; 4] = [-740, -161, 161, 740];

/// Upper sub-band scale factor adaptation (`WH`, ITU-T G.722 Table 10).
const WH: [i32; 4] = [798, -214, -214, 798];

/// Inverse log base-2 lookup (`ILB`, ITU-T G.722 Table 11).
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834,
    2896, 2960, 3025, 3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];

/// ITU-T G.722 SB-ADPCM band state (pole/zero adaptive predictor).
#[derive(Debug, Clone)]
struct BandState {
    s: i32,
    sp: i32,
    sz: i32,
    r: [i32; 3],
    a: [i32; 3],
    b: [i32; 7],
    d: [i32; 7],
    p: [i32; 3],
    nbl: i32,
    det: i32,
}

impl BandState {
    fn new(initial_det: i32) -> Self {
        Self {
            s: 0,
            sp: 0,
            sz: 0,
            r: [0; 3],
            a: [0; 3],
            b: [0; 7],
            d: [0; 7],
            p: [0; 3],
            nbl: 0,
            det: initial_det,
        }
    }

    fn predict(&mut self) {
        let mut sz = 0i64;
        for i in 1..=6 {
            sz += (self.d[i] as i64) * (self.b[i] as i64);
        }
        self.sz = (sz >> 14) as i32;
        self.sp = (((self.r[1] as i64) * (self.a[1] as i64)
            + (self.r[2] as i64) * (self.a[2] as i64))
            >> 14) as i32;
        self.s = (self.sp + self.sz).clamp(-16_384, 16_383);
    }

    fn adapt_lower(&mut self, dq: i32, il_4bit: u8) {
        for i in (1..=6).rev() {
            let delta = if dq == 0 {
                0
            } else if (dq ^ self.d[i]) >= 0 {
                128
            } else {
                -128
            };
            self.b[i] = self.b[i] - (self.b[i] >> 8) + delta;
            self.d[i] = self.d[i - 1];
        }
        self.d[1] = dq;

        let p0 = (dq + self.sz).clamp(-16_384, 16_383);
        let p1 = self.p[1];
        let p2 = self.p[2];
        let sgp0 = p0 >> 31;
        let sgp1 = p1 >> 31;
        let sgp2 = p2 >> 31;
        let a1_delta = if p0 == 0 || p1 == 0 {
            0
        } else if sgp0 == sgp1 {
            192
        } else {
            -192
        };
        let mut a2_upd = if sgp0 == sgp1 { -self.a[1] } else { self.a[1] };
        a2_upd = (a2_upd >> 5).clamp(-128, 128);
        let a2_sign = if p0 == 0 || p2 == 0 {
            0
        } else if sgp0 == sgp2 {
            128
        } else {
            -128
        };
        self.a[2] = (self.a[2] - (self.a[2] >> 7) + a2_upd + a2_sign).clamp(-12_288, 12_288);
        let a1_lim = 15_360 - self.a[2];
        self.a[1] = (self.a[1] - (self.a[1] >> 8) + a1_delta).clamp(-a1_lim, a1_lim);

        self.p[2] = self.p[1];
        self.p[1] = p0;
        self.r[2] = self.r[1];
        self.r[1] = (self.s + dq).clamp(-16_384, 16_383);

        // Log scale factor update (`logscl` + `scalel`).
        let wd = (self.nbl * 127) >> 7;
        let idx = RL42[(il_4bit & 0x0F) as usize];
        self.nbl = (wd + WL[idx]).clamp(0, 18_432);
        let wd1 = (self.nbl >> 6) & 31;
        let wd2 = self.nbl >> 11;
        let shift = (8 - wd2).max(0);
        self.det = (ILB[wd1 as usize] >> shift).max(32);
    }

    fn adapt_upper(&mut self, dq: i32, ih: u8) {
        for i in (1..=6).rev() {
            let delta = if dq == 0 {
                0
            } else if (dq ^ self.d[i]) >= 0 {
                128
            } else {
                -128
            };
            self.b[i] = self.b[i] - (self.b[i] >> 8) + delta;
            self.d[i] = self.d[i - 1];
        }
        self.d[1] = dq;

        let p0 = (dq + self.sz).clamp(-16_384, 16_383);
        let p1 = self.p[1];
        let p2 = self.p[2];
        let a1_delta = if p0 == 0 || p1 == 0 {
            0
        } else if (p0 ^ p1) >= 0 {
            192
        } else {
            -192
        };
        let a2_upd = ((if (p0 ^ p1) >= 0 {
            -self.a[1]
        } else {
            self.a[1]
        }) >> 5)
            .clamp(-128, 128);
        let a2_sign = if p0 == 0 || p2 == 0 {
            0
        } else if (p0 ^ p2) >= 0 {
            128
        } else {
            -128
        };
        self.a[2] = (self.a[2] - (self.a[2] >> 7) + a2_upd + a2_sign).clamp(-12_288, 12_288);
        let a1_lim = 15_360 - self.a[2];
        self.a[1] = (self.a[1] - (self.a[1] >> 8) + a1_delta).clamp(-a1_lim, a1_lim);

        self.p[2] = self.p[1];
        self.p[1] = p0;
        self.r[2] = self.r[1];
        self.r[1] = (self.s + dq).clamp(-16_384, 16_383);

        let wd = (self.nbl * 127) >> 7;
        self.nbl = (wd + WH[(ih & 0x03) as usize]).clamp(0, 22_528);
        let wd1 = (self.nbl >> 6) & 31;
        let wd2 = self.nbl >> 11;
        let shift = (10 - wd2).max(0);
        self.det = (ILB[wd1 as usize] >> shift).max(8);
    }
}

/// Quantize lower sub-band residual into a 6-bit sign-magnitude-ordered index (`0..=63`)
/// matching symmetric inverse quantization `inv_quant_lower`.
fn quant_lower_6(el: i32, detl: i32) -> u8 {
    let mag = el.unsigned_abs() as i32;
    let mut idx = 0usize;
    while idx < 30 {
        let decis = (Q6[idx + 1] * detl) >> 12;
        if mag <= decis {
            break;
        }
        idx += 1;
    }
    // Codes 32..=63 represent positive indices 0..=31; 0..=31 represent negative indices 0..=31.
    if el < 0 { idx as u8 } else { (32 + idx) as u8 }
}

fn inv_quant_lower(il: u8, detl: i32, lower_bits: u8) -> (i32, u8) {
    let masked = match lower_bits {
        6 => il & 0x3F,
        5 => il & 0x3E,
        _ => il & 0x3C,
    };
    let sign = if masked < 32 { -1 } else { 1 };
    let mag_idx = (masked & 31) as usize;
    let dq_mag = if mag_idx == 0 {
        (17 * detl) >> 12
    } else if mag_idx < 30 {
        (((Q6[mag_idx] + Q6[mag_idx + 1]) / 2) * detl) >> 12
    } else {
        (3_100 * detl) >> 12
    };
    let il_4bit = (mag_idx >> 2) as u8 | if sign < 0 { 0 } else { 8 };
    (sign * dq_mag, il_4bit)
}

fn quant_upper_2(eh: i32, deth: i32) -> u8 {
    let decis = (564 * deth) >> 12;
    let mag = eh.unsigned_abs() as i32;
    if eh < 0 {
        if mag > decis { 0 } else { 1 }
    } else if mag > decis {
        3
    } else {
        2
    }
}

fn inv_quant_upper(ih: u8, deth: i32) -> i32 {
    (QQ2[(ih & 0x03) as usize] * deth) >> 12
}

/// Stateful ITU-T G.722 Mode 1 (64 kbps) SB-ADPCM encoder (`16 kHz` PCM pairs -> `8 kHz` codewords).
///
/// Only ITU-T G.722 Mode 1 (64 kbps, 8 bits/sample-pair: 6-bit lower band + 2-bit upper band)
/// is implemented, matching RFC 3551 §4.5.2.
#[derive(Debug, Clone)]
pub struct G722Encoder {
    tx_qmf: [i32; 24],
    low: BandState,
    high: BandState,
}

impl Default for G722Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl G722Encoder {
    pub fn new() -> Self {
        Self {
            tx_qmf: [0; 24],
            low: BandState::new(32),
            high: BandState::new(8),
        }
    }

    pub fn encode(&mut self, pcm: &[i16], out: &mut Vec<u8>) {
        out.reserve(pcm.len() / 2);
        for pair in pcm.as_chunks::<2>().0 {
            out.push(self.encode_pair(pair[0], pair[1]));
        }
    }

    fn encode_pair(&mut self, s0: i16, s1: i16) -> u8 {
        self.tx_qmf.rotate_right(2);
        // Chronological order: newest sample (s1) at index 0, older sample (s0) at index 1.
        self.tx_qmf[0] = i32::from(s1);
        self.tx_qmf[1] = i32::from(s0);

        let mut acc_even = 0i64;
        let mut acc_odd = 0i64;
        for k in 0..12 {
            acc_even += i64::from(QMF_EVEN[k]) * i64::from(self.tx_qmf[2 * k]);
            acc_odd += i64::from(QMF_ODD[k]) * i64::from(self.tx_qmf[2 * k + 1]);
        }
        let xl = ((acc_even + acc_odd) >> 13).clamp(-16_384, 16_383) as i32;
        let xh = ((acc_even - acc_odd) >> 13).clamp(-16_384, 16_383) as i32;

        self.low.predict();
        let il = quant_lower_6(xl - self.low.s, self.low.det);
        let (dql, il4) = inv_quant_lower(il, self.low.det, 6);
        self.low.adapt_lower(dql, il4);

        self.high.predict();
        let ih = quant_upper_2(xh - self.high.s, self.high.det);
        let dqh = inv_quant_upper(ih, self.high.det);
        self.high.adapt_upper(dqh, ih);

        ((ih & 0x03) << 6) | (il & 0x3F)
    }
}

/// Stateful ITU-T G.722 SB-ADPCM decoder (`8 kHz` codewords -> `16 kHz` PCM pairs).
#[cfg(feature = "decode")]
#[derive(Debug, Clone)]
pub struct G722Decoder {
    mode: G722Mode,
    rx_qmf_even: [i32; 12],
    rx_qmf_odd: [i32; 12],
    low: BandState,
    high: BandState,
}

#[cfg(feature = "decode")]
impl G722Decoder {
    pub fn new(mode: G722Mode) -> Self {
        Self {
            mode,
            rx_qmf_even: [0; 12],
            rx_qmf_odd: [0; 12],
            low: BandState::new(32),
            high: BandState::new(8),
        }
    }

    pub fn decode(&mut self, input: &[u8], out: &mut Vec<i16>) {
        out.reserve(input.len() * 2);
        for &code in input {
            let [s0, s1] = self.decode_codeword(code);
            out.push(s0);
            out.push(s1);
        }
    }

    fn decode_codeword(&mut self, code: u8) -> [i16; 2] {
        let ih = (code >> 6) & 0x03;
        let il = code & 0x3F;

        self.low.predict();
        let (dql, il4) = inv_quant_lower(il, self.low.det, self.mode.lower_bits());
        let rl = (self.low.s + dql).clamp(-16_384, 16_383);
        self.low.adapt_lower(dql, il4);

        self.high.predict();
        let dqh = inv_quant_upper(ih, self.high.det);
        let rh = (self.high.s + dqh).clamp(-16_384, 16_383);
        self.high.adapt_upper(dqh, ih);

        self.rx_qmf_even.rotate_right(1);
        self.rx_qmf_odd.rotate_right(1);
        self.rx_qmf_even[0] = rl + rh;
        self.rx_qmf_odd[0] = rl - rh;

        let mut xout1 = 0i64;
        let mut xout2 = 0i64;
        for k in 0..12 {
            xout1 += i64::from(QMF_EVEN[k]) * i64::from(self.rx_qmf_even[k]);
            xout2 += i64::from(QMF_ODD[k]) * i64::from(self.rx_qmf_odd[k]);
        }
        let s0 = (xout1 >> 12).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
        let s1 = (xout2 >> 12).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
        [s0, s1]
    }
}
