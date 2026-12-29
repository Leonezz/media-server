//! ISO/IEC 14496-2 §§6.2.6, 6.3.6 and Tables B.3–4. The direct
//! differential always has fcode 1. For interpolated field prediction,
//! *both* pairs of selectors precede the first motion vector.
use super::{BLOCKS, FieldReferences, MotionVector};
use crate::{VideoResult, codepoint::codebook};
use std::num::NonZeroU8;
use wire_codec::{BitCursor, InspectLabel, VlcTable, WireSchema};

#[derive(Clone, Copy, PartialEq, Eq, Debug, InspectLabel)]
enum Modb {
    Direct,
    TypeOnly,
    TypeAndPattern,
}

static MODB: VlcTable<Modb, 3> = codebook(&[
    ("1", Modb::Direct),
    ("01", Modb::TypeOnly),
    ("00", Modb::TypeAndPattern),
]);

#[derive(Clone, Copy, PartialEq, Eq, Debug, InspectLabel)]
enum Mode {
    Direct,
    Interpolated,
    Backward,
    Forward,
}

static MB_TYPE: VlcTable<Mode, 4> = codebook(&[
    ("1", Mode::Direct),
    ("01", Mode::Interpolated),
    ("001", Mode::Backward),
    ("0001", Mode::Forward),
]);

#[derive(Clone, Copy, PartialEq, Eq, Debug, InspectLabel)]
pub enum Dbquant {
    Unchanged,
    MinusTwo,
    PlusTwo,
}

static DBQUANT: VlcTable<Dbquant, 3> = codebook(&[
    ("0", Dbquant::Unchanged),
    ("10", Dbquant::MinusTwo),
    ("11", Dbquant::PlusTwo),
]);

impl Dbquant {
    pub(super) fn delta(self) -> i8 {
        match self {
            Self::Unchanged => 0,
            Self::MinusTwo => -2,
            Self::PlusTwo => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_backward_fields",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6.3",semantics="6.3.6.3")]
pub struct BackwardReferences {
    /// Select the bottom field of the future reference for the top field.
    pub backward_top_field_reference: bool,
    /// Select the bottom field of the future reference for the bottom field.
    pub backward_bottom_field_reference: bool,
}

impl BackwardReferences {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            backward_top_field_reference: b.bit(f.backward_top_field_reference)?,
            backward_bottom_field_reference: b.bit(f.backward_bottom_field_reference)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldVectors<R> {
    pub references: R,
    /// Top then bottom in the current picture.
    pub vectors: [MotionVector; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Directions<F, B = F> {
    Forward(F),
    Backward(B),
    Interpolated { forward: F, backward: B },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BMotion {
    /// No delta was transmitted for a one-bit direct macroblock.
    Direct(Option<MotionVector>),
    Frame(Directions<MotionVector>),
    Fields(Directions<FieldVectors<FieldReferences>, FieldVectors<BackwardReferences>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_bidirectional_macroblock",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6",semantics="6.3.6")]
#[wire_transient(
    modb,
    binary,
    doc = "Direct without a delta, or send a type with or without a block pattern."
)]
#[wire_transient(
    mb_type,
    binary,
    doc = "Select direct, interpolated, backward, or forward prediction."
)]
#[wire_transient(
    field_prediction,
    semantics = "6.3.6.3",
    doc = "Two field vectors per direction instead of one frame vector."
)]
#[wire_scope(
    direct_motion_vector,
    doc = "Direct mode displacement relative to the scaled reference vectors."
)]
#[wire_scope(
    forward_motion_vector,
    doc = "Motion towards the past reference in display order."
)]
#[wire_scope(
    backward_motion_vector,
    doc = "Motion towards the future reference in display order."
)]
pub struct Bidirectional {
    /// Six transmitted block flags. An explicit all-zero pattern is distinct from omission.
    #[wire(binary)]
    pub cbpb: Option<u8>,
    /// Relative quantiser update on a non-direct macroblock with texture.
    #[wire(binary)]
    pub dbquant: Option<Dbquant>,
    /// Field transform on an interlaced macroblock with texture.
    pub dct_type: Option<bool>,
    #[wire(skip)]
    pub motion: BMotion,
}

impl Bidirectional {
    pub(super) fn read<B: BitCursor>(
        b: &mut B,
        interlaced: bool,
        forward: NonZeroU8,
        backward: NonZeroU8,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let modb = b.vlc(f.modb, &MODB)?;
        if modb == Modb::Direct {
            return Ok(Self {
                cbpb: None,
                dbquant: None,
                dct_type: None,
                motion: BMotion::Direct(None),
            });
        }
        let mode = b.vlc(f.mb_type, &MB_TYPE)?;
        let cbpb = (modb == Modb::TypeAndPattern)
            .then(|| b.u8_bits(f.cbpb, BLOCKS as u32))
            .transpose()?;
        let textured = cbpb.unwrap_or(0) != 0;
        let dbquant = (textured && mode != Mode::Direct)
            .then(|| b.vlc(f.dbquant, &DBQUANT))
            .transpose()?;
        let dct_type = (interlaced && textured)
            .then(|| b.bit(f.dct_type))
            .transpose()?;
        let motion = Self::vectors(b, mode, interlaced, forward, backward)?;
        Ok(Self {
            cbpb,
            dbquant,
            dct_type,
            motion,
        })
    }

    fn vectors<B: BitCursor>(
        b: &mut B,
        mode: Mode,
        interlaced: bool,
        forward: NonZeroU8,
        backward: NonZeroU8,
    ) -> VideoResult<BMotion> {
        let f = Self::F;
        let past = |b: &mut B, index| {
            b.scope_indexed(f.forward_motion_vector, index, |b| {
                MotionVector::read(b, forward)
            })
        };
        let future = |b: &mut B, index| {
            b.scope_indexed(f.backward_motion_vector, index, |b| {
                MotionVector::read(b, backward)
            })
        };
        let past_fields = |b: &mut B, references| -> VideoResult<_> {
            Ok(FieldVectors {
                references,
                vectors: [past(b, 0)?, past(b, 1)?],
            })
        };
        let future_fields = |b: &mut B, references| -> VideoResult<_> {
            Ok(FieldVectors {
                references,
                vectors: [future(b, 0)?, future(b, 1)?],
            })
        };
        let fields = interlaced && mode != Mode::Direct && b.bit(f.field_prediction)?;
        Ok(match (mode, fields) {
            (Mode::Direct, _) => BMotion::Direct(Some(b.scope(f.direct_motion_vector, |b| {
                MotionVector::read(b, NonZeroU8::MIN)
            })?)),
            (Mode::Forward, false) => BMotion::Frame(Directions::Forward(past(b, 0)?)),
            (Mode::Backward, false) => BMotion::Frame(Directions::Backward(future(b, 0)?)),
            (Mode::Interpolated, false) => BMotion::Frame(Directions::Interpolated {
                forward: past(b, 0)?,
                backward: future(b, 0)?,
            }),
            (Mode::Forward, true) => {
                let refs = FieldReferences::read(b)?;
                BMotion::Fields(Directions::Forward(past_fields(b, refs)?))
            }
            (Mode::Backward, true) => {
                let refs = BackwardReferences::read(b)?;
                BMotion::Fields(Directions::Backward(future_fields(b, refs)?))
            }
            (Mode::Interpolated, true) => {
                let past_refs = FieldReferences::read(b)?;
                let future_refs = BackwardReferences::read(b)?;
                BMotion::Fields(Directions::Interpolated {
                    forward: past_fields(b, past_refs)?,
                    backward: future_fields(b, future_refs)?,
                })
            }
        })
    }
}
