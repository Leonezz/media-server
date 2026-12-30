use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, FieldSpec, StructSchema, WireDecode,
    WireDecodeWith, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

/// Color description variant inside `ColourInformationBox` (`colr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColourType {
    /// QuickTime labels have no range bit. Absence is distinct from
    /// an explicit limited-range declaration in an nclx box.
    Nclc {
        colour_primaries: u16,
        transfer_characteristics: u16,
        matrix_coefficients: u16,
    },
    Nclx {
        colour_primaries: u16,
        transfer_characteristics: u16,
        matrix_coefficients: u16,
        full_range_flag: bool,
    },
    RestrictedIcc(Bytes),
    UnrestrictedIcc(Bytes),
    Unknown {
        colour_type: FourCC,
        payload: Bytes,
    },
}

// These 16-bit indices belong to the pinned QuickTime specification.
// Do not truncate to CICP bytes or reject values assigned in later profiles.
mod nclc {
    use wire_codec::{InspectValues, RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

    const UNKNOWN: ValueInfo = ValueInfo {
        key: ValueKey::Exact(2),
        label: "Unknown",
        summary: Some("The colour parameter is explicitly unknown."),
        status: ValueStatus::Unspecified,
        refs: &[],
    };

    const fn assigned(code: u16, label: &'static str, summary: &'static str) -> ValueInfo {
        ValueInfo {
            key: ValueKey::Exact(code as u64),
            label,
            summary: Some(summary),
            status: ValueStatus::Assigned,
            refs: &[],
        }
    }

    const fn reserved(first: u16, last: u16) -> ValueInfo {
        ValueInfo {
            key: if first == last {
                ValueKey::Exact(first as u64)
            } else {
                ValueKey::Range(first as u64, last as u64)
            },
            label: "Reserved (QTFF 2016)",
            summary: Some("This QuickTime edition assigns no meaning to the index."),
            status: ValueStatus::Reserved,
            refs: &[],
        }
    }

    macro_rules! index {
        ($name:ident, $id:literal, $field:literal, $($entry:expr),+ $(,)?) => {
            pub(super) struct $name;
            impl InspectValues for $name {
                const TABLE: &'static ValueTable = {
                    static TABLE: ValueTable = ValueTable::new(
                        $id,
                        &[media_standards::QTFF.reference(
                            RefRole::ValueTable,
                            Some(concat!("Color parameter atom ('colr'), ", $field)),
                        )],
                        &[$($entry),+],
                    );
                    &TABLE
                };
            }
        };
    }

    index!(
        Primaries,
        "quicktime.nclc.primaries",
        "Primaries index",
        reserved(0, 0),
        assigned(1, "BT.709", "HDTV primaries with a D65 white point."),
        UNKNOWN,
        reserved(3, 4),
        assigned(
            5,
            "BT.601 (625-line)",
            "625-line primaries with a D65 white point."
        ),
        assigned(
            6,
            "BT.601 (525-line)",
            "525-line primaries with a D65 white point."
        ),
        reserved(7, 8),
        assigned(9, "BT.2020", "UHDTV primaries with a D65 white point."),
        reserved(10, 10),
        assigned(
            11,
            "DCI P3",
            "P3 primaries with the SMPTE RP 431-2 white point."
        ),
        assigned(12, "Display P3", "P3 primaries with a D65 white point."),
        reserved(13, u16::MAX),
    );
    index!(
        Transfer,
        "quicktime.nclc.transfer",
        "Transfer function index",
        reserved(0, 0),
        assigned(1, "BT.709", "BT.709 nonlinear encoding of RGB components."),
        UNKNOWN,
        reserved(3, 6),
        assigned(7, "SMPTE 240M", "SMPTE 240M transfer function."),
        reserved(8, 16),
        assigned(17, "SMPTE ST 428-1", "Digital cinema transfer function."),
        reserved(18, u16::MAX),
    );
    index!(
        Matrix,
        "quicktime.nclc.matrix",
        "Matrix index",
        reserved(0, 0),
        assigned(1, "BT.709", "HDTV luma and colour difference coefficients."),
        UNKNOWN,
        reserved(3, 5),
        assigned(
            6,
            "BT.601",
            "Standard-definition luma and colour difference coefficients."
        ),
        assigned(7, "SMPTE 240M", "SMPTE 240M matrix coefficients."),
        reserved(8, 8),
        assigned(9, "BT.2020 NCL", "BT.2020 non-constant luminance matrix."),
        reserved(10, u16::MAX),
    );
}

