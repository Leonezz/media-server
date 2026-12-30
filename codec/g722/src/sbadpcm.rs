//! ITU-T G.722 (1988, with Erratum 1) two-band SB-ADPCM, §§5–6.

use crate::G722Codeword;
#[cfg(feature = "decode")]
use crate::G722Mode;

// Table 11. The odd polyphase coefficients are the even ones in reverse.
const QMF_EVEN: [i32; 12] = [3, -11, 12, 32, -210, 951, 3876, -805, 362, -156, 53, -11];

#[derive(Debug, Clone, Default)]
struct Qmf {
    history: [[i16; 2]; QMF_EVEN.len()],
}

impl Qmf {
    fn filter(&mut self, pair: [i16; 2]) -> [i32; 2] {
        self.history.rotate_right(1);
        self.history[0] = pair;
        // Each phase has an absolute coefficient sum below 8192.
        let mut even = 0;
        let mut odd = 0;
        for (i, &[a, b]) in self.history.iter().enumerate() {
            even += i32::from(a) * QMF_EVEN[i];
            odd += i32::from(b) * QMF_EVEN[QMF_EVEN.len() - 1 - i];
        }
        [even, odd]
    }

    fn split(&mut self, [first, second]: [i16; 2]) -> [i16; 2] {
        let [a, b] = self.filter([second, first]);
        // Q13 coefficients and one extra bit for full-range signed PCM.
        [a + b, a - b].map(|v| (v >> 14).clamp(-16_384, 16_383) as i16)
    }

    #[cfg(feature = "decode")]
    fn combine(&mut self, low: i16, high: i16) -> [i16; 2] {
        let rl = low.clamp(-16_384, 16_383);
        let rh = high.clamp(-16_384, 16_383);
        self.filter([rl - rh, rl + rh])
            .map(|v| (v >> 11).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
    }
}

// Table 14, including the corrected QQ4 and WL addresses in Erratum 1 §3.
const Q6: [i16; 29] = [
    35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940, 1023,
    1121, 1219, 1339, 1458, 1612, 1765, 1980, 2195, 2557, 2919,
];
const QQ4: [i16; 8] = [0, 150, 323, 530, 786, 1121, 1612, 2557];
const WL: [i16; 8] = [-60, -30, 58, 172, 334, 538, 1198, 3042];

#[cfg(feature = "decode")]
const QQ6: [i16; 31] = [
    0, 17, 54, 91, 130, 170, 211, 254, 300, 347, 396, 447, 501, 558, 618, 682, 750, 822, 899, 982,
    1072, 1170, 1279, 1399, 1535, 1689, 1873, 2088, 2376, 2738, 3101,
];
#[cfg(feature = "decode")]
const QQ5: [i16; 16] = [
    0, 35, 110, 190, 276, 370, 473, 587, 714, 858, 1023, 1219, 1458, 1765, 2195, 2919,
];

const Q2: i16 = 564;
// Table 21 gives the sign in the high bit and the smaller interval in the low bit.
const QQ2: [i16; 4] = [-926, -202, 926, 202];
const WH: [i16; 2] = [798, -214];

// Table 15, method 2.
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834,
    2896, 2960, 3025, 3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];

// §6.2 arithmetic. Truncate each product separately before saturated addition.
fn mul_q15(a: i16, b: i16) -> i16 {
    ((i32::from(a) * i32::from(b)) >> 15).min(i32::from(i16::MAX)) as i16
}

fn scaled(level: i16, det: i16) -> i16 {
    mul_q15(level << 3, det)
}

fn decision_magnitude(error: i16) -> i16 {
    // QUANTL and QUANTH use |error| - 1 for negative differences.
    if error < 0 { !error } else { error }
}

