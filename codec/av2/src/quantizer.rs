//! Quantizer matrix updates (AV2 §§5.13, 6.12). The wire values and the
//! reconstructed weights are kept separately. A zero bitmap is a reset of
//! all levels, with no per-level flags or matrix data.

mod state;

pub(crate) use state::{Bindings, MatrixState};
use std::fmt;
use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use crate::errors::{Av2CodecError, Av2CodecResult};

/// Levels 0 through 14 can be replaced. Level 15 disables quantization matrices.
pub const NUM_CUSTOM_QMS: usize = 15;
pub(crate) const ALL_LEVELS: u16 = (1 << NUM_CUSTOM_QMS) - 1;
const INITIAL_QUANT: u8 = 32;
const COLOR_PLANES: usize = 3;
const MONO_PLANES: usize = 1;

/// The three matrices in Fundamental_Tx_Size order (§5.4.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2QuantizerSize {
    Tx8x8,
    Tx8x4,
    Tx4x8,
}

impl Av2QuantizerSize {
    const ALL: [Self; 3] = [Self::Tx8x8, Self::Tx8x4, Self::Tx4x8];

    /// Width and height in coefficients.
    pub const fn dimensions(self) -> (usize, usize) {
        match self {
            Self::Tx8x8 => (8, 8),
            Self::Tx8x4 => (8, 4),
            Self::Tx4x8 => (4, 8),
        }
    }
}

/// One coded OBU, before any frame selects its levels.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "quantizer_matrix_obu", spec = media_standards::AV2, syntax = "5.13", semantics = "6.12")]
#[wire_transient(qm_is_default_flag, domain = Flag, doc = "A selected level has no user-defined data.")]
pub struct Av2QuantizerMatrixObu {
    /// A zero bitmap resets all levels. Otherwise bit i updates level i.
    #[wire(domain = Bitmask)]
    pub qm_bit_map: u16,
    /// True for three planes, false for luma only.
    #[wire(domain = Flag)]
    pub qm_chroma_info_present_flag: bool,
    /// One entry for each set bit. None selects the default at this level.
    #[wire(rename = "level", domain = Structure)]
    levels: Box<[Option<Av2QuantizerMatrix>]>,
}

impl Av2QuantizerMatrixObu {
    /// A zero bitmap resets all 15 levels without transmitting individual flags.
    pub const fn is_reset(&self) -> bool {
        self.qm_bit_map == 0
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let qm_bit_map = b.u16_bits(f.qm_bit_map, NUM_CUSTOM_QMS as u32)?;
        let qm_chroma_info_present_flag = b.bit(f.qm_chroma_info_present_flag)?;
        let num_planes = if qm_chroma_info_present_flag {
            COLOR_PLANES
        } else {
            MONO_PLANES
        };
        let mut levels = Vec::with_capacity(qm_bit_map.count_ones() as usize);
        for level in 0..NUM_CUSTOM_QMS {
            if qm_bit_map & (1 << level) == 0 {
                continue;
            }
            levels.push(b.scope_indexed(f.levels, level as u32, |b| {
                (!b.bit(f.qm_is_default_flag)?)
                    .then(|| Av2QuantizerMatrix::parse(b, num_planes))
                    .transpose()
            })?);
        }
        Ok(Self {
            qm_bit_map,
            qm_chroma_info_present_flag,
            levels: levels.into_boxed_slice(),
        })
    }

    /// Explicit per-level updates in bitstream order, excluding the all-level reset.
    pub fn levels(&self) -> impl Iterator<Item = (u8, Option<&Av2QuantizerMatrix>)> {
        (0..NUM_CUSTOM_QMS as u8)
            .filter(|&level| self.qm_bit_map & (1 << level) != 0)
            .zip(self.levels.iter().map(Option::as_ref))
    }