/// `ColourInformationBox` (`colr`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "colr", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.5.2")]
#[wire_transient(
    colour_type,
    reference(spec = media_standards::QTFF, role = syntax),
    doc = "Four-character colour type selecting a coded description (`nclx` or QuickTime `nclc`) or an ICC profile (`rICC` or `prof`)."
)]
#[wire_transient(
    colour_primaries,
    values = wire_codec::cicp::CicpColorPrimariesV4,
    semantics = "12.1.5.3",
    doc = "Chromaticity coordinates code for the nclx source primaries."
)]
#[wire_transient(
    transfer_characteristics,
    values = wire_codec::cicp::CicpTransferCharacteristicsV4,
    semantics = "12.1.5.3",
    doc = "Transfer characteristic of the nclx colour signal."
)]
#[wire_transient(
    matrix_coefficients,
    values = wire_codec::cicp::CicpMatrixCoefficientsV4,
    semantics = "12.1.5.3",
    doc = "Matrix coefficients for luma and chroma derivation in nclx."
)]
#[wire_transient(
    nclc_colour_primaries,
    id = "nclc_colour_primaries",
    rename = "colour_primaries",
    values = nclc::Primaries,
    direct_only,
    spec = media_standards::QTFF,
    doc = "QuickTime nclc primary colour index."
)]
#[wire_transient(
    nclc_transfer_characteristics,
    id = "nclc_transfer_characteristics",
    rename = "transfer_characteristics",
    values = nclc::Transfer,
    direct_only,
    spec = media_standards::QTFF,
    doc = "QuickTime nclc transfer function index."
)]
#[wire_transient(
    nclc_matrix_coefficients,
    id = "nclc_matrix_coefficients",
    rename = "matrix_coefficients",
    values = nclc::Matrix,
    direct_only,
    spec = media_standards::QTFF,
    doc = "QuickTime nclc matrix index."
)]
#[wire_scope(
    nclx_flags,
    doc = "Bit-packed byte holding the `nclx` full-range flag and trailing reserved bits."
)]
#[wire_transient(
    full_range_flag,
    doc = "One-bit `nclx` flag indicating full-range luma and chroma values when set, or limited range when clear."
)]
#[wire_transient(
    reserved,
    doc = "Seven trailing reserved bits in the `nclx` flags byte."
)]
#[wire_transient(
    icc_profile,
    doc = "Remaining bytes carrying the restricted (`rICC`) or unrestricted (`prof`) ICC colour profile payload."
)]
#[wire_transient(
    unknown_payload,
    doc = "Remaining unparsed payload bytes for an unrecognized colour type."
)]
pub struct ColourInformationBox {
    #[wire(skip)]
    pub colour_type: ColourType,
}

impl WireInspect for ColourInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let cc = FourCC::from_be_u32(c.u32_be(f.colour_type)?);
        let colour_type = if cc == FourCC::NCLC {
            ColourType::Nclc {
                colour_primaries: c.u16_be(f.nclc_colour_primaries)?,
                transfer_characteristics: c.u16_be(f.nclc_transfer_characteristics)?,
                matrix_coefficients: c.u16_be(f.nclc_matrix_coefficients)?,
            }
        } else if cc == FourCC::NCLX {
            let colour_primaries = c.u16_be(f.colour_primaries)?;
            let transfer_characteristics = c.u16_be(f.transfer_characteristics)?;
            let matrix_coefficients = c.u16_be(f.matrix_coefficients)?;
            let full_range_flag =
                c.msb_fields::<1, _, _, Mp4FormatError, _>(f.nclx_flags, |b| {
                    let flag = b.bit(f.full_range_flag)?;
                    let _ = b.u8_bits(f.reserved, 7)?;
                    Ok(flag)
                })?;
            ColourType::Nclx {
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range_flag,
            }
        } else if cc == FourCC::RICC {
            ColourType::RestrictedIcc(c.remaining_bytes(f.icc_profile))
        } else if cc == FourCC::PROF {
            ColourType::UnrestrictedIcc(c.remaining_bytes(f.icc_profile))
        } else {
            ColourType::Unknown {
                colour_type: cc,
                payload: c.remaining_bytes(f.unknown_payload),
            }
        };
        Ok(Self { colour_type })
    }
}

