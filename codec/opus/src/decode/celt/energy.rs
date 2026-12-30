//! RFC 6716 §4.3.2. The predictor uses last frame's final refinement
//! across time, but only the coarse residuals across frequency.

use super::{BANDS, CeltSymbols, Geometry, RangeDecoder, Result, rate::Plan};

decoder_table! {
    SmallEnergy, "opus.celt.small_energy_index", "Appendix A", SMALL_ENERGY: [i32; 3],
    [
        (0, 0, "Keep the predicted coarse energy."),
        (1, -1, "Decrease the prediction by one 6 dB step."),
        (2, 1, "Increase the prediction by one 6 dB step."),
    ]
}

pub(super) type Levels = [[f32; 2]; BANDS];

// RFC 6716 Appendix A, coarse energy model. Rows are Bark bands, columns
// are 2.5/5/10/20 ms. Each column gives (zero mass, decay) in Q8 for
// inter and intra prediction, respectively.
#[rustfmt::skip]
const LAPLACE: [[[(u8, u8); 2]; 4]; BANDS] = [
    [[(72, 127), (24, 179)], [(83, 78), (23, 178)], [(61, 90), (21, 178)], [(42, 121), (22, 178)]],
    [[(65, 129), (48, 138)], [(84, 81), (54, 115)], [(93, 60), (59, 110)], [(96, 66), (63, 114)]],
    [[(66, 128), (54, 135)], [(88, 75), (63, 102)], [(105, 42), (71, 86)], [(108, 43), (74, 82)]],
    [[(65, 128), (54, 132)], [(86, 74), (66, 98)], [(107, 41), (75, 85)], [(111, 40), (84, 83)]],
    [[(64, 128), (53, 134)], [(87, 71), (69, 99)], [(110, 45), (84, 83)], [(117, 44), (92, 82)]],
    [[(62, 128), (56, 133)], [(90, 73), (74, 89)], [(116, 38), (91, 66)], [(123, 32), (103, 62)]],
    [[(64, 128), (55, 132)], [(93, 74), (71, 91)], [(113, 38), (88, 73)], [(120, 36), (96, 72)]],
    [[(64, 128), (55, 132)], [(93, 74), (73, 91)], [(112, 38), (87, 72)], [(119, 33), (96, 67)]],
    [[(92, 78), (61, 114)], [(109, 40), (78, 89)], [(124, 26), (92, 75)], [(127, 33), (101, 73)]],
    [[(92, 79), (70, 96)], [(114, 36), (86, 80)], [(132, 27), (98, 72)], [(134, 34), (107, 72)]],
    [[(92, 78), (74, 88)], [(117, 34), (92, 66)], [(136, 19), (105, 58)], [(139, 21), (113, 55)]],
    [[(90, 79), (75, 88)], [(117, 34), (93, 64)], [(140, 20), (107, 54)], [(147, 23), (118, 52)]],
    [[(116, 41), (87, 74)], [(143, 17), (102, 59)], [(155, 14), (115, 52)], [(152, 20), (125, 52)]],
    [[(115, 40), (89, 66)], [(145, 18), (103, 60)], [(159, 16), (114, 55)], [(158, 25), (118, 52)]],
    [[(114, 40), (91, 67)], [(146, 19), (104, 60)], [(158, 18), (112, 56)], [(154, 26), (117, 55)]],
    [[(132, 26), (100, 59)], [(162, 12), (117, 52)], [(170, 13), (129, 51)], [(166, 21), (135, 49)]],
    [[(132, 26), (108, 50)], [(165, 10), (123, 44)], [(177, 10), (132, 40)], [(173, 16), (137, 39)]],
    [[(145, 17), (120, 40)], [(178, 7), (138, 35)], [(187, 8), (150, 33)], [(184, 13), (157, 32)]],
    [[(161, 12), (122, 37)], [(189, 6), (133, 31)], [(192, 6), (140, 29)], [(184, 10), (145, 29)]],
    [[(176, 10), (97, 43)], [(190, 8), (97, 38)], [(175, 9), (98, 35)], [(150, 13), (97, 33)]],
    [[(177, 11), (78, 50)], [(177, 9), (77, 45)], [(159, 10), (77, 42)], [(139, 15), (77, 40)]],
];

const MEAN_Q4: [u8; BANDS] = [
    103, 100, 92, 85, 81, 77, 72, 70, 78, 75, 73, 71, 78, 74, 69, 72, 70, 74, 76, 71, 60,
];

pub(super) fn mean(i: usize) -> f32 {
    f32::from(MEAN_Q4[i]) / 16.0
}