fn quant_lower_6(error: i16, det: i16) -> u8 {
    let magnitude = decision_magnitude(error);
    // Ties select the larger interval, skipping any collapsed intervals.
    let mil = 1 + Q6.partition_point(|&q| scaled(q, det) <= magnitude) as u8;
    // Table 16 wraps the two smallest negative intervals above the positive codes.
    match (error < 0, mil) {
        (false, _) => 62 - mil,
        (true, 1 | 2) => 64 - mil,
        (true, _) => 34 - mil,
    }
}

fn quant_upper_2(error: i16, det: i16) -> u8 {
    let small = decision_magnitude(error) < scaled(Q2, det);
    (u8::from(error >= 0) << 1) | u8::from(small)
}

fn inv_quant_upper(ih: u8, det: i16) -> i16 {
    scaled(QQ2[usize::from(ih)], det)
}

// Tables 18 and 19 also define the reconstruction of transmission-error codes.
#[cfg(feature = "decode")]
fn lower_level_6(il: u8) -> i16 {
    let il = usize::from(il);
    match il {
        0..=3 => -QQ6[1],
        4..=31 => -QQ6[34 - il],
        32..=61 => QQ6[62 - il],
        _ => -QQ6[64 - il],
    }
}

#[cfg(feature = "decode")]
fn lower_level_5(il: u8) -> i16 {
    match usize::from(il >> 1) {
        0 | 1 | 31 => -QQ5[1],
        n @ 2..=15 => -QQ5[17 - n],
        n => QQ5[31 - n],
    }
}

fn lower_feedback(il: u8) -> (i16, i16) {
    // Table 17. The two refinement bits never feed back into the predictor or scale.
    const IL4: [usize; 16] = [0, 7, 6, 5, 4, 3, 2, 1, 7, 6, 5, 4, 3, 2, 1, 0];
    let i = IL4[usize::from(il >> 2)];
    let level = if il < 32 { -QQ4[i] } else { QQ4[i] };
    (level, WL[i])
}

#[derive(Debug, Clone, Default)]
struct Predictor {
    signal: i16,
    zero: i16,
    poles: [i16; 2],
    zeros: [i16; 6],
    differences: [i16; 6],
    partial_signs: [bool; 2],
    reconstructed: i16,
}

impl Predictor {
    // §§6.2.1.4 and 6.2.2.4 use the same second-order pole and sixth-order zero sections.
    fn advance(&mut self, difference: i16) -> i16 {
        let reconstructed = self.signal.saturating_add(difference);
        let negative = self.zero.saturating_add(difference) < 0;
        let [previous, older] = self.partial_signs;
        self.partial_signs = [negative, previous];

        let [a1, a2] = self.poles;
        let slope = a1.saturating_mul(4);
        let correction = if negative == previous {
            slope.saturating_neg()
        } else {
            slope
        };
        let a2 =
            (mul_q15(a2, 32_512) + (correction >> 7) + if negative == older { 128 } else { -128 })
                .clamp(-12_288, 12_288);
        let limit = 15_360 - a2;
        let a1 = (mul_q15(a1, 32_640) + if negative == previous { 192 } else { -192 })
            .clamp(-limit, limit);
        self.poles = [a1, a2];
        let pole = mul_q15(a1, reconstructed.saturating_mul(2))
            .saturating_add(mul_q15(a2, self.reconstructed.saturating_mul(2)));
        self.reconstructed = reconstructed;

        let gain = if difference == 0 { 0 } else { 128 };
        for (b, &prior) in self.zeros.iter_mut().zip(&self.differences) {
            let delta = if (difference ^ prior) < 0 {
                -gain
            } else {
                gain
            };
            *b = mul_q15(*b, 32_640).saturating_add(delta);
        }
        self.differences.rotate_right(1);
        self.differences[0] = difference;
        self.zero = self
            .zeros
            .iter()
            .zip(&self.differences)
            .rev()
            .fold(0_i16, |sum, (&b, &d)| {
                sum.saturating_add(mul_q15(b, d.saturating_mul(2)))
            });
        self.signal = pole.saturating_add(self.zero);
        reconstructed
    }
}

