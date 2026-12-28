//! H.262 sequence parameters and transmitted quantisation matrices.
use super::codes::{
    AspectRatio, ChromaFormat, ColourPrimaries, EscapeProfileLevel, FrameRate, Level,
    MatrixCoefficients, Profile, TransferCharacteristics, VideoFormat,
};
use crate::{VideoResult, error::invalid, start::literal};
use std::num::NonZeroU16;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

pub(super) const MB_SIDE: u16 = 16;
const MATRIX_LEN: usize = 64;
const INTRA_DC: u8 = 8;
const SIZE_BITS: u32 = 12;
const RATE_BITS: u32 = 18;
const BUFFER_BITS: u32 = 10;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.3.2",semantics="6.3.11")]
#[wire_scope(
    entry,
    doc = "One transmitted matrix coefficient in default zigzag order."
)]
pub struct QuantiserMatrix {
    /// Values in bitstream order. Alternate scan does not affect this order.
    pub coefficient: [u8; MATRIX_LEN],
}

#[derive(Clone, Copy)]
pub(super) enum MatrixKind {
    Intra,
    NonIntra,
}

impl MatrixKind {
    pub(super) fn check(self, index: usize, value: u8) -> VideoResult<u8> {
        if value == 0 || (index == 0 && matches!(self, Self::Intra) && value != INTRA_DC) {
            return Err(invalid("quantiser_matrix", value));
        }
        Ok(value)
    }
}

fn matrix(
    b: &mut impl BitCursor,
    flag: FieldSpec,
    field: FieldSpec,
    kind: MatrixKind,
) -> VideoResult<Option<Box<QuantiserMatrix>>> {
    if !b.bit(flag)? {
        return Ok(None);
    }
    b.scope(field, |b| {
        let mut coefficient = [0; MATRIX_LEN];
        let f = QuantiserMatrix::F;
        for (i, v) in coefficient.iter_mut().enumerate() {
            *v = b.scope_indexed(f.entry, i as u32, |b| {
                b.try_map_bits(f.coefficient, 8, |v| kind.check(i, v as u8))
            })?;
        }
        Ok(Some(Box::new(QuantiserMatrix { coefficient })))
    })
}

fn size(b: &mut impl BitCursor, field: FieldSpec, name: &'static str) -> VideoResult<NonZeroU16> {
    b.try_map_bits(field, SIZE_BITS, |v| {
        NonZeroU16::new(v as u16).ok_or_else(|| invalid(name, v))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.1",semantics="6.3.3")]
#[wire_transient(
    marker_bit,
    doc = "Required one bit separates the bit rate and VBV size."
)]
#[wire_transient(
    constrained_parameters_flag,
    doc = "MPEG-1 compatibility field fixed to zero in H.262."
)]
#[wire_transient(
    load_intra_quantiser_matrix,
    doc = "Presence of a transmitted intra matrix."
)]
#[wire_transient(
    load_non_intra_quantiser_matrix,
    doc = "Presence of a transmitted non-intra matrix."
)]
pub struct SequenceHeader {
    /// Low twelve bits of the displayable luminance width in samples.
    pub horizontal_size_value: NonZeroU16,
    /// Low twelve bits of the displayable luminance height in lines.
    pub vertical_size_value: NonZeroU16,
    /// Square-sample or display aspect ratio code.
    #[wire(values = AspectRatio)]
    pub aspect_ratio_information: AspectRatio,
    /// Base frame frequency before the sequence extension multiplier.
    #[wire(values = FrameRate)]
    pub frame_rate_code: FrameRate,
    /// Low eighteen bits of the maximum VBV input rate in 400 bit/s units.
    pub bit_rate_value: u32,
    /// Low ten bits of the VBV size in 16,384-bit units.
    pub vbv_buffer_size_value: u16,
    /// Intra coefficients in default zigzag order, if transmitted.
    pub intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
    /// Non-intra coefficients in default zigzag order, if transmitted.
    pub non_intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
}

