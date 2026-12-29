//! Tables 62–64. Only transmitted sets have an entropy-coded group.
//! Keep differences in coding order even when no reference AU is available.
use super::{AACCodecError, AACCodecResult, Usac};
use crate::spatial::{DataMode, Direction, Kind, Pcm, Quantizer, Scheme, Stride, Vector};
use wire_codec::{MsbBitCursor, WireSchema};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="ec_data",spec=media_standards::ISO_23003_3_2020,syntax="Table 62",semantics="6.2.13.2")]
#[wire_scope(set_mode, doc = "Mode in parameter-set order.")]
pub struct MpsParameterData {
    /// One mode per parameter set, before the grouped payloads.
    #[wire(values=DataMode, reference(spec=media_standards::ISO_23003_7_2022, clause="4.3.10.2.7",role=constraint))]
    pub bs_data_mode: Vec<DataMode>,
    /// Only sets with new data consume a group.
    pub groups: Vec<MpsGroup>,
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
#[wire_scope(lsb_set, doc = "One fine phase vector.")]
#[wire_scope(lsb_band, doc = "One phase band after frequency grouping.")]
pub struct MpsHuffman {
    /// One-dimensional codes or pairs of differences.
    #[wire(values=Scheme)]
    pub bs_coding_scheme: Scheme,
    /// Frequency or time differences in bitstream order.
    pub vectors: Vec<Vector>,
    /// Fine IPD only. Low bits follow all Huffman vectors in set order.
    #[wire(reference(spec=media_standards::ISO_23003_3_2020,clause="Table 69",role=syntax))]
    pub bs_lsb: Vec<Vec<bool>>,
}

impl MpsParameterData {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        kind: Kind,
        bands: usize,
        independent: bool,
    ) -> AACCodecResult<Self> {
        use DataMode::*;
        let f = &Self::F;
        let mode = b.scope_indexed(f.set_mode, 0, |b| {
            let mode = DataMode::read(b, &mut Usac, f.bs_data_mode)?;
            if mode == New && bands == 0 {
                return Err(b.field_error(
                    f.bs_data_mode,
                    AACCodecError::InvalidSyntax("new MPEG Surround data without parameter bands"),
                ));
            }
            if mode == Interpolate || (independent && mode == Keep) {
                return Err(b.field_error(
                    f.bs_data_mode,
                    AACCodecError::InvalidSyntax(
                        "invalid MPEG Surround parameter mode for this set",
                    ),
                ));
            }
            Ok(mode)
        })?;
        let mut groups = Vec::new();
        if mode == New {
            groups.push(
                b.scope_indexed(f.groups, 0, |b| MpsGroup::read(b, kind, bands, independent))?,
            );
        }
        Ok(Self {
            bs_data_mode: vec![mode],
            groups,
        })
    }
}

impl MpsGroup {
    fn read(
        b: &mut impl MsbBitCursor,
        kind: Kind,
        bands: usize,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        if b.bit(f.bs_data_pair)? {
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
            MpsCoding::Pcm(Pcm::read(b, &mut Usac, n, false, q.levels())?)
        } else {
            let f = &MpsHuffman::F;
            let direction = if independent {
                Direction::Frequency
            } else {
                b.scope_indexed(f.direction, 0, |b| Direction::read(b, &mut Usac))?
            };
            let bs_coding_scheme = Scheme::read(b, &mut Usac, f.bs_coding_scheme)?;
            let vector = b.scope_indexed(f.vectors, 0, |b| {
                Vector::read(b, &mut Usac, q, n, direction, bs_coding_scheme)
            })?;
            let mut bs_lsb = Vec::new();
            if q.has_lsb() {
                bs_lsb.push(b.scope_indexed(f.lsb_set, 0, |b| {
                    let mut bits = Vec::with_capacity(n);
                    for i in 0..n {
                        bits.push(b.scope_indexed(f.lsb_band, i as u32, |b| b.bit(f.bs_lsb))?);
                    }
                    Ok::<_, AACCodecError>(bits)
                })?);
            }
            MpsCoding::Huffman(MpsHuffman {
                bs_coding_scheme,
                vectors: vec![vector],
                bs_lsb,
            })
        };
        Ok(Self {
            bs_quant_coarse,
            bs_freq_res_stride,
            coding,
        })
    }
}