// SCALEL and SCALEH differ only in the exponent offset and its corresponding bound.
#[derive(Debug, Clone)]
struct Band<const OFFSET: u32> {
    predictor: Predictor,
    log_scale: i16,
    det: i16,
}

impl<const OFFSET: u32> Default for Band<OFFSET> {
    fn default() -> Self {
        Self {
            predictor: Predictor::default(),
            log_scale: 0,
            det: Self::linear_scale(0),
        }
    }
}

impl<const OFFSET: u32> Band<OFFSET> {
    fn linear_scale(log: i16) -> i16 {
        let fraction = ILB[((log >> 6) & 31) as usize];
        let exponent = log >> 11;
        (((fraction << exponent) >> OFFSET) << 2) as i16
    }

    fn advance(&mut self, difference: i16, step: i16) -> i16 {
        let max = ((OFFSET + 1) << 11) as i16;
        self.log_scale = (mul_q15(self.log_scale, 32_512) + step).clamp(0, max);
        self.det = Self::linear_scale(self.log_scale);
        self.predictor.advance(difference)
    }
}

#[derive(Debug, Clone, Default)]
struct SubBands {
    low: Band<8>,
    high: Band<10>,
}

impl SubBands {
    // Both endpoints must advance from precisely the same transmitted codeword.
    fn advance(&mut self, word: G722Codeword) -> [i16; 2] {
        let (level, step) = lower_feedback(word.il);
        let rlt = self.low.advance(scaled(level, self.low.det), step);
        let dh = inv_quant_upper(word.ih, self.high.det);
        let rh = self.high.advance(dh, WH[usize::from(word.ih & 1)]);
        [rlt, rh]
    }
}

/// Stateful ITU-T G.722 Mode 1 (64 kbps) encoder from 16 kHz signed PCM pairs.
#[derive(Debug, Clone, Default)]
pub struct G722Encoder {
    qmf: Qmf,
    bands: SubBands,
}

impl G722Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn encode(&mut self, pcm: &[i16], out: &mut Vec<u8>) {
        out.reserve(pcm.len() / 2);
        for &pair in pcm.as_chunks::<2>().0 {
            let [xl, xh] = self.qmf.split(pair);
            let low = &self.bands.low;
            let high = &self.bands.high;
            let word = G722Codeword {
                il: quant_lower_6(xl.saturating_sub(low.predictor.signal), low.det),
                ih: quant_upper_2(xh.saturating_sub(high.predictor.signal), high.det),
            };
            self.bands.advance(word);
            out.push(word.to_byte());
        }
    }
}

/// Stateful ITU-T G.722 decoder from octet-aligned codewords to 16 kHz signed PCM pairs.
#[cfg(feature = "decode")]
#[derive(Debug, Clone)]
pub struct G722Decoder {
    mode: G722Mode,
    qmf: Qmf,
    bands: SubBands,
}

#[cfg(feature = "decode")]
impl G722Decoder {
    pub fn new(mode: G722Mode) -> Self {
        Self {
            mode,
            qmf: Qmf::default(),
            bands: SubBands::default(),
        }
    }