impl SequenceHeader {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let horizontal_size_value = size(b, f.horizontal_size_value, "horizontal_size_value")?;
        let vertical_size_value = size(b, f.vertical_size_value, "vertical_size_value")?;
        let aspect_ratio_information =
            b.try_map_bits(f.aspect_ratio_information, AspectRatio::BITS, |v| {
                AspectRatio::try_from(v as u8)
            })?;
        let frame_rate_code = b.try_map_bits(f.frame_rate_code, FrameRate::BITS, |v| {
            FrameRate::try_from(v as u8)
        })?;
        let bit_rate_value = b.bits(f.bit_rate_value, RATE_BITS)? as u32;
        literal(b, f.marker_bit, 1, 1, "marker_bit")?;
        let vbv_buffer_size_value = b.bits(f.vbv_buffer_size_value, BUFFER_BITS)? as u16;
        literal(
            b,
            f.constrained_parameters_flag,
            1,
            0,
            "constrained_parameters_flag",
        )?;
        Ok(Self {
            horizontal_size_value,
            vertical_size_value,
            aspect_ratio_information,
            frame_rate_code,
            bit_rate_value,
            vbv_buffer_size_value,
            intra_quantiser_matrix: matrix(
                b,
                f.load_intra_quantiser_matrix,
                f.intra_quantiser_matrix,
                MatrixKind::Intra,
            )?,
            non_intra_quantiser_matrix: matrix(
                b,
                f.load_non_intra_quantiser_matrix,
                f.non_intra_quantiser_matrix,
                MatrixKind::NonIntra,
            )?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.3.2",semantics="6.3.11")]
#[wire_transient(
    load_intra_quantiser_matrix,
    doc = "Presence of an intra matrix update."
)]
#[wire_transient(
    load_non_intra_quantiser_matrix,
    doc = "Presence of a non-intra matrix update."
)]
#[wire_transient(
    load_chroma_intra_quantiser_matrix,
    doc = "Presence of a chroma intra matrix update."
)]
#[wire_transient(
    load_chroma_non_intra_quantiser_matrix,
    doc = "Presence of a chroma non-intra matrix update."
)]
pub struct QuantMatrixExtension {
    /// Intra coefficients in default zigzag order, if transmitted.
    pub intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
    /// Non-intra coefficients in default zigzag order, if transmitted.
    pub non_intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
    /// Optional replacement for the chrominance intra matrix.
    pub chroma_intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
    /// Optional replacement for the chrominance non-intra matrix.
    pub chroma_non_intra_quantiser_matrix: Option<Box<QuantiserMatrix>>,
}

impl QuantMatrixExtension {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            intra_quantiser_matrix: matrix(
                b,
                f.load_intra_quantiser_matrix,
                f.intra_quantiser_matrix,
                MatrixKind::Intra,
            )?,
            non_intra_quantiser_matrix: matrix(
                b,
                f.load_non_intra_quantiser_matrix,
                f.non_intra_quantiser_matrix,
                MatrixKind::NonIntra,
            )?,
            chroma_intra_quantiser_matrix: matrix(
                b,
                f.load_chroma_intra_quantiser_matrix,
                f.chroma_intra_quantiser_matrix,
                MatrixKind::Intra,
            )?,
            chroma_non_intra_quantiser_matrix: matrix(
                b,
                f.load_chroma_non_intra_quantiser_matrix,
                f.chroma_non_intra_quantiser_matrix,
                MatrixKind::NonIntra,
            )?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="Table 8-1",semantics="Table 8-2",semantics="Table 8-3")]
pub struct StandardProfileLevel {
    /// Regular profile code when the escape bit is zero.
    #[wire(values = Profile)]
    pub profile_identification: Profile,
    /// Regular level code when the escape bit is zero.
    #[wire(values = Level)]
    pub level_identification: Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="Table 8-4")]
