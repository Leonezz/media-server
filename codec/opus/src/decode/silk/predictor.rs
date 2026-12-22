//! The spectral envelope and the stable, quantized predictor (RFC 6716 §4.2.7.5).
//! Keeping the LPC construction in integer arithmetic is important here. Even
//! small differences in an interpolated coefficient feed back into later frames.

use super::{DecodeError, RangeDecoder, SilkSymbols, reciprocal, tables};

pub(super) const MAX_ORDER: usize = 16;
pub(super) type Coefficients = [i16; MAX_ORDER];

pub(super) struct Predictor {
    pub(super) index: u8,
    pub(super) residual: [i8; MAX_ORDER],
    pub(super) nlsf: Coefficients,
    pub(super) coded_interpolation: Option<u8>,
    pub(super) interpolation: u8,
    first: Coefficients,
    second: Coefficients,
}

impl Predictor {
    pub(super) fn read(
        rd: &mut RangeDecoder<'_>,
        wideband: bool,
        voiced: bool,
        long: bool,
        prior: Option<&Coefficients>,
    ) -> Result<Self, DecodeError> {
        rd.field(SilkSymbols::F.nlsf_stage1_index);
        let index =
            rd.cdf(&tables::NLSF_STAGE1[usize::from(wideband) * 2 + usize::from(voiced)])?;
        let (book, map, weights, spacing, step): (&[u8], &[u8], &[u8], &[i32], i32) = if wideband {
            (
                &tables::ORDER16_Q8[index],
                &tables::ORDER16_MAP[index],
                &tables::ORDER16_PREDICTOR[index],
                &tables::ORDER16_SPACING,
                9830,
            )
        } else {
            (
                &tables::ORDER10_Q8[index],
                &tables::ORDER10_MAP[index],
                &tables::ORDER10_PREDICTOR[index],
                &tables::ORDER10_SPACING,
                11796,
            )
        };
        let order = book.len();
        let mut residual = [0i8; MAX_ORDER];
        for (slot, &pdf) in residual.iter_mut().zip(map) {
            rd.field(SilkSymbols::F.nlsf_stage2_index);
            let level = rd.cdf(&tables::NLSF_RESIDUAL[usize::from(pdf)])? as i8 - 4;
            *slot = if level.unsigned_abs() == 4 {
                rd.field(SilkSymbols::F.nlsf_index_extension);
                level + level.signum() * rd.cdf(&tables::NLSF_EXT)? as i8
            } else {
                level
            };
        }
        let mut spectral = [0i32; MAX_ORDER];
        let mut next = 0;
        for k in (0..order).rev() {
            let level = i32::from(residual[k]);
            next = ((next * i32::from(weights[k])) >> 8)
                + ((((level << 10) - level.signum() * 102) * step) >> 16);
            let coarse = i32::from(book[k]) << 7;
            spectral[k] = (coarse + (next << 14) / weight_q9(book, k)).clamp(0, 32767);
        }
        stabilize(&mut spectral[..order], spacing);
        let nlsf = spectral.map(|v| v as i16);
        let coded_interpolation = if long {
            rd.field(SilkSymbols::F.nlsf_interpolation_index);
            Some(rd.cdf(&tables::INTERPOLATION)? as u8)
        } else {
            None
        };
        let second = lpc(&nlsf[..order]);
        let (interpolation, first) = match (coded_interpolation, prior) {
            (Some(factor @ 0..=3), Some(last)) => {
                let mut mixed = [0; MAX_ORDER];
                for i in 0..order {
                    let prev = i32::from(last[i]);
                    mixed[i] = (prev + (((spectral[i] - prev) * i32::from(factor)) >> 2)) as i16;
                }
                (factor, lpc(&mixed[..order]))
            }
            _ => (4, second),
        };
        Ok(Self {
            index: index as u8,
            residual,
            nlsf,
            coded_interpolation,
            interpolation,
            first,
            second,
        })
    }

