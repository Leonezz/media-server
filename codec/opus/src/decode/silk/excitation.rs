//! Pulse-count trees and unquantized excitation, RFC 6716 §4.2.7.7–8.

use super::{DecodeError, RangeDecoder, SilkSignal, SilkSymbols, tables};

pub(super) const MAX_SAMPLES: usize = 320;
const BLOCK: usize = 16;
const MAX_BLOCKS: usize = MAX_SAMPLES / BLOCK;

pub(super) struct Excitation {
    pub(super) seed: u8,
    pub(super) rate: u8,
    pub(super) levels: [i16; MAX_SAMPLES],
    pub(super) samples: [i32; MAX_SAMPLES],
    pub(super) counts: [u8; MAX_BLOCKS],
    pub(super) extra: [u8; MAX_BLOCKS],
}

impl Excitation {
    pub(super) fn read(
        rd: &mut RangeDecoder<'_>,
        signal: SilkSignal,
        high_offset: bool,
        samples: usize,
    ) -> Result<Self, DecodeError> {
        rd.field(SilkSymbols::F.lcg_seed);
        let seed = rd.cdf(&[64; 4])? as u8;
        rd.field(SilkSymbols::F.rate_level);
        let rate = rd.cdf(&tables::RATE[usize::from(signal == SilkSignal::Voiced)])?;
        let mut counts = [0; MAX_BLOCKS];
        let mut extra = [0; MAX_BLOCKS];
        // Each stage sweeps *all* blocks. MB 10 ms has eight extra coded
        // samples at the end. They also carry sign and refinement symbols.
        let blocks = samples.div_ceil(BLOCK);
        rd.field(SilkSymbols::F.pulse_count);
        for block in 0..blocks {
            let mut count = rd.cdf(&tables::PULSE_COUNT[rate])?;
            while count == 17 {
                extra[block] += 1;
                let escape = if extra[block] == 10 { 10 } else { 9 };
                count = rd.cdf(&tables::PULSE_COUNT[escape])?;
            }
            counts[block] = count as u8;
        }
        let mut levels = [0; MAX_SAMPLES];
        let coded = &mut levels.as_chunks_mut::<BLOCK>().0[..blocks];
        for (chunk, &total) in coded.iter_mut().zip(&counts) {
            partition(rd, chunk, usize::from(total))?;
        }
        rd.field(SilkSymbols::F.pulse_lsb);
        for (chunk, &lsbs) in coded.iter_mut().zip(&extra) {
            for level in chunk {
                for _ in 0..lsbs {
                    *level = 2 * *level + rd.cdf(&[136, 120])? as i16;
                }
            }
        }

        rd.field(SilkSymbols::F.pulse_sign);
        let class = (signal as usize) * 2 + usize::from(high_offset);
        for (chunk, &total) in coded.iter_mut().zip(&counts) {
            let negative = tables::NEGATIVE_SIGN[class][usize::from(total.min(6))];
            for level in chunk {
                if *level > 0 && rd.cdf(&[negative, 256 - negative])? == 0 {
                    *level = -*level;
                }
            }
        }
        let offset = [25, 60, 25, 60, 8, 25][class];
        let mut state = u32::from(seed);
        let mut output = [0; MAX_SAMPLES];
        for (sample, &level) in output[..samples].iter_mut().zip(&levels) {
            let value = i32::from(level);
            let amplitude = (value << 8) - value.signum() * 20 + offset;
            state = state.wrapping_mul(196_314_165).wrapping_add(907_633_515);
            *sample = if state >> 31 == 0 {
                amplitude
            } else {
                -amplitude
            };
            state = state.wrapping_add_signed(value);
        }
        Ok(Self {
            seed,
            rate: rate as u8,
            levels,
            samples: output,
            counts,
            extra,
        })
    }
}

// Every branch partitions the pulses from its parent. A zero subtree
// consumes no entropy and leaves the corresponding samples at zero.
fn partition(
    rd: &mut RangeDecoder<'_>,
    levels: &mut [i16],
    pulses: usize,
) -> Result<(), DecodeError> {
    if pulses == 0 {
        return Ok(());
    }
    let (field, rows) = match levels.len() {
        16 => (SilkSymbols::F.pulse_split_16, &tables::SPLIT_16),
        8 => (SilkSymbols::F.pulse_split_8, &tables::SPLIT_8),
        4 => (SilkSymbols::F.pulse_split_4, &tables::SPLIT_4),
        2 => (SilkSymbols::F.pulse_split_2, &tables::SPLIT_2),
        1 => {
            levels[0] = pulses as i16;
            return Ok(());
        }
        _ => return Err(DecodeError::Invalid("invalid SILK shell width")),
    };
    rd.field(field);
    let left_count = rd.cdf(rows[pulses - 1])?;
    let (left, right) = levels.split_at_mut(levels.len() / 2);
    partition(rd, left, left_count)?;
    partition(rd, right, pulses - left_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_trees_conserve_pulses() {
        for rows in [
            &tables::SPLIT_16,
            &tables::SPLIT_8,
            &tables::SPLIT_4,
            &tables::SPLIT_2,
        ] {
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row.len(), i + 2);
                assert_eq!(row.iter().sum::<u16>(), 256);
            }
        }
        for seed in [0u8, 88, 111, 172, 254, 255] {
            let input = [seed; 32];
            let mut rd = RangeDecoder::new(&input);
            for count in 0..=16 {
                let mut levels = [0; BLOCK];
                partition(&mut rd, &mut levels, count).unwrap();
                assert_eq!(levels.iter().sum::<i16>(), count as i16);
            }
        }
    }
}
