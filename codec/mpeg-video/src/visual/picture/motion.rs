//! ISO/IEC 14496-2 §§6.2.6.2–3. Vectors are differentials. Field
//! selectors precede both vectors and are independent of display order.
use super::{LUMA, MotionCode};
use crate::{VideoResult, motion::MotionTable};
use std::num::NonZeroU8;
use wire_codec::{BitCursor, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_motion_vector",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6.2",semantics="6.3.6.2")]
pub struct MotionVector {
    /// Signed horizontal code, including its sign bit.
    #[wire(binary)]
    pub horizontal_mv_data: MotionCode,
    /// Low bits of the horizontal displacement magnitude.
    pub horizontal_mv_residual: Option<u8>,
    /// Signed vertical code, including its sign bit.
    #[wire(binary)]
    pub vertical_mv_data: MotionCode,
    /// Low bits of the vertical displacement magnitude.
    pub vertical_mv_residual: Option<u8>,
}

impl MotionVector {
    pub(super) fn read(b: &mut impl BitCursor, fcode: NonZeroU8) -> VideoResult<Self> {
        let f = Self::F;
        let width = u32::from(fcode.get() - 1);
        let (horizontal_mv_data, horizontal_mv_residual) =
            MotionTable::Visual.read(b, f.horizontal_mv_data, f.horizontal_mv_residual, width)?;
        let (vertical_mv_data, vertical_mv_residual) =
            MotionTable::Visual.read(b, f.vertical_mv_data, f.vertical_mv_residual, width)?;
        Ok(Self {
            horizontal_mv_data,
            horizontal_mv_residual,
            vertical_mv_data,
            vertical_mv_residual,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_forward_fields",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6.3",semantics="6.3.6.3")]
pub struct FieldReferences {
    /// Use the bottom reference field to predict the top field when set.
    pub forward_top_field_reference: bool,
    /// Use the bottom reference field to predict the bottom field when set.
    pub forward_bottom_field_reference: bool,
}

impl FieldReferences {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            forward_top_field_reference: b.bit(f.forward_top_field_reference)?,
            forward_bottom_field_reference: b.bit(f.forward_bottom_field_reference)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_forward_motion",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6",semantics="6.3.6")]
#[wire_transient(
    field_prediction,
    semantics = "6.3.6.3",
    doc = "Use field selectors and two vectors instead of one frame vector."
)]
#[wire_scope(motion_vector, doc = "Forward vector in transmission order.")]
pub enum ForwardMotion {
    Frame(MotionVector),
    /// Top field first, then bottom.
    Fields {
        references: FieldReferences,
        vectors: [MotionVector; 2],
    },
    /// Luma blocks in raster order.
    Four([MotionVector; LUMA]),
}

impl ForwardMotion {
    pub(super) fn read<B: BitCursor>(
        b: &mut B,
        fcode: NonZeroU8,
        interlaced: bool,
        four: bool,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let vector =
            |b: &mut B, i| b.scope_indexed(f.motion_vector, i, |b| MotionVector::read(b, fcode));
        Ok(if four {
            Self::Four([vector(b, 0)?, vector(b, 1)?, vector(b, 2)?, vector(b, 3)?])
        } else if interlaced && b.bit(f.field_prediction)? {
            let references = FieldReferences::read(b)?;
            Self::Fields {
                references,
                vectors: [vector(b, 0)?, vector(b, 1)?],
            }
        } else {
            Self::Frame(vector(b, 0)?)
        })
    }
}
