//! One-to-two box and arbitrary downmix parameters. All modes precede
//! the payloads. A data pair supplies the two consecutive new sets at once.
use super::{BandIndices, DecodeError, Input, entropy::Differential};
use crate::spatial::{DataMode, Kind, Pcm, Quantizer, Stride};
use wire_codec::{BitCursor, WireSchema};

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub count: usize,
    pub bands: usize,
    pub independent: bool,
}

/// A parameter is transmitted, reused, interpolated or set to its default.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_parameter_data",spec=media_standards::ISO_23003_1_2007,syntax="5.2",semantics="6.1")]
#[wire_scope(set_mode, doc = "Data mode of one spatial parameter set.")]
#[wire_scope(resolved_set, doc = "One spatial parameter set in slot order.")]
#[wire_scope(band, doc = "One full-resolution parameter band.")]
#[wire_computed(index, doc = "Signed fine-scale index before dequantization.")]
#[wire_computed(
    missing_reference,
    doc = "A required spatial predictor is unavailable."
)]
pub struct ParameterData {
    /// Per-set mode in parameter-slot order.
    #[wire(values=DataMode)]
    pub bs_data_mode: Vec<DataMode>,
    /// Data groups corresponding to new parameter sets only.
    pub groups: Vec<Group>,
    /// Reconstructed fine-scale indices for every set, including held sets.
    #[wire(skip)]
    pub indices: Vec<BandIndices>,
}

/// Group header and the corresponding one or two vectors.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_group",spec=media_standards::ISO_23003_2_2018,syntax="Annex B",semantics="Annex B")]
#[wire_transient(
    bs_data_pair,
    doc = "Two jointly coded sets, implied by the number of vectors."
)]
#[wire_transient(
    pcm_coding,
    doc = "PCM rather than differential coding, represented by the encoding variant."
)]
pub struct Group {
    /// Use the reduced quantization alphabet.
    pub bs_quant_coarse: bool,
    /// Group parameter bands before coding.
    #[wire(values=Stride)]
    pub bs_freq_res_stride: Stride,
    #[wire(skip)]
    pub encoding: Encoding,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Encoding {
    Pcm(Pcm),
    Huffman(Differential),
}

impl ParameterData {
    pub(super) fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        kind: Kind,
        layout: Layout,
        previous: &BandIndices,
    ) -> Result<Self, DecodeError> {
        use DataMode::*;
        let Layout {
            count,
            bands,
            independent,
        } = layout;
        let f = &Self::F;
        let mut modes = Vec::with_capacity(count);
        for i in 0..count {
            let mode = b.scope_indexed(f.set_mode, i as u32, |b| {
                let at = r.pos;
                let mode = DataMode::read(b, r, f.bs_data_mode)?;
                if mode == Interpolate && i + 1 == count {
                    return Err(r.invalid(b, f.bs_data_mode, at, mode as u8));
                }
                Ok(mode)
            })?;
            modes.push(mode);
        }
        // Independent Keep/Interpolate cannot borrow an earlier slot. In
        // the LD syntax a paired Time/Frequency group still predicts its
        // first vector backwards, even when the second direction is implicit.
        let initial = if independent && modes.first() != Some(&New) {
            &BandIndices::MissingReference
        } else {
            previous
        };
        let mut groups = Vec::new();
        let mut indices = Vec::with_capacity(count);
        while indices.len() < count {
            let i = indices.len();
            // LD has at most two sets. Interpolate can only be the
            // first one and coincides with its left (held) endpoint.
            match modes[i] {
                Default => {
                    indices.push(BandIndices::Values {
                        stride: Stride::All,
                        bands: vec![0; bands].into_boxed_slice(),
                    });
                    continue;
                }
                Keep | Interpolate => {
                    indices.push(indices.last().unwrap_or(initial).clone());
                    continue;
                }
                New => {}
            }
            let at = r.pos;
            let group = b.scope_indexed(f.groups, groups.len() as u32, |b| {
                let f = &Group::F;
                let at = r.pos;
                let paired = r.flag(b, f.bs_data_pair)?;
                if paired && modes.get(i + 1) != Some(&New) {
                    return Err(r.invalid(b, f.bs_data_pair, at, 1));
                }
                let bs_quant_coarse = r.flag(b, f.bs_quant_coarse)?;
                let bs_freq_res_stride = Stride::read(b, r, f.bs_freq_res_stride)?;
                let n = bs_freq_res_stride.groups(bands);
                let quantizer = Quantizer {
                    kind,
                    coarse: bs_quant_coarse,
                };
                let encoding = if r.flag(b, f.pcm_coding)? {
                    Encoding::Pcm(Pcm::read(b, r, n, paired, quantizer.levels())?)
                } else {
                    Encoding::Huffman(Differential::read(
                        b,
                        r,
                        quantizer,
                        n,
                        paired,
                        // A Default in slot zero already supplied a
                        // predictor, even for the first coded group.
                        !independent || i > 0,
                    )?)
                };
                Ok::<_, DecodeError>(Group {
                    bs_quant_coarse,
                    bs_freq_res_stride,
                    encoding,
                })
            })?;
            group
                .resolve(kind, bands, initial, &mut indices)
                .map_err(|value| r.invalid(b, f.groups, at, value))?;
            groups.push(group);
        }
        for (i, set) in indices.iter().enumerate() {
            b.scope_indexed(f.resolved_set, i as u32, |b| set.trace(b))?;
        }
        Ok(Self {
            bs_data_mode: modes,
            groups,
            indices,
        })
    }
}
