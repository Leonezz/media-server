//! Tables 62–64. Only transmitted sets have an entropy-coded group.
//! Keep differences in coding order even when no reference AU is available.
use super::{AACCodecError, AACCodecResult, Usac};
use crate::spatial::{
    BandIndices, DataMode, Direction, Kind, Pcm, Quantizer, Scheme, SpatialInput, Stride,
    TimePairs, Vector,
};
use wire_codec::{InspectLabel, MsbBitCursor, WireSchema};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="ec_data",spec=media_standards::ISO_23003_3_2020,syntax="Table 62",semantics="6.2.13.2")]
#[wire_scope(set_mode, doc = "Mode in parameter-set order.")]
#[wire_scope(resolved_set, doc = "One spatial parameter set in slot order.")]
#[wire_scope(band, doc = "One full-resolution parameter band.")]
#[wire_computed(index, doc = "Signed fine-scale index before dequantization.")]
#[wire_computed(
    missing_reference,
    doc = "A required spatial predictor is unavailable."
)]
pub struct MpsParameterData {
    /// One mode per parameter set, before the grouped payloads.
    #[wire(values=DataMode, reference(spec=media_standards::ISO_23003_7_2022, clause="4.3.10.2.7",role=constraint))]
    pub bs_data_mode: Vec<DataMode>,
    /// Groups cover one or two New modes in order, skipping intervening modes.
    pub groups: Vec<MpsGroup>,
    /// Fine-scale indices in slot order. Missing predictors do not erase
    /// the entropy symbols or prevent later absolute sets from recovering.
    #[wire(skip)]
    pub indices: Vec<BandIndices>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="ec_data_pair",spec=media_standards::ISO_23003_3_2020,syntax="Table 63",semantics="6.2.13.2")]
#[wire_transient(
    bs_data_pair,
    doc = "Two jointly coded sets, implied by the number of vectors."
)]
#[wire_transient(bs_pcm_coding, doc = "Discriminant of the parameter encoding.")]
pub struct MpsGroup {
    /// Reduced quantization alphabet.
    pub bs_quant_coarse: bool,
    /// Frequency bands per encoded value.
    #[wire(values=Stride)]
    pub bs_freq_res_stride: Stride,
    #[wire(skip)]
    pub coding: MpsCoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpsCoding {
    Pcm(Pcm),
    Huffman(MpsHuffman),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="diff_huff_data",spec=media_standards::ISO_23003_3_2020,syntax="Table 64",semantics="6.2.13.2")]
#[wire_scope(
    direction,
    doc = "Explicit differential direction for one transmitted vector."
)]
#[wire_transient(bs_coding_scheme,values=Scheme,doc="One- or two-dimensional difference coding.")]
#[wire_transient(
    bs_pairing,
    doc = "Two-dimensional pairing across time instead of frequency."
)]
#[wire_scope(vectors, doc = "One set of single or frequency-paired differences.")]
#[wire_scope(time_pairs, doc = "Jointly coded parameter sets.")]
#[wire_scope(lsb_set, doc = "One fine phase vector.")]
#[wire_scope(lsb_band, doc = "One phase band after frequency grouping.")]
pub struct MpsHuffman {
    /// Pairing axis and differences in transmission order.
    #[wire(skip)]
    pub differences: MpsDifferences,
    /// Reference of the first set when it uses time differences. A second
    /// time-differential set always refers backwards.
    #[wire(values=TimeReference)]
    pub bs_diff_time_direction: Option<TimeReference>,
    /// Fine IPD only. Low bits follow all Huffman vectors in set order.
    #[wire(reference(spec=media_standards::ISO_23003_3_2020,clause="Table 69",role=syntax))]
    pub bs_lsb: Vec<Vec<bool>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpsDifferences {
    Singles(Vec<Vector>),
    FrequencyPairs(Vec<Vector>),
    TimePairs(TimePairs),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.usac.mps.time_reference",spec=media_standards::ISO_23003_3_2020,clause="Table 64")]
#[repr(u8)]
pub enum TimeReference {
    Backwards = 0,
    Forwards = 1,
}

/// Restrictions shared by CLD, ICC and optional IPD in a single frame.
#[derive(Clone, Copy)]
pub(super) struct ParameterLayout<'a> {
    pub(super) slots: &'a [u8],
    pub(super) independent: bool,
    pub(super) residual: bool,
}

impl MpsParameterData {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        kind: Kind,
        bands: usize,
        layout: ParameterLayout<'_>,
        previous: &BandIndices,
    ) -> AACCodecResult<Self> {
        use DataMode::*;
        let f = &Self::F;
        let count = layout.slots.len();
        let mut modes = Vec::with_capacity(count);
        for i in 0..count {
            modes.push(b.scope_indexed(f.set_mode, i as u32, |b| {
                let mode = DataMode::read(b, &mut Usac, f.bs_data_mode)?;
                if mode == New && bands == 0 {
                    return Err(b.field_error(
                        f.bs_data_mode,
                        AACCodecError::InvalidSyntax(
                            "new MPEG Surround data without parameter bands",
                        ),
                    ));
                }
                if (mode == Interpolate && (layout.residual || i + 1 == count))
                    || (layout.independent && i == 0 && matches!(mode, Keep | Interpolate))
                {
                    return Err(b.field_error(
                        f.bs_data_mode,
                        AACCodecError::InvalidSyntax(
                            "invalid MPEG Surround parameter mode for this set",
                        ),
                    ));
                }
                Ok(mode)
            })?);
        }
        // Only New modes consume a vector. Keep the second vector of a
        // pair across intervening modes without using it as an early hold.
        let mut pending = None;
        let mut groups = Vec::new();
        let mut indices = Vec::with_capacity(count);
        for (i, &mode) in modes.iter().enumerate() {
            let last = indices.last().unwrap_or(previous);
            let set = match mode {
                Default => BandIndices::zeros(bands),
                Keep | Interpolate => last.clone(),
                New => {
                    if let Some(second) = pending.take() {
                        second
                    } else {
                        let allow_back = !layout.independent || i > 0;
                        let group = b.scope_indexed(f.groups, groups.len() as u32, |b| {
                            MpsGroup::read(b, kind, bands, allow_back, &modes[i + 1..])
                        })?;
                        // The bound applies to both vectors. Mark the completed
                        // group, whose span is known only after leaving its scope.
                        let (first, second) = group.resolve(kind, bands, last).map_err(|_| {
                            b.field_error(
                                f.groups,
                                AACCodecError::InvalidSyntax(
                                    "MPEG Surround parameter index outside quantizer",
                                ),
                            )
                        })?;
                        pending = second;
                        groups.push(group);
                        first
                    }
                }
            };
            indices.push(set);
        }
        super::prediction::interpolate(kind, &modes, layout.slots, previous, &mut indices);
        for (i, set) in indices.iter().enumerate() {
            b.scope_indexed(f.resolved_set, i as u32, |b| {
                set.trace(b, f.band, f.index, f.missing_reference)
            })?;
        }
        Ok(Self {
            bs_data_mode: modes,
            groups,
            indices,
        })
    }
}