impl WireDecode for ColourInformationBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ColourInformationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match &self.colour_type {
            ColourType::Nclx {
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range_flag,
            } => {
                writer.write_slice(FourCC::NCLX.as_bytes());
                writer.write_u16_be(*colour_primaries);
                writer.write_u16_be(*transfer_characteristics);
                writer.write_u16_be(*matrix_coefficients);
                writer.write_u8(if *full_range_flag { 0x80 } else { 0x00 });
            }
            ColourType::Nclc {
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
            } => {
                writer.write_slice(FourCC::NCLC.as_bytes());
                writer.write_u16_be(*colour_primaries);
                writer.write_u16_be(*transfer_characteristics);
                writer.write_u16_be(*matrix_coefficients);
            }
            ColourType::RestrictedIcc(icc) => {
                writer.write_slice(FourCC::RICC.as_bytes());
                writer.write_slice(icc);
            }
            ColourType::UnrestrictedIcc(icc) => {
                writer.write_slice(FourCC::PROF.as_bytes());
                writer.write_slice(icc);
            }
            ColourType::Unknown {
                colour_type,
                payload,
            } => {
                writer.write_slice(colour_type.as_bytes());
                writer.write_slice(payload);
            }
        }
        Ok(())
    }
}

/// `CleanApertureBox` (`clap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "clap", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.4.2", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.6"))]
pub struct CleanApertureBox {
    /// Numerator of the rational clean aperture width in pixels.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub clean_aperture_width_n: i32,
    /// Denominator of the rational clean aperture width.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub clean_aperture_width_d: i32,
    /// Numerator of the rational clean aperture height in pixels.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub clean_aperture_height_n: i32,
    /// Denominator of the rational clean aperture height.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub clean_aperture_height_d: i32,
    /// Signed numerator of the rational horizontal offset from the image center to the clean aperture center in pixels.
    pub horiz_off_n: i32,
    /// Denominator of the rational horizontal offset.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub horiz_off_d: i32,
    /// Signed numerator of the rational vertical offset from the image center to the clean aperture center in pixels.
    pub vert_off_n: i32,
    /// Denominator of the rational vertical offset.
    #[wire(constraint = "12.1.4.1", note = "Must be strictly positive.")]
    pub vert_off_d: i32,
}

fn positive_aperture(field: FieldSpec, value: i32) -> Mp4FormatResult<i32> {
    if value <= 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::CLAP,
            field: field.descriptor().name,
            reason: format!("expected a positive rational component, got {value}"),
        });
    }
    Ok(value)
}

impl WireInspect for CleanApertureBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            clean_aperture_width_n: c.try_map_i32_be(f.clean_aperture_width_n, |v| {
                positive_aperture(f.clean_aperture_width_n, v)
            })?,
            clean_aperture_width_d: c.try_map_i32_be(f.clean_aperture_width_d, |v| {
                positive_aperture(f.clean_aperture_width_d, v)
            })?,
            clean_aperture_height_n: c.try_map_i32_be(f.clean_aperture_height_n, |v| {
                positive_aperture(f.clean_aperture_height_n, v)
            })?,
            clean_aperture_height_d: c.try_map_i32_be(f.clean_aperture_height_d, |v| {
                positive_aperture(f.clean_aperture_height_d, v)
            })?,
            horiz_off_n: c.i32_be(f.horiz_off_n)?,
            horiz_off_d: c
                .try_map_i32_be(f.horiz_off_d, |v| positive_aperture(f.horiz_off_d, v))?,
            vert_off_n: c.i32_be(f.vert_off_n)?,
            vert_off_d: c.try_map_i32_be(f.vert_off_d, |v| positive_aperture(f.vert_off_d, v))?,
        })
    }
}