    /// User-defined data. No entry is returned for a default, reset or absent level.
    pub fn matrix(&self, level: u8) -> Option<&Av2QuantizerMatrix> {
        let bit = 1u16.checked_shl(u32::from(level))?;
        if self.qm_bit_map & bit == 0 {
            return None;
        }
        self.levels
            .get((self.qm_bit_map & (bit - 1)).count_ones() as usize)?
            .as_ref()
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        size_of_val(&*self.levels)
            + self
                .levels
                .iter()
                .flatten()
                .map(|matrix| {
                    size_of_val(&*matrix.planes)
                        + matrix
                            .planes
                            .iter()
                            .map(|p| p.quant_delta.len() + p.weights.len())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

/// All three transform sizes at one user-defined level.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_quantizer_matrix", spec = media_standards::AV2, syntax = "5.13", semantics = "6.12")]
#[wire_scope(
    transform,
    doc = "A fundamental transform size, in 8×8, 8×4, 4×8 order."
)]
pub struct Av2QuantizerMatrix {
    /// Transform-major, then plane-major. U and V exist only when signalled.
    #[wire(rename = "user_defined_qm", syntax = "5.4.11", semantics = "6.4.11", domain = Structure)]
    planes: Box<[Av2QuantizerPlane]>,
}

impl Av2QuantizerMatrix {
    fn parse<B: BitCursor>(b: &mut B, num_planes: usize) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut planes = Vec::with_capacity(Av2QuantizerSize::ALL.len() * num_planes);
        for size in Av2QuantizerSize::ALL {
            b.scope_indexed(f.transform, size as u32, |b| -> Av2CodecResult<()> {
                for plane in 0..num_planes {
                    let data = b.scope_indexed(f.planes, plane as u32, |b| {
                        Av2QuantizerPlane::parse(b, size, plane, num_planes, &planes)
                    })?;
                    planes.push(data);
                }
                Ok(())
            })?;
        }
        Ok(Self {
            planes: planes.into_boxed_slice(),
        })
    }

    /// Plane indices are 0 for Y, 1 for U and 2 for V.
    pub fn plane(&self, size: Av2QuantizerSize, plane: u8) -> Option<&Av2QuantizerPlane> {
        let count = self.planes.len() / Av2QuantizerSize::ALL.len();
        let index = usize::from(plane);
        if index >= count {
            return None;
        }
        self.planes.get(size as usize * count + index)
    }

    /// Weight for a transform using UserQm (§7.14.4). A 4×4 transform samples
    /// the even rows and columns of 8×8. Larger transforms use the default tables.
    pub fn weight(
        &self,
        plane: u8,
        (width, height): (usize, usize),
        row: usize,
        col: usize,
    ) -> Option<u8> {
        if row >= height || col >= width {
            return None;
        }
        let (size, index) = match (width, height) {
            (4, 4) => (Av2QuantizerSize::Tx8x8, 2 * row * 8 + 2 * col),
            (8, 8) => (Av2QuantizerSize::Tx8x8, row * width + col),
            (8, 4) => (Av2QuantizerSize::Tx8x4, row * width + col),
            (4, 8) => (Av2QuantizerSize::Tx4x8, row * width + col),
            _ => return None,
        };
        self.plane(size, plane)?.weights.get(index).copied()
    }
}

/// The conditional syntax and reconstructed row-major values for a transform plane.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "user_defined_qm", spec = media_standards::AV2, syntax = "5.4.11", semantics = "6.4.11")]
#[wire_scope(
    coefficient,
    doc = "A transmitted adjustment, indexed by 2D scan position."
)]
#[wire_computed(row, domain = Numeric, doc = "Row in the transform plane.")]
#[wire_computed(col, domain = Numeric, doc = "Column in the transform plane.")]
#[wire_computed(quant, domain = Numeric, doc = "Reconstructed nonzero matrix weight.")]
pub struct Av2QuantizerPlane {
    /// Present for U and V, including when the previous plane was also copied.
    #[wire(domain = Flag)]
    pub qm_copy_from_previous_plane: Option<bool>,
    /// Present only on a directly coded 8×8 plane.
    #[wire(domain = Flag)]
    pub qm_8x8_is_symmetric: Option<bool>,
    /// Present only on a 4×8 plane not copied from the preceding plane.
    #[wire(domain = Flag)]
    pub qm_4x8_is_transpose_of_8x4: Option<bool>,
    /// Signed svlc() values in coding order, including any repeat marker.
    #[wire(domain = Numeric)]
    pub quant_delta: Box<[i8]>,
    #[wire(skip)]
    weights: Box<[u8]>,
}

