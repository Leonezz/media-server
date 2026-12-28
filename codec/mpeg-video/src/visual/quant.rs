//! A custom MPEG-4 matrix can terminate early. Preserve the transmitted
//! coefficients, including the terminator, without inventing field spans
//! for coefficients derived by replication.
use crate::{VideoResult, error::invalid};
use std::num::NonZeroU8;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

const MATRIX_LEN: usize = 64;
const INTRA_DC: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
pub struct Precision {
    /// Number of bits in the quantiser field, from 3 to 9.
    pub quant_precision: NonZeroU8,
    /// Source sample depth, from 4 to 12.
    pub bits_per_pixel: NonZeroU8,
}

impl Precision {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let value = |b: &mut _,
                     field: FieldSpec,
                     range: std::ops::RangeInclusive<u8>,
                     key: &'static str| {
            BitCursor::try_map_bits(b, field, 4, |v| {
                NonZeroU8::new(v as u8)
                    .filter(|n| range.contains(&n.get()))
                    .ok_or_else(|| invalid(key, v))
            })
        };
        Ok(Self {
            quant_precision: value(b, f.quant_precision, 3..=9, "quant_precision")?,
            bits_per_pixel: value(b, f.bits_per_pixel, 4..=12, "bits_per_pixel")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_scope(entry, doc = "One byte in transmitted zigzag order.")]
pub struct Matrix {
    /// A final zero marks the start of implicit repetition.
    coefficient: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Kind {
    Intra,
    NonIntra,
}

impl Matrix {
    pub fn transmitted(&self) -> &[u8] {
        &self.coefficient
    }

    /// Repeated entries are implicit when a matrix ends in a zero code.
    pub fn in_scan_order(&self) -> [u8; MATRIX_LEN] {
        let input = self
            .coefficient
            .strip_suffix(&[0])
            .unwrap_or(&self.coefficient);
        // The first entry was checked before construction.
        let mut out = [input[input.len() - 1]; MATRIX_LEN];
        out[..input.len()].copy_from_slice(input);
        out
    }

    fn read(b: &mut impl BitCursor, kind: Kind) -> VideoResult<Self> {
        let f = Self::F;
        let mut coefficient = Vec::with_capacity(MATRIX_LEN);
        for index in 0..MATRIX_LEN {
            let v = b.scope_indexed(f.entry, index as u32, |b| {
                b.try_map_bits(f.coefficient, 8, |v| {
                    let c = v as u8;
                    if index == 0 && (c == 0 || (matches!(kind, Kind::Intra) && c != INTRA_DC)) {
                        Err(invalid("quant_matrix_first_coefficient", v))
                    } else {
                        Ok(c)
                    }
                })
            })?;
            coefficient.push(v);
            if v == 0 {
                break;
            }
        }
        Ok(Self { coefficient })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(load_intra_quant_mat, doc = "The intra matrix is present.")]
#[wire_transient(load_nonintra_quant_mat, doc = "The inter matrix is present.")]
pub struct Matrices {
    /// Transmitted weights for intra blocks.
    pub intra_quant_mat: Option<Matrix>,
    /// Transmitted weights for predicted blocks.
    pub nonintra_quant_mat: Option<Matrix>,
}
impl Matrices {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let intra_quant_mat = if b.bit(f.load_intra_quant_mat)? {
            Some(b.scope(f.intra_quant_mat, |b| Matrix::read(b, Kind::Intra))?)
        } else {
            None
        };
        let nonintra_quant_mat = if b.bit(f.load_nonintra_quant_mat)? {
            Some(b.scope(f.nonintra_quant_mat, |b| Matrix::read(b, Kind::NonIntra))?)
        } else {
            None
        };
        Ok(Self {
            intra_quant_mat,
            nonintra_quant_mat,
        })
    }
}