impl WireDecode for CleanApertureBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for CleanApertureBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let f = &Self::F;
        for (field, value) in [
            (f.clean_aperture_width_n, self.clean_aperture_width_n),
            (f.clean_aperture_width_d, self.clean_aperture_width_d),
            (f.clean_aperture_height_n, self.clean_aperture_height_n),
            (f.clean_aperture_height_d, self.clean_aperture_height_d),
            (f.horiz_off_d, self.horiz_off_d),
            (f.vert_off_d, self.vert_off_d),
        ] {
            positive_aperture(field, value)?;
        }
        writer.write_i32_be(self.clean_aperture_width_n);
        writer.write_i32_be(self.clean_aperture_width_d);
        writer.write_i32_be(self.clean_aperture_height_n);
        writer.write_i32_be(self.clean_aperture_height_d);
        writer.write_i32_be(self.horiz_off_n);
        writer.write_i32_be(self.horiz_off_d);
        writer.write_i32_be(self.vert_off_n);
        writer.write_i32_be(self.vert_off_d);
        Ok(())
    }
}

/// CTA-861.3 / ISO BMFF `ContentLightLevelBox` (`clli`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "clli", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.6.2")]
pub struct ContentLightLevelBox {
    /// Maximum light level of any single pixel in the content, in candelas per square meter (cd/m2).
    pub max_content_light_level: u16,
    /// Maximum frame-average light level across the content, in candelas per square meter (cd/m2).
    pub max_pic_average_light_level: u16,
}

impl WireInspect for ContentLightLevelBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            max_content_light_level: c.u16_be(f.max_content_light_level)?,
            max_pic_average_light_level: c.u16_be(f.max_pic_average_light_level)?,
        })
    }
}

impl WireDecode for ContentLightLevelBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ContentLightLevelBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u16_be(self.max_content_light_level);
        writer.write_u16_be(self.max_pic_average_light_level);
        Ok(())
    }
}

/// SMPTE ST 2086 / CTA-861.3 `MasteringDisplayColourVolumeBox` (`mdcv`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mdcv", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.7.2")]
pub struct MasteringDisplayColourVolumeBox {
    /// Three CIE 1931 (x, y) mastering display primary coordinates, stored as six sequential values in units of 0.00002.
    pub display_primaries: [(u16, u16); 3],
    /// Mastering display white point CIE 1931 (x, y) coordinates, stored as two sequential values in units of 0.00002.
    pub white_point: (u16, u16),
    /// Nominal maximum display mastering luminance in units of 0.0001 cd/m2.
    pub max_display_mastering_luminance: u32,
    /// Nominal minimum display mastering luminance in units of 0.0001 cd/m2.
    pub min_display_mastering_luminance: u32,
}

impl WireInspect for MasteringDisplayColourVolumeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let display_primaries = [
            (
                c.u16_be_indexed(f.display_primaries, 0)?,
                c.u16_be_indexed(f.display_primaries, 1)?,
            ),
            (
                c.u16_be_indexed(f.display_primaries, 2)?,
                c.u16_be_indexed(f.display_primaries, 3)?,
            ),
            (
                c.u16_be_indexed(f.display_primaries, 4)?,
                c.u16_be_indexed(f.display_primaries, 5)?,
            ),
        ];
        let white_point = (
            c.u16_be_indexed(f.white_point, 0)?,
            c.u16_be_indexed(f.white_point, 1)?,
        );
        let max_display_mastering_luminance = c.u32_be(f.max_display_mastering_luminance)?;
        let min_display_mastering_luminance = c.u32_be(f.min_display_mastering_luminance)?;
        Ok(Self {
            display_primaries,
            white_point,
            max_display_mastering_luminance,
            min_display_mastering_luminance,
        })
    }
}

impl WireDecode for MasteringDisplayColourVolumeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MasteringDisplayColourVolumeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        for (x, y) in self.display_primaries {
            writer.write_u16_be(x);
            writer.write_u16_be(y);
        }
        writer.write_u16_be(self.white_point.0);
        writer.write_u16_be(self.white_point.1);
        writer.write_u32_be(self.max_display_mastering_luminance);
        writer.write_u32_be(self.min_display_mastering_luminance);
        Ok(())
    }
}