    pub(super) fn taps(&self, subframe: usize, order: usize) -> &[i16] {
        if subframe < 2 {
            &self.first[..order]
        } else {
            &self.second[..order]
        }
    }
}

// Inverse harmonic mean weighting and the integer square-root approximation.
fn weight_q9(book: &[u8], k: usize) -> i32 {
    let value = i32::from(book[k]);
    let low = if k == 0 { 0 } else { i32::from(book[k - 1]) };
    let high = book.get(k + 1).copied().map_or(256, i32::from);
    let squared = (1024 / (value - low) + 1024 / (high - value)) << 16;
    let bits = 32 - squared.leading_zeros();
    let fraction = (squared >> (bits - 8)) & 127;
    let significand = if bits & 1 == 1 { 32768 } else { 46214 };
    let y = significand >> ((32 - bits) / 2);
    y + ((213 * fraction * y) >> 16)
}

// Repair the most severe spacing violation first. Endpoints are implicit.
// The fallback saturates before the backwards pass (RFC 8251 §7).
fn stabilize(freq: &mut [i32], spacing: &[i32]) {
    let n = freq.len();
    for _ in 0..20 {
        let mut deficit = 0;
        let mut worst = 0;
        let mut left = 0;
        for (i, &distance) in spacing.iter().enumerate() {
            let right = freq.get(i).copied().unwrap_or(32768);
            let gap = right - left - distance;
            if gap < deficit {
                worst = i;
                deficit = gap;
            }
            left = right;
        }
        if deficit == 0 {
            return;
        }
        let distance = spacing[worst];
        if worst == 0 {
            freq[0] = distance;
        } else if worst == n {
            freq[n - 1] = 32768 - distance;
        } else {
            let first = spacing[..worst].iter().sum::<i32>() + distance / 2;
            let last = 32768 - spacing[worst + 1..].iter().sum::<i32>() - (distance + 1) / 2;
            let center = (freq[worst - 1] + freq[worst] + 1) / 2;
            freq[worst - 1] = center.clamp(first, last) - distance / 2;
            freq[worst] = freq[worst - 1] + distance;
        }
    }
    freq.sort_unstable();
    let mut left = 0;
    for (value, &gap) in freq.iter_mut().zip(spacing) {
        *value = (*value).max(left + gap).min(32767);
        left = *value;
    }
    let mut right = 32768;
    for (value, &gap) in freq.iter_mut().zip(&spacing[1..]).rev() {
        *value = (*value).min(right - gap);
        right = *value;
    }
}

// Multiply by one conjugate root pair at a time, highest coefficient first
// so both lower terms still refer to the previous polynomial.
fn polynomial(roots: impl Iterator<Item = i64>) -> [i64; MAX_ORDER + 1] {
    let mut p = [0; MAX_ORDER + 1];
    p[0] = 1 << 16;
    for (pair, cosine) in roots.enumerate() {
        for j in (1..=2 * pair + 2).rev() {
            let lower = if j >= 2 { p[j - 2] } else { 0 };
            p[j] += lower - ((cosine * p[j - 1] + 32768) >> 16);
        }
    }
    p
}

