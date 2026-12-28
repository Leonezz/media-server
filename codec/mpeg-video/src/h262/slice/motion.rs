//! Signalled motion modes and vector components. Predictor updates and
//! reference selection happen later in the picture reconstruction layer.
use std::borrow::Cow;
use wire_codec::{BitCursor, InspectLabel, WireSchema};

use super::{NonScalable, tables};
use crate::{
    VideoResult,
    error::{invalid, unsupported},
    h262::codes::{FCode, FieldMotionType, FrameMotionType, PictureStructure, PictureType},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.5.1",semantics="Table 6-17")]
pub struct FrameMode {
    /// Prediction type for a frame picture.
    #[wire(values=FrameMotionType)]
    pub frame_motion_type: FrameMotionType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.5.1",semantics="Table 6-18")]
pub struct FieldMode {
    /// Prediction type for a field picture.
    #[wire(values=FieldMotionType)]
    pub field_motion_type: FieldMotionType,
}

/// Only present when explicitly transmitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionMode {
    Frame(FrameMode),
    Field(FieldMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Frame,
    OneField,
    TwoFields,
    DualPrime,
}

impl MotionMode {
    pub(super) fn read(
        b: &mut impl BitCursor,
        ctx: NonScalable<'_>,
        signalled: bool,
    ) -> VideoResult<(Option<Self>, Shape)> {
        let frame = ctx.coding.picture_structure == PictureStructure::Frame;
        if !signalled {
            // Frame prediction and concealment vectors have an implicit type.
            return Ok((None, if frame { Shape::Frame } else { Shape::OneField }));
        }
        // Dual-prime is defined only for a P-picture (§7.6.1).
        let allow_dual = ctx.kind == PictureType::Predictive;
        if frame {
            let field = FrameMode::F.frame_motion_type;
            let frame_motion_type = b.try_map_bits(field, FrameMotionType::BITS, |v| {
                FrameMotionType::try_from(v as u8)
            })?;
            let shape = match frame_motion_type {
                FrameMotionType::Field => Shape::TwoFields,
                FrameMotionType::Frame => Shape::Frame,
                FrameMotionType::DualPrime if allow_dual => Shape::DualPrime,
                FrameMotionType::DualPrime => {
                    return Err(b.field_error(
                        field,
                        invalid("frame_motion_type", u8::from(frame_motion_type)),
                    ));
                }
                FrameMotionType::Reserved(v) => {
                    return Err(b.field_error(field, unsupported("frame_motion_type", v)));
                }
            };
            Ok((Some(Self::Frame(FrameMode { frame_motion_type })), shape))
        } else {
            let field = FieldMode::F.field_motion_type;
            let field_motion_type = b.try_map_bits(field, FieldMotionType::BITS, |v| {
                FieldMotionType::try_from(v as u8)
            })?;
            let shape = match field_motion_type {
                FieldMotionType::Field => Shape::OneField,
                FieldMotionType::Split => Shape::TwoFields,
                FieldMotionType::DualPrime if allow_dual => Shape::DualPrime,
                FieldMotionType::DualPrime => {
                    return Err(b.field_error(
                        field,
                        invalid("field_motion_type", u8::from(field_motion_type)),
                    ));
                }
                FieldMotionType::Reserved(v) => {
                    return Err(b.field_error(field, unsupported("field_motion_type", v)));
                }
            };
            Ok((Some(Self::Field(FieldMode { field_motion_type })), shape))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionCode(pub(super) i8);

impl MotionCode {
    pub fn value(self) -> i8 {
        self.0
    }
}

impl InspectLabel for MotionCode {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(self.0.to_string().into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum Differential {
    #[inspect(label = "-1")]
    MinusOne,
    #[inspect(label = "0")]
    Zero,
    #[inspect(label = "+1")]
    PlusOne,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.5.2.1",semantics="6.3.17.3")]
pub struct Axis {
    /// Signed motion code, including its sign bit (Table B.10).
    #[wire(binary)]
    pub motion_code: MotionCode,
    /// Least significant displacement bits when the code is non-zero.
    pub motion_residual: Option<u8>,
    /// Differential transmitted for dual-prime prediction (Table B.11).
    #[wire(binary)]
    pub dmvector: Option<Differential>,
}

impl Axis {
    fn read(b: &mut impl BitCursor, f_code: FCode, shape: Shape) -> VideoResult<Self> {
        let f = Self::F;
        let width = match f_code {
            FCode::Unused => return Err(invalid("f_code", u8::from(f_code))),
            FCode::Reserved(v) => return Err(unsupported("f_code", v)),
            code => u32::from(u8::from(code)) - 1,
        };
        let motion_code = b.vlc(f.motion_code, &tables::MOTION)?;
        let motion_residual = if width != 0 && motion_code.value() != 0 {
            Some(b.u8_bits(f.motion_residual, width)?)
        } else {
            None
        };
        let dmvector = if shape == Shape::DualPrime {
            Some(b.vlc(f.dmvector, &tables::DIFFERENTIAL)?)
        } else {
            None
        };
        Ok(Self {
            motion_code,
            motion_residual,
            dmvector,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.5.2",semantics="6.3.17.2")]
#[wire_scope(axis, doc = "Horizontal then vertical displacement components.")]
pub struct MotionVector {
    /// Select the bottom reference field when set.
    pub motion_vertical_field_select: Option<bool>,
    #[wire(skip)]
    pub axis: [Axis; 2],
}

impl MotionVector {
    fn read(b: &mut impl BitCursor, codes: [FCode; 2], shape: Shape) -> VideoResult<Self> {
        let f = Self::F;
        let motion_vertical_field_select = if matches!(shape, Shape::OneField | Shape::TwoFields) {
            Some(b.bit(f.motion_vertical_field_select)?)
        } else {
            None
        };
        let axis = [
            b.scope_indexed(f.axis, 0, |b| Axis::read(b, codes[0], shape))?,
            b.scope_indexed(f.axis, 1, |b| Axis::read(b, codes[1], shape))?,
        ];
        Ok(Self {
            motion_vertical_field_select,
            axis,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.5.2",semantics="6.3.17.2")]
#[wire_scope(vector, doc = "One vector for the selected prediction direction.")]
pub struct Vectors {
    #[wire(skip)]
    pub first: MotionVector,
    #[wire(skip)]
    pub second: Option<MotionVector>,
}

impl Vectors {
    pub(super) fn read(
        b: &mut impl BitCursor,
        codes: [FCode; 2],
        shape: Shape,
    ) -> VideoResult<Self> {
        let scope = Self::F.vector;
        let first = b.scope_indexed(scope, 0, |b| MotionVector::read(b, codes, shape))?;
        let second = if shape == Shape::TwoFields {
            Some(b.scope_indexed(scope, 1, |b| MotionVector::read(b, codes, shape))?)
        } else {
            None
        };
        Ok(Self { first, second })
    }
}