    pub fn decode(&mut self, input: &[u8], out: &mut Vec<i16>) {
        out.reserve(input.len() * 2);
        for &octet in input {
            let word = G722Codeword {
                ih: octet >> 6,
                il: octet & 0x3f,
            };
            // §6.2.1.5. Only the output uses extra bits, at the pre-update scale.
            let sl = self.bands.low.predictor.signal;
            let detl = self.bands.low.det;
            let [rlt, rh] = self.bands.advance(word);
            let rl = match self.mode {
                G722Mode::Mode1_64kbps => sl.saturating_add(scaled(lower_level_6(word.il), detl)),
                G722Mode::Mode2_56kbps => sl.saturating_add(scaled(lower_level_5(word.il), detl)),
                G722Mode::Mode3_48kbps => rlt,
            };
            out.extend(self.qmf.combine(rl, rh));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Locally generated bipolar impulses and silence. The expected octets and
    // PCM were produced independently with FFmpeg's native G.722 codec.
    const OCTETS: [u8; 20] = [
        0xfa, 0x98, 0x25, 0x84, 0x20, 0x84, 0x20, 0x1c, 0x0a, 0x1a, 0x84, 0xa0, 0xa2, 0x19, 0xbd,
        0x3c, 0xbe, 0x7f, 0x7e, 0xfd,
    ];

    #[test]
    fn encoder_matches_interoperable_codewords_across_packets() {
        let mut pcm = [0; 40];
        pcm[..14].copy_from_slice(&[
            0, 0, 4096, 0, 0, -8192, 12000, -14000, 0, 0, -32768, 32767, 32767, 32767,
        ]);
        let mut enc = G722Encoder::new();
        let mut encoded = Vec::new();
        enc.encode(&pcm[..14], &mut encoded);
        enc.encode(&pcm[14..], &mut encoded);
        assert_eq!(encoded, OCTETS);
    }

    #[test]
    fn upper_band_decision_and_reconstruction_follow_tables_20_and_21() {
        // DET = 2^12 leaves the Table 14 decision and output levels unscaled.
        for (residual, ih, expected) in [
            (-565, 0b00, -926),
            (-564, 0b01, -202),
            (563, 0b11, 202),
            (564, 0b10, 926),
        ] {
            assert_eq!(quant_upper_2(residual, 4096), ih);
            assert_eq!(inv_quant_upper(ih, 4096), expected);
        }
    }

    #[test]
    fn transmit_qmf_limits_both_subbands_before_quantization() {
        // The seventh pair of a full-scale step overshoots the 15-bit range.
        for (pair, band, expected) in [
            ([i16::MAX, i16::MAX], 0, 16_383),
            ([i16::MIN, i16::MIN], 0, -16_384),
            ([i16::MIN, i16::MAX], 1, 16_383),
            ([i16::MAX, i16::MIN], 1, -16_384),
        ] {
            let mut qmf = Qmf::default();
            for _ in 0..6 {
                qmf.split(pair);
            }
            assert_eq!(qmf.split(pair)[band], expected);
        }
    }

    #[cfg(feature = "decode")]
    #[test]
    fn reduced_rates_ignore_only_the_discarded_refinement_bits() {
        // The same octets decoded with FFmpeg's 7- and 6-bit codeword settings.
        for (mode, mask, tail) in [
            (
                G722Mode::Mode2_56kbps,
                0xfe,
                [-2762, 9196, 18921, 19746, 11104, -192, -4105, -170],
            ),
            (
                G722Mode::Mode3_48kbps,
                0xfc,
                [-2688, 7126, 17737, 21948, 14357, 958, -4551, -432],
            ),
        ] {
            let mut decoded = Vec::new();
            let mut masked = Vec::new();
            G722Decoder::new(mode).decode(&OCTETS, &mut decoded);
            G722Decoder::new(mode).decode(&OCTETS.map(|x| x & mask), &mut masked);
            assert_eq!(decoded, masked);
            assert_eq!(decoded[32..], tail);
        }
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decoder_matches_interoperable_pcm_across_packets() {
        let mut dec = G722Decoder::new(G722Mode::Mode1_64kbps);
        let mut decoded = Vec::new();
        dec.decode(&OCTETS[..9], &mut decoded);
        dec.decode(&OCTETS[9..], &mut decoded);
        assert_eq!(
            decoded,
            [
                0, -1, -1, 0, 0, -1, -1, 0, 0, -4, -1, 11, 0, -35, -4, 92, -2, -220, 10, 398, -13,
                -763, -191, 1169, 1608, 642, -1242, -2743, -1058, 980, -2188, -6970, -2947, 9712,
                20170, 21288, 12317, 315, -4162, -370,
            ]
        );
    }
}