pub struct EscapedProfileLevel {
    /// Seven-bit combined assignment following the escape bit.
    #[wire(values = EscapeProfileLevel)]
    pub assignment: EscapeProfileLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileLevel {
    Standard(StandardProfileLevel),
    Escape(EscapedProfileLevel),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.3",semantics="6.3.5")]
#[wire_transient(escape_bit, doc = "Select the combined assignment in Table 8-4.")]
#[wire_transient(
    marker_bit,
    doc = "Required one bit separates the rate and buffer extensions."
)]
pub struct SequenceExtension {
    /// Regular profile and level or a combined escape code.
    pub profile_and_level_indication: ProfileLevel,
    /// All coded pictures are progressive frame pictures when set.
    pub progressive_sequence: bool,
    /// Horizontal and vertical chroma sampling relative to luma.
    #[wire(values = ChromaFormat)]
    pub chroma_format: ChromaFormat,
    /// Most significant two bits of the displayable width.
    pub horizontal_size_extension: u8,
    /// Most significant two bits of the displayable height.
    pub vertical_size_extension: u8,
    /// Most significant twelve bits of the VBV input rate.
    pub bit_rate_extension: u16,
    /// Most significant eight bits of the VBV size.
    pub vbv_buffer_size_extension: u8,
    /// Signals decoding with no B-picture reordering delay.
    pub low_delay: bool,
    /// Numerator of the frame-rate multiplier minus one.
    pub frame_rate_extension_n: u8,
    /// Denominator of the frame-rate multiplier minus one.
    pub frame_rate_extension_d: u8,
}

impl SequenceExtension {
    pub(super) fn read(b: &mut impl BitCursor, base: Option<&SequenceHeader>) -> VideoResult<Self> {
        let f = Self::F;
        let profile_and_level_indication = b.scope(f.profile_and_level_indication, |b| {
            if b.bit(f.escape_bit)? {
                let assignment = b.try_map_bits(
                    EscapedProfileLevel::F.assignment,
                    EscapeProfileLevel::BITS,
                    |v| EscapeProfileLevel::try_from(v as u8),
                )?;
                Ok::<_, crate::VideoError>(ProfileLevel::Escape(EscapedProfileLevel { assignment }))
            } else {
                let p = StandardProfileLevel::F;
                Ok(ProfileLevel::Standard(StandardProfileLevel {
                    profile_identification: b.try_map_bits(
                        p.profile_identification,
                        Profile::BITS,
                        |v| Profile::try_from(v as u8),
                    )?,
                    level_identification: b.try_map_bits(
                        p.level_identification,
                        Level::BITS,
                        |v| Level::try_from(v as u8),
                    )?,
                }))
            }
        })?;
        let progressive_sequence = b.bit(f.progressive_sequence)?;
        let chroma_format = b.try_map_bits(f.chroma_format, ChromaFormat::BITS, |v| {
            ChromaFormat::try_from(v as u8)
        })?;
        let horizontal_size_extension = b.bits(f.horizontal_size_extension, 2)? as u8;
        let vertical_size_extension = b.bits(f.vertical_size_extension, 2)? as u8;
        // Only the combined 30-bit rate is forbidden to be zero.
        let bit_rate_extension = b.try_map_bits(f.bit_rate_extension, 12, |n| {
            if n == 0 && base.is_some_and(|h| h.bit_rate_value == 0) {
                Err(invalid("bit_rate", n))
            } else {
                Ok(n as u16)
            }
        })?;
        literal(b, f.marker_bit, 1, 1, "marker_bit")?;
        Ok(Self {
            profile_and_level_indication,
            progressive_sequence,
            chroma_format,
            horizontal_size_extension,
            vertical_size_extension,
            bit_rate_extension,
            vbv_buffer_size_extension: b.bits(f.vbv_buffer_size_extension, 8)? as u8,
            low_delay: b.bit(f.low_delay)?,
            frame_rate_extension_n: b.bits(f.frame_rate_extension_n, 2)? as u8,
            frame_rate_extension_d: b.bits(f.frame_rate_extension_d, 5)? as u8,
        })
    }
}

/// An adjacent H.262 header and extension. The shared prefix of an
/// MPEG-1 sequence alone cannot establish this identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sequence<'a> {
    pub(super) header: &'a SequenceHeader,
    pub(super) extension: &'a SequenceExtension,
}