/// Apple QuickTime File Format `fiel` (Field/Detail) video sample description extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "fiel",
    reference(spec = media_standards::QUICKTIME, role = syntax)
)]
pub struct FieldHandlingBox {
    /// Number of fields per video frame (`1` for progressive scan, `2` for interlaced two-field video).
    #[wire(note = "1 for progressive scan; 2 for interlaced two-field video.")]
    pub field_count: u8,
    /// Interlaced field storage and display ordering detail (`0` when progressive; `1`, `6`, `9`, or `14` when interlaced).
    #[wire(
        note = "0 for progressive; for interlaced: 1 (top displayed first, top stored first), 6 (bottom displayed first, bottom stored first), 9 (bottom displayed first, top stored first), 14 (top displayed first, bottom stored first)."
    )]
    pub field_ordering: u8,
}

impl WireInspect for FieldHandlingBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            field_count: c.u8(f.field_count)?,
            field_ordering: c.u8(f.field_ordering)?,
        })
    }
}

impl WireDecode for FieldHandlingBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FieldHandlingBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.field_count);
        writer.write_u8(self.field_ordering);
        Ok(())
    }
}

/// Speaker position entry inside `ChannelLayoutBox` (`chnl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "chnl_position", spec = media_standards::ISO_14496_12_2026, syntax = "12.2.4.2")]
pub struct ChannelPosition {
    /// CICP speaker position code. Value 126 signals explicit azimuth and elevation coordinates that follow.
    pub speaker_position: u8,
    /// Signed horizontal speaker angle in degrees, present only when `speaker_position` is 126.
    pub azimuth: Option<i16>,
    /// Signed vertical speaker angle in degrees, present only when `speaker_position` is 126.
    pub elevation: Option<i8>,
}

impl WireInspect for ChannelPosition {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let speaker_position = c.u8(f.speaker_position)?;
        let (azimuth, elevation) = if speaker_position == 126 {
            (Some(c.i16_be(f.azimuth)?), Some(c.i8(f.elevation)?))
        } else {
            (None, None)
        };
        Ok(Self {
            speaker_position,
            azimuth,
            elevation,
        })
    }
}

/// `ChannelLayoutBox` (`chnl` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "chnl", spec = media_standards::ISO_14496_12_2026, syntax = "12.2.4.2")]
pub struct ChannelLayoutBox {
    /// Version and flags selecting the channel layout syntax.
    pub full_header: FullBoxHeader,
    /// Bitmask selecting channel layout fields when bit 0 (`0x01`) is set and object count when bit 1 (`0x02`) is set.
    pub stream_structure: u8,
    /// Channel layout code for a channel-based stream. Zero signals explicit positions, while a predefined layout uses a bitmap of omitted channels.
    pub defined_layout: Option<u8>,
    /// Explicit speaker position entries indexed from zero, present when bit 0 of `stream_structure` is set and `defined_layout` is 0.
    pub positions: Vec<ChannelPosition>,
    /// Bitmask of channels omitted from `defined_layout`, present when bit 0 of `stream_structure` is set and `defined_layout` is non-zero.
    pub omitted_channels_map: Option<u64>,
    /// Number of audio objects in the stream, present when bit 1 of `stream_structure` is set.
    pub object_count: Option<u8>,
}

impl WireInspectWith<u16> for ChannelLayoutBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, channel_count: u16) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::CHNL))?;
        let stream_structure = c.u8(f.stream_structure)?;
        let has_channels = (stream_structure & 0x01) != 0;
        let has_objects = (stream_structure & 0x02) != 0;

        let mut defined_layout = None;
        let mut positions = Vec::new();
        let mut omitted_channels_map = None;
        if has_channels {
            let layout = c.u8(f.defined_layout)?;
            defined_layout = Some(layout);
            if layout == 0 {
                // Version 0 takes this count from the enclosing audio sample entry.
                for idx in 0..u32::from(channel_count) {
                    positions.push(c.scope_indexed(
                        f.positions,
                        idx,
                        ChannelPosition::decode_wire,
                    )?);
                }
            } else {
                omitted_channels_map = Some(c.u64_be(f.omitted_channels_map)?);
            }
        }
        let object_count = if has_objects {
            Some(c.u8(f.object_count)?)
        } else {
            None
        };

        Ok(Self {
            full_header,
            stream_structure,
            defined_layout,
            positions,
            omitted_channels_map,
            object_count,
        })
    }
}