impl MpsGroup {
    fn read(
        b: &mut impl MsbBitCursor,
        kind: Kind,
        bands: usize,
        allow_back: bool,
        remaining: &[DataMode],
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let paired = b.bit(f.bs_data_pair)?;
        if paired && !remaining.contains(&DataMode::New) {
            return Err(b.field_error(
                f.bs_data_pair,
                AACCodecError::InvalidSyntax("MPEG Surround pair lacks a second transmitted set"),
            ));
        }
        let bs_quant_coarse = b.bit(f.bs_quant_coarse)?;
        let bs_freq_res_stride = Stride::read(b, &mut Usac, f.bs_freq_res_stride)?;
        let n = bs_freq_res_stride.groups(bands);
        let q = Quantizer {
            kind,
            coarse: bs_quant_coarse,
        };
        let coding = if b.bit(f.bs_pcm_coding)? {
            MpsCoding::Pcm(Pcm::read(b, &mut Usac, n, paired, q.levels())?)
        } else {
            MpsCoding::Huffman(MpsHuffman::read(b, q, n, paired, allow_back)?)
        };
        Ok(Self {
            bs_quant_coarse,
            bs_freq_res_stride,
            coding,
        })
    }
}

impl MpsHuffman {
    fn read(
        b: &mut impl MsbBitCursor,
        q: Quantizer,
        bands: usize,
        paired: bool,
        allow_back: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let directions = Direction::read_group(b, &mut Usac, f.direction, paired, allow_back)?;
        let scheme = Scheme::read(b, &mut Usac, f.bs_coding_scheme)?;
        let sets = 1 + usize::from(paired);
        let differences = if scheme == Scheme::TwoDimensional && paired && b.bit(f.bs_pairing)? {
            MpsDifferences::TimePairs(b.scope(f.time_pairs, |b| {
                TimePairs::read(b, &mut Usac, q, bands, directions)
            })?)
        } else {
            let mut vectors = Vec::with_capacity(sets);
            for (i, &d) in directions[..sets].iter().enumerate() {
                vectors.push(b.scope_indexed(f.vectors, i as u32, |b| {
                    Vector::read(b, &mut Usac, q, bands, d, scheme)
                })?);
            }
            match scheme {
                Scheme::OneDimensional => MpsDifferences::Singles(vectors),
                Scheme::TwoDimensional => MpsDifferences::FrequencyPairs(vectors),
            }
        };
        let bs_diff_time_direction = if directions[0] == Direction::Frequency {
            None
        } else if !allow_back {
            Some(TimeReference::Forwards)
        } else if !paired || directions[1] == Direction::Time {
            Some(TimeReference::Backwards)
        } else {
            Some(Usac.labeled(
                b,
                f.bs_diff_time_direction,
                1,
                &[TimeReference::Backwards, TimeReference::Forwards],
            )?)
        };
        let mut bs_lsb = Vec::new();
        if q.has_lsb() {
            for set in 0..sets {
                bs_lsb.push(b.scope_indexed(f.lsb_set, set as u32, |b| {
                    let mut bits = Vec::with_capacity(bands);
                    for i in 0..bands {
                        bits.push(b.scope_indexed(f.lsb_band, i as u32, |b| b.bit(f.bs_lsb))?);
                    }
                    Ok::<_, AACCodecError>(bits)
                })?);
            }
        }
        Ok(Self {
            differences,
            bs_diff_time_direction,
            bs_lsb,
        })
    }
}