fn lpc(freq: &[i16]) -> Coefficients {
    let order = freq.len();
    let permutation: &[usize] = if order == 10 {
        &tables::ORDER10_PERMUTATION
    } else {
        &tables::ORDER16_PERMUTATION
    };
    let mut roots = [0i64; MAX_ORDER];
    for (&value, &index) in freq.iter().zip(permutation) {
        let high = value as usize >> 8;
        let low = i32::from(value & 255);
        let start = tables::COS_Q12[high];
        let step = tables::COS_Q12[high + 1] - start;
        roots[index] = i64::from((start * 256 + step * low + 4) >> 3);
    }
    let pairs = roots[..order].as_chunks::<2>().0.iter();
    let even = polynomial(pairs.clone().map(|pair| pair[0]));
    let odd = polynomial(pairs.map(|pair| pair[1]));
    let mut taps = [0i64; MAX_ORDER];
    for k in 0..order {
        taps[k] = odd[k] - odd[k + 1] - even[k] - even[k + 1];
    }

    for round in 0..10 {
        let (k, peak) = taps[..order]
            .iter()
            .enumerate()
            .max_by_key(|&(i, v)| (v.abs(), -(i as i32)))
            .unwrap();
        let magnitude = ((peak.abs() + 16) >> 5).min(163838);
        if magnitude <= 32767 {
            break;
        }
        let scale = 65470 - (((magnitude - 32767) << 14) / ((magnitude * (k as i64 + 1)) >> 2));
        expand(&mut taps[..order], scale);
        if round == 9 {
            for tap in &mut taps[..order] {
                *tap = ((*tap + 16) >> 5).clamp(-32768, 32767) << 5;
            }
        }
    }
    for round in 0..16 {
        let quantized = taps.map(|v| ((v + 16) >> 5) as i16);
        if stable(&quantized[..order]) {
            return quantized;
        }
        expand(&mut taps[..order], 65536 - (2 << round));
    }
    // The last expansion has scale zero.
    [0; MAX_ORDER]
}

fn expand(taps: &mut [i64], scale: i64) {
    let mut power = scale;
    for tap in taps {
        *tap = (*tap * power) >> 16;
        power = (power * scale + 32768) >> 16;
    }
}

// A reverse Levinson step recovers each reflection coefficient. Reject
// unstable filters and unrepresentable intermediate rows (RFC 8251 §6).
fn stable(taps: &[i16]) -> bool {
    if taps.iter().map(|&v| i32::from(v)).sum::<i32>() >= 4096 {
        return false;
    }
    let mut row = [0i64; MAX_ORDER];
    for (v, &tap) in row.iter_mut().zip(taps) {
        *v = i64::from(tap) << 12;
    }
    let mut inverse = 1i64 << 30;
    for k in (0..taps.len()).rev() {
        if row[k].abs() > 16_773_022 {
            return false;
        }
        let reflection = -row[k] << 7;
        let divisor = (1i64 << 30) - ((reflection * reflection) >> 32);
        inverse = ((inverse * divisor) >> 32) << 2;
        if inverse < 107374 {
            return false;
        }
        if k == 0 {
            break;
        }
        let (multiplier, bits) = reciprocal(divisor);
        let previous = row;
        for i in 0..k {
            let feedback = (previous[k - i - 1] * reflection + (1i64 << 30)) >> 31;
            let value = (previous[i] - feedback).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
            let next = (value * multiplier + (1i64 << (bits - 1))) >> bits;
            if i32::try_from(next).is_err() {
                return false;
            }
            row[i] = next;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codebooks_are_ordered_and_weighted() {
        for row in tables::ORDER16_Q8
            .iter()
            .map(|v| &v[..])
            .chain(tables::ORDER10_Q8.iter().map(|v| &v[..]))
        {
            assert!(row.windows(2).all(|pair| pair[0] < pair[1]));
            for k in 0..row.len() {
                assert!((1819..=5227).contains(&weight_q9(row, k)));
            }
        }
    }

    #[test]
    fn extreme_lsf_values_stay_in_range_and_generate_a_stable_filter() {
        for spacing in [&tables::ORDER10_SPACING[..], &tables::ORDER16_SPACING[..]] {
            let n = spacing.len() - 1;
            for mut freq in [
                [32767; 16],
                [0; 16],
                std::array::from_fn(|i| 32767 - i as i32 * 1800),
            ] {
                stabilize(&mut freq[..n], spacing);
                let mut left = 0;
                for k in 0..=n {
                    let next = if k == n { 32768 } else { freq[k] };
                    assert!(next - left >= spacing[k]);
                    left = next;
                }
                let coeff = lpc(&freq.map(|v| v as i16)[..n]);
                assert!(stable(&coeff[..n]));
            }
        }
    }
}
