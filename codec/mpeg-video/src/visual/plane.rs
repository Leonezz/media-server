//! The clock width and field order flags come from a validated VOL.
//! Coded texture and motion blocks remain in their original bit domain.
use super::{
    codes::{CodingType, DcThreshold},
    marker, remaining_range, stuffing,
    timing::Resolution,
};
use crate::{VideoError, VideoResult, error::invalid};
use std::{
    num::{NonZeroU8, NonZeroU16},
    ops::Range,
};
use wire_codec::{BitCursor, FieldSpec, MsbLookahead, WireCodecError, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) resolution: Resolution,
    pub(super) interlaced: bool,
    pub(super) quant_bits: u8,
    pub(super) new_prediction: bool,
    pub(super) reduced_resolution: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_transient(
    vop_id_for_prediction_indication,
    doc = "An explicit prediction identifier is present."
)]
#[wire_transient(marker_bit, doc = "Fixed separator following prediction identifiers.")]
pub struct Prediction {
    /// Identifier within the coded prediction sequence.
    pub vop_id: u16,
    /// Explicitly selected reference plane.
    pub vop_id_for_prediction: Option<u16>,
}
impl Prediction {
    fn read(b: &mut impl BitCursor, resolution: Resolution) -> VideoResult<Self> {
        let f = Self::F;
        let width = (resolution.increment_bits() + 3).min(15);
        let vop_id = b.u16_bits(f.vop_id, width)?;
        let vop_id_for_prediction = if b.bit(f.vop_id_for_prediction_indication)? {
            Some(b.u16_bits(f.vop_id_for_prediction, width)?)
        } else {
            None
        };
        marker(b, f.marker_bit)?;
        Ok(Self {
            vop_id,
            vop_id_for_prediction,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
pub struct Interlace {
    /// The top field precedes the bottom field.
    pub top_field_first: bool,
    /// Alternate coefficient scanning is enabled.
    pub alternate_vertical_scan_flag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_opaque(
    macroblocks,
    doc = "Coded video packets and trailing alignment within this plane."
)]
pub struct CodedPlane {
    /// Reference identifiers in new prediction mode.
    pub prediction: Option<Prediction>,
    /// Motion-compensation rounding in a P-VOP.
    pub vop_rounding_type: Option<bool>,
    /// Whether this plane uses the reduced resolution.
    pub vop_reduced_resolution: Option<bool>,
    /// Code for switching the intra DC VLC.
    #[wire(values=DcThreshold)]
    pub intra_dc_vlc_thr: DcThreshold,
    /// Field presentation order and vertical scanning flags.
    pub interlace: Option<Interlace>,
    /// Initial quantiser step.
    pub vop_quant: NonZeroU16,
    /// Forward prediction motion vector range code.
    pub vop_fcode_forward: Option<NonZeroU8>,
    /// Backward prediction motion vector range code.
    pub vop_fcode_backward: Option<NonZeroU8>,
    #[wire(skip)]
    /// Physical bits after the header, including the last byte's padding.
    pub macroblocks: Range<usize>,
}

fn fcode(b: &mut impl BitCursor, field: FieldSpec, name: &'static str) -> VideoResult<NonZeroU8> {
    b.try_map_bits(field, 3, |v| {
        NonZeroU8::new(v as u8).ok_or_else(|| invalid(name, v))
    })
}

impl CodedPlane {
    fn read(
        b: &mut impl BitCursor,
        layout: Layout,
        coding: CodingType,
        end: usize,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let prediction = if layout.new_prediction {
            Some(b.scope(f.prediction, |b| Prediction::read(b, layout.resolution))?)
        } else {
            None
        };
        let vop_rounding_type = if coding == CodingType::Predictive {
            Some(b.bit(f.vop_rounding_type)?)
        } else {
            None
        };
        let vop_reduced_resolution = if layout.reduced_resolution
            && matches!(coding, CodingType::Intra | CodingType::Predictive)
        {
            Some(b.bit(f.vop_reduced_resolution)?)
        } else {
            None
        };
        let intra_dc_vlc_thr = b.try_map_bits(f.intra_dc_vlc_thr, DcThreshold::BITS, |value| {
            DcThreshold::try_from(value as u8)
        })?;
        let interlace = if layout.interlaced {
            Some(b.scope(f.interlace, |b| {
                let q = Interlace::F;
                Ok::<_, VideoError>(Interlace {
                    top_field_first: b.bit(q.top_field_first)?,
                    alternate_vertical_scan_flag: b.bit(q.alternate_vertical_scan_flag)?,
                })
            })?)
        } else {
            None
        };
        let vop_quant = b.try_map_bits(f.vop_quant, u32::from(layout.quant_bits), |v| {
            NonZeroU16::new(v as u16).ok_or_else(|| invalid("vop_quant", v))
        })?;
        let vop_fcode_forward = if coding != CodingType::Intra {
            Some(fcode(b, f.vop_fcode_forward, "vop_fcode_forward")?)
        } else {
            None
        };
        let vop_fcode_backward = if coding == CodingType::Bidirectional {
            Some(fcode(b, f.vop_fcode_backward, "vop_fcode_backward")?)
        } else {
            None
        };
        let macroblocks = remaining_range(b, end);
        Ok(Self {
            prediction,
            vop_rounding_type,
            vop_reduced_resolution,
            intra_dc_vlc_thr,
            interlace,
            vop_quant,
            vop_fcode_forward,
            vop_fcode_backward,
            macroblocks,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_transient(marker_bit, doc = "Fixed separator around the subsecond clock.")]
#[wire_transient(vop_coded, doc = "The plane contains a coded picture.")]
pub struct Plane {
    /// Prediction mode of this video object plane.
    #[wire(values=CodingType)]
    pub vop_coding_type: CodingType,
    /// Number of whole seconds encoded by a run of ones and a zero.
    pub modulo_time_base: u16,
    /// Tick within the current second in VOL units.
    pub vop_time_increment: u16,
    /// Additional headers and packet data for a coded plane.
    pub coded: Option<CodedPlane>,
}
/// Fields repeated by a video packet header extension.
#[derive(Debug, Clone, Copy)]
pub(super) struct Prefix {
    pub coding: CodingType,
    pub seconds: u16,
    pub increment: u16,
}

pub(super) fn seconds(b: &mut impl BitCursor, field: FieldSpec) -> VideoResult<u16> {
    Ok(b.unary_ones(field, u16::MAX.into()).map_err(|e| match e {
        WireCodecError::ValueOutOfRange { .. } => VideoError::Limit {
            resource: "modulo_time_base seconds",
            limit: u16::MAX as usize,
        },
        e => e.into(),
    })? as u16)
}

impl Plane {
    pub(super) fn read(b: &mut impl MsbLookahead, layout: Layout, end: usize) -> VideoResult<Self> {
        Self::read_with(b, layout, end, |b, _, coded| {
            // Even the light path requires at least one bit of coded data.
            // Charge an empty range to the field that actually ran out of input.
            b.bit_range(
                CodedPlane::F.macroblocks,
                coded.macroblocks.len().max(1) as u32,
            )?;
            Ok(())
        })
        .map(|(plane, _)| plane)
    }

    /// The fast path keeps the texture opaque. A detailed reader starts
    /// on the very next bit in the same bounded cursor.
    pub(super) fn read_with<B: MsbLookahead, T>(
        b: &mut B,
        layout: Layout,
        end: usize,
        texture: impl FnOnce(&mut B, Prefix, &CodedPlane) -> VideoResult<T>,
    ) -> VideoResult<(Self, Option<T>)> {
        let f = Self::F;
        let vop_coding_type = b.try_map_bits(f.vop_coding_type, 2, |v| {
            let coding = CodingType::try_from(v as u8)?;
            // A sprite-enabled VOL was not admitted into this layout.
            if coding == CodingType::Sprite {
                Err(invalid("vop_coding_type", v))
            } else {
                Ok(coding)
            }
        })?;
        let modulo_time_base = seconds(b, f.modulo_time_base)?;
        marker(b, f.marker_bit)?;
        let vop_time_increment =
            layout
                .resolution
                .increment(b, f.vop_time_increment, "vop_time_increment")?;
        marker(b, f.marker_bit)?;
        let plane = |coded| Self {
            vop_coding_type,
            modulo_time_base,
            vop_time_increment,
            coded,
        };
        if !b.bit(f.vop_coded)? {
            stuffing(b)?;
            return Ok((plane(None), None));
        }
        b.scope(f.coded, |b| {
            let coded = CodedPlane::read(b, layout, vop_coding_type, end)?;
            let prefix = Prefix {
                coding: vop_coding_type,
                seconds: modulo_time_base,
                increment: vop_time_increment,
            };
            let data = texture(b, prefix, &coded)?;
            Ok((plane(Some(coded)), Some(data)))
        })
    }
}
