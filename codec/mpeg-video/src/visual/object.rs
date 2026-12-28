//! Visual objects and video signal information. Object and layer
//! identifiers have distinct priority fields and version tables.
use super::codes::{
    ColourPrimaries, MatrixCoefficients, ObjectType, TransferCharacteristics, Version, VideoFormat,
};
use crate::{VideoResult, error::invalid};
use std::num::NonZeroU8;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.2",semantics="6.3.2")]
pub struct ObjectIdentifier {
    /// Object syntax version.
    #[wire(values=Version)]
    pub visual_object_verid: Version,
    /// Decoding priority, where one is the highest.
    pub visual_object_priority: NonZeroU8,
}

pub(super) fn priority(
    b: &mut impl BitCursor,
    field: FieldSpec,
    name: &'static str,
) -> VideoResult<NonZeroU8> {
    b.try_map_bits(field, 3, |v| {
        NonZeroU8::new(v as u8).ok_or_else(|| invalid(name, v))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.2",semantics="6.3.2")]
pub struct ColourDescription {
    /// Source chromaticities.
    #[wire(values=ColourPrimaries)]
    pub colour_primaries: ColourPrimaries,
    /// Opto-electronic transfer function.
    #[wire(values=TransferCharacteristics)]
    pub transfer_characteristics: TransferCharacteristics,
    /// Luminance and chrominance equations.
    #[wire(values=MatrixCoefficients)]
    pub matrix_coefficients: MatrixCoefficients,
}

impl ColourDescription {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            colour_primaries: b.try_map_bits(f.colour_primaries, ColourPrimaries::BITS, |v| {
                ColourPrimaries::try_from(v as u8)
            })?,
            transfer_characteristics: b.try_map_bits(
                f.transfer_characteristics,
                TransferCharacteristics::BITS,
                |v| TransferCharacteristics::try_from(v as u8),
            )?,
            matrix_coefficients: b.try_map_bits(
                f.matrix_coefficients,
                MatrixCoefficients::BITS,
                |v| MatrixCoefficients::try_from(v as u8),
            )?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.2",semantics="6.3.2")]
#[wire_transient(colour_description, doc = "Presence of the source colour description.")]
pub struct VideoSignal {
    /// Source representation before coding.
    #[wire(values=VideoFormat)]
    pub video_format: VideoFormat,
    /// Whether full-range samples are signalled.
    pub video_range: bool,
    /// Explicit source colour information.
    pub colour: Option<ColourDescription>,
}

impl VideoSignal {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            video_format: b.try_map_bits(f.video_format, VideoFormat::BITS, |v| {
                VideoFormat::try_from(v as u8)
            })?,
            video_range: b.bit(f.video_range)?,
            colour: if b.bit(f.colour_description)? {
                Some(b.scope(f.colour, ColourDescription::read)?)
            } else {
                None
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.2",semantics="6.3.2")]
#[wire_transient(
    is_visual_object_identifier,
    doc = "Explicit version and priority follow."
)]
#[wire_transient(video_signal_type, doc = "A video signal description follows.")]
pub struct VisualObject {
    /// An absent identifier implies the first syntax version.
    pub identifier: Option<ObjectIdentifier>,
    /// Selects the syntax for the object.
    #[wire(values=ObjectType)]
    pub visual_object_type: ObjectType,
    /// Signal information for video and still textures.
    pub signal: Option<VideoSignal>,
}

impl VisualObject {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let identifier = if b.bit(f.is_visual_object_identifier)? {
            Some(b.scope(f.identifier, |b| {
                let h = ObjectIdentifier::F;
                Ok::<_, crate::VideoError>(ObjectIdentifier {
                    visual_object_verid: b.try_map_bits(
                        h.visual_object_verid,
                        Version::BITS,
                        |v| Version::try_from(v as u8),
                    )?,
                    visual_object_priority: priority(
                        b,
                        h.visual_object_priority,
                        "visual_object_priority",
                    )?,
                })
            })?)
        } else {
            None
        };
        let visual_object_type = b.try_map_bits(f.visual_object_type, ObjectType::BITS, |v| {
            ObjectType::try_from(v as u8)
        })?;
        let signal = if matches!(
            visual_object_type,
            ObjectType::Video | ObjectType::StillTexture
        ) && b.bit(f.video_signal_type)?
        {
            Some(b.scope(f.signal, VideoSignal::read)?)
        } else {
            None
        };
        Ok(Self {
            identifier,
            visual_object_type,
            signal,
        })
    }
}