impl WireDecodeWith<u16> for ChannelLayoutBox {
    type Error = Mp4FormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        channel_count: u16,
    ) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, channel_count)
    }
}

impl ChannelLayoutBox {
    pub(crate) fn validate_channel_count(&self, channel_count: u16) -> Mp4FormatResult<()> {
        if self.defined_layout == Some(0) && self.positions.len() != usize::from(channel_count) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::CHNL,
                field: "positions",
                reason: format!(
                    "sample entry declares {channel_count} channels, got {} positions",
                    self.positions.len()
                ),
            });
        }
        Ok(())
    }
}

impl WireEncode for ChannelLayoutBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let invalid = |field| Mp4FormatError::InvalidField {
            box_type: FourCC::CHNL,
            field,
            reason: "channel layout fields do not match the signalled structure".to_owned(),
        };
        if self.defined_layout.is_some() != (self.stream_structure & 1 != 0) {
            return Err(invalid("defined_layout"));
        }
        if self.object_count.is_some() != (self.stream_structure & 2 != 0) {
            return Err(invalid("object_count"));
        }
        if self.omitted_channels_map.is_some() != self.defined_layout.is_some_and(|v| v != 0) {
            return Err(invalid("omitted_channels_map"));
        }
        if self.defined_layout != Some(0) && !self.positions.is_empty() {
            return Err(invalid("positions"));
        }
        writer.transaction(|writer| {
            self.full_header.encode_v0(writer, FourCC::CHNL)?;
            writer.write_u8(self.stream_structure);
            if let Some(layout) = self.defined_layout {
                writer.write_u8(layout);
            }
            for pos in &self.positions {
                writer.write_u8(pos.speaker_position);
                match (pos.speaker_position, pos.azimuth, pos.elevation) {
                    (126, Some(azimuth), Some(elevation)) => {
                        writer.write_i16_be(azimuth);
                        writer.write_i8(elevation);
                    }
                    (code, None, None) if code != 126 => {}
                    _ => return Err(invalid("positions")),
                }
            }
            if let Some(map) = self.omitted_channels_map {
                writer.write_u64_be(map);
            }
            if let Some(count) = self.object_count {
                writer.write_u8(count);
            }
            Ok(())
        })
    }
}

/// Grouped visual color, HDR, clean aperture, and field extensions inside visual sample entries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VisualSampleExtensions {
    pub colr: Option<ColourInformationBox>,
    pub clap: Option<CleanApertureBox>,
    pub clli: Option<ContentLightLevelBox>,
    pub mdcv: Option<MasteringDisplayColourVolumeBox>,
    pub fiel: Option<FieldHandlingBox>,
}

impl VisualSampleExtensions {
    pub fn is_empty(&self) -> bool {
        self.colr.is_none()
            && self.clap.is_none()
            && self.clli.is_none()
            && self.mdcv.is_none()
            && self.fiel.is_none()
    }

