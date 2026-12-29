//! Inline VDR reshaping. The wire carries *all* pivot tables before the
//! first piece. Keep the coded deltas and coefficient words unchanged.
//! This layer never accumulates a curve or applies it to picture samples.

use super::{
    Coefficients, MappingId, Sequence,
    sequence::{bounded, remaining},
};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

const COMPONENTS: usize = 3;
const MAX_PIECES: u64 = 8;
const MMR_TERMS: usize = 7;
const MAX_MMR_ORDER: u64 = 3;
const MAX_POLYNOMIAL_ORDER: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mapping {
    Previous(Reference),
    Inline(Box<Inline>),
    // Neither pivot widths nor the representation of the coefficients
    // are known without a sequence. Do not assume a 10-bit base layer.
    MissingSequence { remaining_bits: u32 },
}

impl Mapping {
    pub(super) fn is_complete(&self) -> bool {
        match self {
            Self::Previous(_) => true,
            Self::Inline(data) => matches!(data.pieces, Pieces::Complete(_)),
            Self::MissingSequence { .. } => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
pub struct Reference {
    #[wire(doc = "Mapping ID required from a previous RPU in this sequence.")]
    pub prev_vdr_rpu_id: MappingId,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct Inline {
    #[wire(doc = "Identifier of the new mapping in the VDR mapping namespace.")]
    pub vdr_rpu_id: MappingId,
    #[wire(doc = "Mapping colour space. Only code zero is defined by this syntax.")]
    pub mapping_color_space: u8,
    #[wire(doc = "Mapping chroma format. Only code zero is defined by this syntax.")]
    pub mapping_chroma_format_idc: u8,
    #[wire(doc = "Coded pivot deltas, one table per component.")]
    pub component_pivots: [Pivots; COMPONENTS],
    #[wire(doc = "Residual prediction parameters, absent when the residual is disabled.")]
    pub nlq_pivots: Option<NlqPivots>,
    #[wire(doc = "Horizontal mapping partition count minus one.")]
    pub num_x_partitions_minus1: u64,
    #[wire(doc = "Vertical mapping partition count minus one.")]
    pub num_y_partitions_minus1: u64,
    #[wire(doc = "Piecewise reshaping functions for each component.")]
    pub pieces: Pieces,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
#[wire_transient(
    num_pivots_minus2,
    doc = "Number of coded pivots minus two, from zero to seven."
)]
pub struct Pivots {
    #[wire(doc = "First pivot followed by increments, each coded at base layer precision.")]
    pub pivot: Vec<Pivot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct Pivot {
    #[wire(doc = "Raw base layer pivot value or increment from the preceding pivot.")]
    pub pivot_value: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct NlqPivots {
    #[wire(doc = "Nonlinear quantization method. Zero selects a linear dead zone.")]
    pub nlq_method_idc: NlqMethod,
    #[wire(doc = "The two predictor pivot values, at base layer precision.")]
    pub nlq_pred_pivot: [NlqPivot; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct NlqPivot {
    #[wire(doc = "First predictor pivot or increment to the second pivot.")]
    pub nlq_pred_pivot_value: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
pub enum NlqMethod {
    LinearDeadzone = 0,
}

impl TryFrom<u64> for NlqMethod {
    type Error = WireCodecError;
    fn try_from(raw: u64) -> WireCodecResult<Self> {
        bounded(raw, Self::LinearDeadzone as u64)?;
        Ok(Self::LinearDeadzone)
    }
}

// No layout is assumed for the interpolation branch that the reference
// decoder also leaves unsupported. Keep all preceding pieces and the
// exact component where interpretation stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pieces {
    Complete(Parameters),
    Interpolation {
        prefix: [Curve; COMPONENTS],
        component: u8,
        /// Undelimited RPU tail, potentially including display metadata.
        remaining_bits: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct Parameters {
    #[wire(doc = "Reshaping functions in component order.")]
    pub curve: [Curve; COMPONENTS],
    #[wire(spec = media_standards::DOVI_NLQ_3_5,doc = "One set of nonlinear quantization parameters per component.")]
    pub nlq: Option<Box<[LinearDeadzone; COMPONENTS]>>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
#[wire_transient(
    mapping_idc,
    doc = "Function for this piece. Zero denotes a polynomial and one denotes multiple regression."
)]
#[wire_transient(poly_order_minus1, doc = "Order of this polynomial minus one.")]
#[wire_transient(
    linear_interp_flag,
    doc = "Linear interpolation in place of explicit first-order coefficients."
)]
pub struct Curve {
    #[wire(doc = "One function for each adjacent pair of pivots.")]
    pub piece: Vec<Piece>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
enum Method {
    Polynomial = 0,
    Mmr = 1,
}

impl TryFrom<u64> for Method {
    type Error = WireCodecError;
    fn try_from(raw: u64) -> WireCodecResult<Self> {
        Ok(
            if bounded(raw, Self::Mmr as u64)? == Self::Polynomial as u64 {
                Self::Polynomial
            } else {
                Self::Mmr
            },
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    Polynomial(Polynomial),
    Mmr(Mmr),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct Polynomial {
    #[wire(doc = "Two or three signed coefficients, including the constant.")]
    pub poly_coef: Vec<Coefficient<i64>>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
#[wire_transient(
    mmr_order_minus1,
    doc = "Number of regression orders minus one, from zero to two."
)]
pub struct Mmr {
    #[wire(doc = "Signed regression constant.")]
    pub mmr_constant: Coefficient<i64>,
    #[wire(doc = "Seven signed coefficients at each regression order.")]
    pub order: Vec<RegressionOrder>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5)]
pub struct RegressionOrder {
    #[wire(doc = "Signed coefficient for one regression term.")]
    pub mmr_coef: [Coefficient<i64>; MMR_TERMS],
}

/// Preserve the precise encoded representation, including negative integer
/// parts and the entire bit pattern of floating point values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_MAPPING_3_5,
       reference(spec = media_standards::DOVI_NLQ_3_5, role = syntax))]
pub struct Coefficient<T> {
    #[wire(doc = "Integer part of a fixed-point coefficient, absent for floating point.")]
    pub integer: Option<T>,
    #[wire(
        hex,
        doc = "Fractional bits for fixed point, otherwise the raw 32-bit floating point word."
    )]
    pub value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_NLQ_3_5)]
pub struct LinearDeadzone {
    #[wire(doc = "Offset at enhancement layer precision.")]
    pub nlq_offset: u16,
    #[wire(doc = "Maximum residual input value.")]
    pub vdr_in_max: Coefficient<u64>,
    #[wire(doc = "Slope of the linear dead zone.")]
    pub linear_deadzone_slope: Coefficient<u64>,
    #[wire(doc = "Threshold of the linear dead zone.")]
    pub linear_deadzone_threshold: Coefficient<u64>,
}

fn coefficient<C: BitCursor, T>(
    c: &mut C,
    representation: Coefficients,
    integer: impl FnOnce(&mut C, FieldSpec) -> WireCodecResult<T>,
) -> WireCodecResult<Coefficient<T>> {
    let f = Coefficient::<T>::F;
    let (integer, width) = match representation {
        Coefficients::Fixed(fixed) => (
            Some(integer(c, f.integer)?),
            fixed.coefficient_log2_denom.into(),
        ),
        Coefficients::Floating => (None, u32::BITS),
    };
    let value = if width == 0 {
        0
    } else {
        c.u32_bits(f.value, width)?
    };
    Ok(Coefficient { integer, value })
}

fn linear_deadzone<C: BitCursor>(
    c: &mut C,
    sequence: &Sequence,
) -> WireCodecResult<LinearDeadzone> {
    let f = LinearDeadzone::F;
    let precision = u8::BITS + u32::from(sequence.el_bit_depth_minus8.minus8());
    let read = |c: &mut C| coefficient(c, sequence.coefficients, C::ue);
    Ok(LinearDeadzone {
        nlq_offset: c.u16_bits(f.nlq_offset, precision)?,
        vdr_in_max: c.scope(f.vdr_in_max, read)?,
        linear_deadzone_slope: c.scope(f.linear_deadzone_slope, read)?,
        linear_deadzone_threshold: c.scope(f.linear_deadzone_threshold, read)?,
    })
}

fn piece<C: BitCursor>(c: &mut C, repr: Coefficients) -> WireCodecResult<Option<Piece>> {
    let f = Curve::F;
    let read = |c: &mut C| coefficient(c, repr, C::se);
    let piece = match c.try_map_ue(f.mapping_idc, Method::try_from)? {
        Method::Polynomial => {
            let order = c.try_map_ue(f.poly_order_minus1, |n| {
                bounded(n, MAX_POLYNOMIAL_ORDER - 1)
            })? + 1;
            if order == 1 && c.bit(f.linear_interp_flag)? {
                return Ok(None);
            }
            let mut poly_coef = Vec::with_capacity(order as usize + 1);
            for index in 0..=order {
                poly_coef.push(c.scope_indexed(Polynomial::F.poly_coef, index as u32, read)?);
            }
            Piece::Polynomial(Polynomial { poly_coef })
        }
        Method::Mmr => {
            let f = Mmr::F;
            let count =
                c.try_map_bits(f.mmr_order_minus1, 2, |n| bounded(n, MAX_MMR_ORDER - 1))? + 1;
            let mmr_constant = c.scope(f.mmr_constant, read)?;
            let mut order = Vec::with_capacity(count as usize);
            for j in 0..count {
                order.push(
                    c.scope_indexed(f.order, j as u32, |c| -> WireCodecResult<_> {
                        let mut term =
                            |index| c.scope_indexed(RegressionOrder::F.mmr_coef, index, read);
                        let mut mmr_coef = [term(0)?; MMR_TERMS];
                        for (i, slot) in mmr_coef.iter_mut().enumerate().skip(1) {
                            *slot = term(i as u32)?;
                        }
                        Ok(RegressionOrder { mmr_coef })
                    })?,
                );
            }
            Piece::Mmr(Mmr {
                mmr_constant,
                order,
            })
        }
    };
    Ok(Some(piece))
}

fn components<T>(
    mut parse: impl FnMut(u32) -> WireCodecResult<T>,
) -> WireCodecResult<[T; COMPONENTS]> {
    Ok([parse(0)?, parse(1)?, parse(2)?])
}

fn pieces(
    c: &mut impl BitCursor,
    sequence: &Sequence,
    pivots: &[Pivots; COMPONENTS],
) -> WireCodecResult<Pieces> {
    let f = Parameters::F;
    let mut curve = pivots.each_ref().map(|p| Curve {
        piece: Vec::with_capacity(p.pivot.len() - 1),
    });
    let interrupted = c.scope(Inline::F.pieces, |c| -> WireCodecResult<_> {
        for (index, (table, out)) in pivots.iter().zip(&mut curve).enumerate() {
            let complete =
                c.scope_indexed(f.curve, index as u32, |c| -> WireCodecResult<bool> {
                    for i in 0..table.pivot.len() - 1 {
                        let Some(value) = c.scope_indexed(Curve::F.piece, i as u32, |c| {
                            piece(c, sequence.coefficients)
                        })?
                        else {
                            return Ok(false);
                        };
                        out.piece.push(value);
                    }
                    Ok(true)
                })?;
            if !complete {
                return Ok(Some(index as u8));
            }
        }
        Ok(None)
    })?;
    if let Some(component) = interrupted {
        return Ok(Pieces::Interpolation {
            prefix: curve,
            component,
            remaining_bits: remaining(c)?,
        });
    }
    // NLQ belongs to the inline mapping, outside the curve tables.
    let nlq = if sequence.disable_residual_flag {
        None
    } else {
        Some(Box::new(components(|i| {
            c.scope_indexed(f.nlq, i, |c| linear_deadzone(c, sequence))
        })?))
    };
    Ok(Pieces::Complete(Parameters { curve, nlq }))
}

fn pivots(c: &mut impl BitCursor, width: u32) -> WireCodecResult<Pivots> {
    let f = Pivots::F;
    let count = c.try_map_ue(f.num_pivots_minus2, |n| bounded(n, MAX_PIECES - 1))? + 2;
    let mut pivot = Vec::with_capacity(count as usize);
    for i in 0..count {
        pivot.push(
            c.scope_indexed(f.pivot, i as u32, |c| -> WireCodecResult<_> {
                Ok(Pivot {
                    pivot_value: c.u16_bits(Pivot::F.pivot_value, width)?,
                })
            })?,
        );
    }
    Ok(Pivots { pivot })
}

fn nlq_pivots(c: &mut impl BitCursor, width: u32) -> WireCodecResult<NlqPivots> {
    let f = NlqPivots::F;
    let nlq_method_idc = c.try_map_bits(f.nlq_method_idc, 3, NlqMethod::try_from)?;
    let mut read = |i| {
        c.scope_indexed(f.nlq_pred_pivot, i, |c| -> WireCodecResult<_> {
            Ok(NlqPivot {
                nlq_pred_pivot_value: c.u16_bits(NlqPivot::F.nlq_pred_pivot_value, width)?,
            })
        })
    };
    Ok(NlqPivots {
        nlq_method_idc,
        nlq_pred_pivot: [read(0)?, read(1)?],
    })
}

pub(super) fn inline(c: &mut impl BitCursor, sequence: &Sequence) -> WireCodecResult<Box<Inline>> {
    let f = Inline::F;
    let vdr_rpu_id = MappingId::read(c, f.vdr_rpu_id)?;
    let zero = |raw| bounded(raw, 0).map(|v| v as u8);
    let mapping_color_space = c.try_map_ue(f.mapping_color_space, zero)?;
    let mapping_chroma_format_idc = c.try_map_ue(f.mapping_chroma_format_idc, zero)?;
    let width = u8::BITS + u32::from(sequence.bl_bit_depth_minus8);
    let component_pivots =
        components(|i| c.scope_indexed(f.component_pivots, i, |c| pivots(c, width)))?;
    let nlq_pivots = (!sequence.disable_residual_flag)
        .then(|| c.scope(f.nlq_pivots, |c| nlq_pivots(c, width)))
        .transpose()?;
    let num_x_partitions_minus1 = c.ue(f.num_x_partitions_minus1)?;
    let num_y_partitions_minus1 = c.ue(f.num_y_partitions_minus1)?;
    let pieces = pieces(c, sequence, &component_pivots)?;
    Ok(Box::new(Inline {
        vdr_rpu_id,
        mapping_color_space,
        mapping_chroma_format_idc,
        component_pivots,
        nlq_pivots,
        num_x_partitions_minus1,
        num_y_partitions_minus1,
        pieces,
    }))
}