impl<'a> Sequence<'a> {
    pub fn header(self) -> &'a SequenceHeader {
        self.header
    }

    pub fn extension(self) -> &'a SequenceExtension {
        self.extension
    }

    pub fn dimensions(self) -> (u16, u16) {
        let h = self.header;
        let e = self.extension;
        (
            (u16::from(e.horizontal_size_extension) << SIZE_BITS) | h.horizontal_size_value.get(),
            (u16::from(e.vertical_size_extension) << SIZE_BITS) | h.vertical_size_value.get(),
        )
    }

    /// §6.3.3 rounds an interlaced sequence to complete field pairs.
    pub(super) fn macroblock_dimensions(self) -> (u16, u16) {
        let (width, height) = self.dimensions();
        let rows = if self.extension.progressive_sequence {
            height.div_ceil(MB_SIDE)
        } else {
            height.div_ceil(2 * MB_SIDE) * 2
        };
        (width.div_ceil(MB_SIDE), rows)
    }

    pub fn bit_rate(self) -> u64 {
        let rate = (u64::from(self.extension.bit_rate_extension) << RATE_BITS)
            | u64::from(self.header.bit_rate_value);
        rate * 400
    }

    pub fn vbv_buffer_bits(self) -> u32 {
        let size = (u32::from(self.extension.vbv_buffer_size_extension) << BUFFER_BITS)
            | u32::from(self.header.vbv_buffer_size_value);
        size * (16 * 1024)
    }

    /// Exact numerator and denominator, without rounding to a nominal rate.
    pub fn frame_rate(self) -> Option<(u32, u32)> {
        let (n, d) = self.header.frame_rate_code.ratio()?;
        Some((
            n * (u32::from(self.extension.frame_rate_extension_n) + 1),
            d * (u32::from(self.extension.frame_rate_extension_d) + 1),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.4",semantics="6.3.6")]
pub struct ColourDescription {
    /// Chromaticities of the source primaries and reference white.
    #[wire(values=ColourPrimaries)]
    pub colour_primaries: ColourPrimaries,
    /// Transfer function of the source video.
    #[wire(values=TransferCharacteristics)]
    pub transfer_characteristics: TransferCharacteristics,
    /// Matrix used to derive the video components.
    #[wire(values=MatrixCoefficients)]
    pub matrix_coefficients: MatrixCoefficients,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.4",semantics="6.3.6")]
#[wire_transient(colour_description, doc = "Presence of the three colour codes.")]
#[wire_transient(marker_bit, doc = "Required one bit between display dimensions.")]
pub struct SequenceDisplay {
    /// Representation of the source pictures before coding.
    #[wire(values = VideoFormat)]
    pub video_format: VideoFormat,
    /// Explicit colour description, if present in the extension.
    pub colour: Option<ColourDescription>,
    /// Width of the intended display rectangle in samples.
    pub display_horizontal_size: u16,
    /// Height of the intended display rectangle in lines.
    pub display_vertical_size: u16,
}

impl SequenceDisplay {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let video_format = b.try_map_bits(f.video_format, VideoFormat::BITS, |v| {
            VideoFormat::try_from(v as u8)
        })?;
        let colour = if b.bit(f.colour_description)? {
            Some(b.scope(f.colour, |b| {
                let c = ColourDescription::F;
                Ok::<_, crate::VideoError>(ColourDescription {
                    colour_primaries: b.try_map_bits(
                        c.colour_primaries,
                        ColourPrimaries::BITS,
                        |v| ColourPrimaries::try_from(v as u8),
                    )?,
                    transfer_characteristics: b.try_map_bits(
                        c.transfer_characteristics,
                        TransferCharacteristics::BITS,
                        |v| TransferCharacteristics::try_from(v as u8),
                    )?,
                    matrix_coefficients: b.try_map_bits(
                        c.matrix_coefficients,
                        MatrixCoefficients::BITS,
                        |v| MatrixCoefficients::try_from(v as u8),
                    )?,
                })
            })?)
        } else {
            None
        };
        let display_horizontal_size = b.bits(f.display_horizontal_size, 14)? as u16;
        literal(b, f.marker_bit, 1, 1, "marker_bit")?;
        let display_vertical_size = b.bits(f.display_vertical_size, 14)? as u16;
        Ok(Self {
            video_format,
            colour,
            display_horizontal_size,
            display_vertical_size,
        })
    }
}
