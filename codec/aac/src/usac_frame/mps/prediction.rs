//! ISO/IEC 23003-3:2020 §§6.2.13.2 and 7.11.2.1. Restore both vectors of a coded
//! pair before mapping them to slots. Only the presentation order escapes
//! this module, even when decoding required the second vector first.
use super::{MpsCoding, MpsDifferences, MpsGroup, MpsHuffman, TimeReference};
use crate::spatial::{
    BandIndices, BandLayout, DataMode, Direction, Kind, Prediction, Quantizer, Stride,
};

impl MpsGroup {
    pub(super) fn resolve(
        &self,
        kind: Kind,
        bands: usize,
        previous: &BandIndices,
    ) -> Result<(BandIndices, Option<BandIndices>), i8> {
        let layout = BandLayout {
            quantizer: Quantizer {
                kind,
                coarse: self.bs_quant_coarse,
            },
            stride: self.bs_freq_res_stride,
            bands,
        };
        match &self.coding {
            MpsCoding::Pcm(data) => Ok((
                layout.pcm(&data.pcm_value[0])?,
                data.pcm_value
                    .get(1)
                    .map(|row| layout.pcm(row))
                    .transpose()?,
            )),
            MpsCoding::Huffman(data) => data.resolve(layout, previous),
        }
    }
}

impl MpsHuffman {
    fn resolve(
        &self,
        layout: BandLayout,
        previous: &BandIndices,
    ) -> Result<(BandIndices, Option<BandIndices>), i8> {
        let paired = match &self.differences {
            MpsDifferences::Singles(v) | MpsDifferences::FrequencyPairs(v) => v.len() == 2,
            MpsDifferences::TimePairs(_) => true,
        };
        if self.bs_diff_time_direction == Some(TimeReference::Forwards) {
            let second = self.vector(layout, 1, Prediction::Frequency)?;
            let first = self.vector(layout, 0, Prediction::Forwards(&second))?;
            return Ok((first, Some(second)));
        }
        let first = self.vector(layout, 0, Prediction::Backwards(previous))?;
        let second = paired
            .then(|| self.vector(layout, 1, Prediction::Backwards(&first)))
            .transpose()?;
        Ok((first, second))
    }

    fn vector(
        &self,
        layout: BandLayout,
        i: usize,
        time: Prediction<'_>,
    ) -> Result<BandIndices, i8> {
        let prediction = |direction| match direction {
            Direction::Frequency => Prediction::Frequency,
            Direction::Time => time,
        };
        let low_bits = self.bs_lsb.get(i).map_or(&[][..], Vec::as_slice);
        match &self.differences {
            MpsDifferences::Singles(v) | MpsDifferences::FrequencyPairs(v) => {
                let v = &v[i];
                layout.differential(
                    v.huff_part0,
                    v.differences(),
                    prediction(v.diff_type),
                    low_bits,
                )
            }
            MpsDifferences::TimePairs(pair) => layout.differential(
                pair.huff_part0.map(|v| v[i]),
                pair.paired.deltas().map(|v| v[i]),
                prediction(pair.diff_type[i]),
                low_bits,
            ),
        }
    }
}

/// ISO/IEC 23003-3:2020 §7.11.2.1. Leading interpolation uses the last
/// set of the previous frame at t(-1) = 0. All sets in the same run use
/// the original endpoints, never an already rounded intermediate value.
pub(super) fn interpolate(
    kind: Kind,
    modes: &[DataMode],
    slots: &[u8],
    previous: &BandIndices,
    sets: &mut [BandIndices],
) {
    let mut start = 0;
    for (right, &mode) in modes.iter().enumerate() {
        if mode == DataMode::Interpolate {
            continue;
        }
        if start < right {
            let (prefix, tail) = sets.split_at_mut(right);
            let (before, run) = prefix.split_at_mut(start);
            let left = before.last().unwrap_or(previous);
            let t0 = start.checked_sub(1).map_or(0, |i| slots[i]);
            let width = i16::from(slots[right] - t0);
            for (set, &slot) in run.iter_mut().zip(&slots[start..right]) {
                let offset = i16::from(slot - t0);
                if offset == 0 {
                    continue;
                }
                *set = match (left.values(), tail[0].values()) {
                    (Some(a), Some(b)) => BandIndices::Values {
                        stride: Stride::One,
                        bands: a
                            .iter()
                            .zip(b)
                            .map(|(&a, &b)| interpolate_band(kind, a, b, offset, width))
                            .collect(),
                    },
                    _ => BandIndices::MissingReference,
                };
            }
        }
        start = right + 1;
    }
}

fn interpolate_band(kind: Kind, a: i8, b: i8, offset: i16, width: i16) -> i8 {
    let mut a = i16::from(a);
    let mut b = i16::from(b);
    if kind == Kind::Ipd {
        // Lift the smaller endpoint by one turn only when the distance
        // exceeds a half-turn. Opposite endpoints keep their coded order.
        if b - a > 8 {
            a += 16;
        }
        if a - b > 8 {
            b += 16;
        }
    }
    let value = a + offset * (b - a) / width;
    if kind == Kind::Ipd {
        value.rem_euclid(16) as i8
    } else {
        value as i8
    }
}