    pub fn encode_all(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        if let Some(c) = &self.colr {
            writer.write_slice(&encode_box(FourCC::COLR, c)?);
        }
        if let Some(c) = &self.clap {
            writer.write_slice(&encode_box(FourCC::CLAP, c)?);
        }
        if let Some(c) = &self.clli {
            writer.write_slice(&encode_box(FourCC::CLLI, c)?);
        }
        if let Some(m) = &self.mdcv {
            writer.write_slice(&encode_box(FourCC::MDCV, m)?);
        }
        if let Some(f) = &self.fiel {
            writer.write_slice(&encode_box(FourCC::FIEL, f)?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn clean_aperture_preserves_signed_offsets_and_validates_positive_components() {
        let raw = [1920i32, 1, 1080, 1, -3, 2, 7, 2]
            .map(i32::to_be_bytes)
            .concat();
        let report = CleanApertureBox::inspect_slice(&raw);
        let aperture = CleanApertureBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(report.parsed.unwrap(), aperture);
        assert_eq!(aperture.encode_to_bytes().unwrap().as_ref(), raw);
        for (index, path, value) in [
            (0, "clean_aperture_width_n", 1920),
            (1, "clean_aperture_width_d", 1),
            (2, "clean_aperture_height_n", 1080),
            (3, "clean_aperture_height_d", 1),
            (4, "horiz_off_n", -3),
            (5, "horiz_off_d", 2),
            (6, "vert_off_n", 7),
            (7, "vert_off_d", 2),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            let span = index * 4..(index + 1) * 4;
            assert_eq!(node.span.byte_range(), span);
            assert_eq!(node.value, SyntaxValue::Int(value));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            if matches!(index, 4 | 6) {
                continue;
            }
            for bad in [0i32, -1] {
                let mut bytes = raw.clone();
                bytes[span.clone()].copy_from_slice(&bad.to_be_bytes());
                let report = CleanApertureBox::inspect_slice(&bytes);
                for error in [
                    CleanApertureBox::decode_exact(bytes.as_slice()).unwrap_err(),
                    report.parsed.unwrap_err(),
                ] {
                    assert!(
                        matches!(error, Mp4FormatError::InvalidField { box_type: FourCC::CLAP, field, .. } if field == path)
                    );
                }
                let failed = report.tree.find_by_path(path).unwrap();
                assert_eq!(failed.status, NodeStatus::Invalid);
                assert_eq!(failed.span.byte_range(), span);
                assert_eq!(failed.value, SyntaxValue::Int(i64::from(bad)));
            }
        }
        let mut out = BytesMut::from(&b"prefix"[..]);
        let bad = CleanApertureBox {
            vert_off_d: 0,
            ..aperture
        };
        assert!(matches!(
            bad.encode(&mut ByteWriter::new(&mut out)),
            Err(Mp4FormatError::InvalidField {
                field: "vert_off_d",
                ..
            })
        ));
        assert_eq!(out.as_ref(), b"prefix");
    }

    #[test]
    fn explicit_channel_positions_use_sample_entry_count_before_object_count() {
        // Two speakers, including explicit -30 degree azimuth, followed by four objects.
        let raw = [0, 0, 0, 0, 3, 0, 1, 126, 0xff, 0xe2, 5, 4];
        let report = ChannelLayoutBox::inspect_slice_with(&raw, 2);
        let layout = ChannelLayoutBox::decode_with_exact(&raw[..], 2).unwrap();
        assert_eq!(report.parsed.unwrap(), layout);
        assert_eq!(layout.positions[1].azimuth, Some(-30));
        assert_eq!(layout.object_count, Some(4));
        assert_eq!(layout.encode_to_bytes().unwrap().as_ref(), raw);
        let pos = report.tree.find_by_path("positions[1].azimuth").unwrap();
        assert_eq!(pos.value, SyntaxValue::Int(-30));
        assert_eq!(pos.span.byte_range(), 8..10);
        assert_eq!(
            report.tree.node_at_bit(pos.span.start),
            BitHit::Node(pos.id)
        );
        let count = report.tree.find_by_path("object_count").unwrap();
        assert_eq!(count.span.byte_range(), 11..12);

        for count in [1, 3] {
            let bad = ChannelLayoutBox::inspect_slice_with(&raw, count);
            assert!(matches!(bad.parsed, Err(Mp4FormatError::Wire(_))));
            assert!(matches!(
                ChannelLayoutBox::decode_with_exact(&raw[..], count),
                Err(Mp4FormatError::Wire(_))
            ));
            assert!(matches!(
                layout.validate_channel_count(count),
                Err(Mp4FormatError::InvalidField {
                    field: "positions",
                    ..
                })
            ));
        }
        let unsupported = ChannelLayoutBox::inspect_slice_with(&[1, 0, 0, 0], 2);
        assert!(matches!(
            unsupported.parsed,
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::CHNL,
                version: 1
            })
        ));
        assert_eq!(
            unsupported
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
        let mut bad = layout;
        bad.positions[1].azimuth = None;
        let mut out = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            bad.encode(&mut ByteWriter::new(&mut out)),
            Err(Mp4FormatError::InvalidField {
                field: "positions",
                ..
            })
        ));
        assert_eq!(out.as_ref(), b"prefix");
    }
}