// Encoded order is 0, -1, +1, -2, +2, ... . Each signed tail value has a
// minimum interval of one. The flat tail can be decoded in one division.
fn laplace(rd: &mut RangeDecoder<'_>, (zero, slope): (u8, u8)) -> Result<i32> {
    const TOTAL: u32 = 32768;
    let target = rd.decode(TOTAL)?;
    let mut low = u32::from(zero) << 7;
    if target < low {
        rd.update_value(0, low, TOTAL, 0)?;
        return Ok(0);
    }
    let decay = u32::from(slope);
    let mut extra = ((TOTAL - low - 32) * (256 - decay)) >> 9;
    let mut magnitude = 1;
    while extra > 0 && target >= low + 2 * (extra + 1) {
        low += 2 * (extra + 1);
        extra = (extra * decay) >> 8;
        magnitude += 1;
    }
    if extra == 0 {
        let pairs = (target - low) / 2;
        low += 2 * pairs;
        magnitude += pairs as i32;
    }
    let width = extra + 1;
    if target < low + width {
        magnitude = -magnitude;
    } else {
        low += width;
    }
    rd.update_value(low, TOTAL.min(low + width), TOTAL, magnitude)?;
    Ok(magnitude)
}

pub(super) struct Coarse {
    pub residuals: [[i16; 2]; BANDS],
    pub decoded: Levels,
}

pub(super) fn coarse(
    g: Geometry,
    rd: &mut RangeDecoder<'_>,
    prior: &Levels,
    intra: bool,
) -> Result<Coarse> {
    let (alpha, beta) = if intra {
        (0, 4915)
    } else {
        (
            [29440, 26112, 21248, 16384][g.lm],
            [30147, 22282, 12124, 6554][g.lm],
        )
    };
    let mut residuals = [[0; 2]; BANDS];
    let mut decoded = [[0.0; 2]; BANDS];
    let mut frequency = [0.0; 2];
    let bits = rd.storage() as u32 * 8;
    for i in g.bands() {
        let model = LAPLACE[i][g.lm][usize::from(intra)];
        rd.group(CeltSymbols::F.coarse_energy, i as u32);
        for (ch, offset) in frequency[..g.channels].iter_mut().enumerate() {
            let residual = match bits.saturating_sub(rd.tell()) {
                0 => -1,
                1 => {
                    rd.field(CeltSymbols::F.energy_decrement);
                    -i32::from(rd.bit_logp(1)?)
                }
                2..=14 => {
                    rd.field(CeltSymbols::F.small_energy_index);
                    SMALL_ENERGY[rd.icdf(&[2, 1, 0], 2)?]
                }
                _ => {
                    rd.field(CeltSymbols::F.energy_residual);
                    laplace(rd, model)?
                }
            };
            let old = if g.channels == 1 {
                prior[i][0].max(prior[i][1])
            } else {
                prior[i][ch]
            };
            residuals[i][ch] = residual as i16;
            decoded[i][ch] = old.max(-9.0) * (alpha as f32 / 32768.0) + *offset + residual as f32;
            *offset += (32768 - beta) as f32 * residual as f32 / 32768.0;
        }
    }
    Ok(Coarse { residuals, decoded })
}

pub(super) fn refine(
    g: Geometry,
    rd: &mut RangeDecoder<'_>,
    plan: &Plan,
    levels: &mut Levels,
) -> Result<()> {
    for i in g.bands() {
        let n = plan.bands[i].fine;
        if n != 0 {
            rd.group(CeltSymbols::F.fine_energy, i as u32);
            for (ch, energy) in levels[i][..g.channels].iter_mut().enumerate() {
                rd.field(match (g.channels, ch) {
                    (1, _) => CeltSymbols::F.refinement,
                    (_, 0) => CeltSymbols::F.left_refinement,
                    _ => CeltSymbols::F.right_refinement,
                });
                let location = rd.bits(n.into())? as f32 + 0.5;
                *energy += location / (1 << n) as f32 - 0.5;
            }
        }
    }
    Ok(())
}

pub(super) fn finish(
    g: Geometry,
    rd: &mut RangeDecoder<'_>,
    plan: &Plan,
    levels: &mut Levels,
) -> Result<[bool; BANDS]> {
    let mut final_bits = [false; BANDS];
    for late in [false, true] {
        for i in g.bands() {
            let band = plan.bands[i];
            if band.late != late || band.fine >= 8 {
                continue;
            }
            if rd.tell() + g.channels as u32 > rd.storage() as u32 * 8 {
                return Ok(final_bits);
            }
            rd.group(CeltSymbols::F.final_energy, i as u32);
            for (ch, energy) in levels[i][..g.channels].iter_mut().enumerate() {
                rd.field(match (g.channels, ch) {
                    (1, _) => CeltSymbols::F.final_bit,
                    (_, 0) => CeltSymbols::F.left_final_bit,
                    _ => CeltSymbols::F.right_final_bit,
                });
                *energy += (rd.bits(1)? as f32 - 0.5) / (2 << band.fine) as f32;
            }
            final_bits[i] = true;
        }
    }
    Ok(final_bits)
}
