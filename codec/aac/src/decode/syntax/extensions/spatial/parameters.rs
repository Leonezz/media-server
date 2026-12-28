//! One-to-two box and arbitrary downmix parameters. All modes precede
//! the payloads. A data pair supplies the two consecutive new sets at once.
use super::{BandIndices, DecodeError, Input, books, entropy::Differential};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Kind {
    Cld,
    Icc,
}

/// The quantizer selects both the entropy alphabet and the absolute index range.
#[derive(Clone, Copy)]
pub(super) struct Quantizer {
    pub(super) kind: Kind,
    pub(super) coarse: bool,
}

impl Quantizer {
    pub(super) fn codes(self) -> &'static books::Codes {
        match self.kind {
            Kind::Cld => &books::CLD,
            Kind::Icc => &books::ICC,
        }
    }
    pub(super) fn lav(self, index: u8) -> u8 {
        let base = match self.kind {
            Kind::Cld => 3,
            Kind::Icc => 1,
        };
        base + 2 * index
    }
    pub(super) fn levels(self) -> u8 {
        match (self.kind, self.coarse) {
            (Kind::Cld, false) => 31,
            (Kind::Cld, true) => 15,
            (Kind::Icc, false) => 8,
            (Kind::Icc, true) => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.ld_mps.data_mode",spec=media_standards::ISO_23003_1_2007,clause="5.2")]
#[repr(u8)]
pub enum DataMode {
    Default = 0,
    Keep = 1,
    Interpolate = 2,
    New = 3,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.ld_mps.stride",spec=media_standards::ISO_23003_1_2007,clause="Annex A.2")]
#[repr(u8)]
pub enum Stride {
    One = 0,
    Two = 1,
    Five = 2,
    All = 3,
}
impl Stride {
    pub(super) fn width(self, bands: usize) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Five => 5,
            Self::All => bands.max(1),
        }
    }

    pub fn groups(self, bands: usize) -> usize {
        bands.div_ceil(self.width(bands))
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        field: FieldSpec,
    ) -> Result<Self, DecodeError> {
        r.labeled(b, field, 2, &[Self::One, Self::Two, Self::Five, Self::All])
    }
}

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

/// Directly coded quantizer indices, deinterleaved into parameter sets.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_pcm",spec=media_standards::ISO_23003_1_2007,syntax="5.2",semantics="6.1")]
#[wire_scope(band, doc = "One frequency group.")]
#[wire_scope(set, doc = "Index in the first or second vector of the group.")]
pub struct Pcm {
    /// Unsigned index before subtracting the quantizer offset.
    pub pcm_value: Vec<Vec<u8>>,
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
                let mode = r.labeled(b, f.bs_data_mode, 2, &[Default, Keep, Interpolate, New])?;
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

impl Pcm {
    fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        bands: usize,
        paired: bool,
        levels: u8,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let width = (levels - 1).ilog2() + 1;
        let mut pcm_value = vec![Vec::with_capacity(bands); 1 + usize::from(paired)];
        for i in 0..bands {
            b.scope_indexed(f.band, i as u32, |b| {
                for (j, out) in pcm_value.iter_mut().enumerate() {
                    let value = b.scope_indexed(f.set, j as u32, |b| {
                        let at = r.pos;
                        let value = r.read(b, f.pcm_value, width)?;
                        if value >= levels {
                            return Err(r.invalid(b, f.pcm_value, at, value));
                        }
                        Ok(value)
                    })?;
                    out.push(value);
                }
                Ok::<_, DecodeError>(())
            })?;
        }
        Ok(Self { pcm_value })
    }
}