impl fmt::Debug for Av2QuantizerPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2QuantizerPlane")
            .field("copy", &self.qm_copy_from_previous_plane)
            .field("symmetric", &self.qm_8x8_is_symmetric)
            .field("transpose", &self.qm_4x8_is_transpose_of_8x4)
            .field("delta_count", &self.quant_delta.len())
            .finish_non_exhaustive()
    }
}

impl Av2QuantizerPlane {
    /// Reconstructed nonzero weights in raster order, including inferred entries.
    pub fn weights(&self) -> &[u8] {
        &self.weights
    }

    fn parse<B: BitCursor>(
        b: &mut B,
        size: Av2QuantizerSize,
        plane: usize,
        num_planes: usize,
        previous: &[Self],
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let (width, height) = size.dimensions();
        let copy = (plane != 0)
            .then(|| b.bit(f.qm_copy_from_previous_plane))
            .transpose()?;
        let direct = copy != Some(true);
        let symmetric = (direct && size == Av2QuantizerSize::Tx8x8)
            .then(|| b.bit(f.qm_8x8_is_symmetric))
            .transpose()?;
        let transpose = (direct && size == Av2QuantizerSize::Tx4x8)
            .then(|| b.bit(f.qm_4x8_is_transpose_of_8x4))
            .transpose()?;
        let mut deltas = Vec::new();
        let weights = if !direct {
            previous
                .last()
                .expect("chroma follows luma")
                .weights
                .clone()
        } else if transpose == Some(true) {
            let source = &previous[Av2QuantizerSize::Tx8x4 as usize * num_planes + plane].weights;
            let mut values = vec![0; width * height];
            for row in 0..height {
                for col in 0..width {
                    values[row * width + col] = source[col * height + row];
                }
            }
            values.into_boxed_slice()
        } else {
            Self::read_weights(b, width, height, symmetric == Some(true), &mut deltas)?
        };
        Ok(Self {
            qm_copy_from_previous_plane: copy,
            qm_8x8_is_symmetric: symmetric,
            qm_4x8_is_transpose_of_8x4: transpose,
            quant_delta: deltas.into_boxed_slice(),
            weights,
        })
    }

    fn read_weights<B: BitCursor>(
        b: &mut B,
        width: usize,
        height: usize,
        symmetric: bool,
        deltas: &mut Vec<i8>,
    ) -> Av2CodecResult<Box<[u8]>> {
        let f = Self::F;
        let mut values = vec![0; width * height];
        let mut quant = INITIAL_QUANT;
        let mut repeat = false;
        // §5.20.7.30 TX_CLASS_2D visits each diagonal from bottom to top.
        // For a symmetric matrix, (col, row) therefore precedes (row, col).
        let mut scan = 0;
        for diagonal in 0..width + height - 1 {
            for col in (diagonal + 1).saturating_sub(height)..=diagonal.min(width - 1) {
                let row = diagonal - col;
                if symmetric && col > row {
                    quant = values[col * width + row];
                } else if !repeat {
                    b.scope_indexed(f.coefficient, scan, |b| -> Av2CodecResult<()> {
                        // §4.11.4 svlc() and signed Exp-Golomb have the same
                        // mapping. The allowed delta range needs at most 17 bits.
                        let delta = b.try_map_se(f.quant_delta, |value| {
                            i8::try_from(value).map_err(|_| Av2CodecError::QuantizerDelta(value))
                        })?;
                        deltas.push(delta);
                        let next = quant.wrapping_add_signed(delta);
                        if next == 0 {
                            repeat = true;
                        } else {
                            quant = next;
                        }
                        b.computed(f.row, || (SyntaxValue::UInt(row as u64), None));
                        b.computed(f.col, || (SyntaxValue::UInt(col as u64), None));
                        b.computed(f.quant, || (SyntaxValue::UInt(u64::from(quant)), None));
                        Ok(())
                    })?;
                }
                values[row * width + col] = quant;
                scan += 1;
            }
        }
        Ok(values.into_boxed_slice())
    }
}
