use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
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

/// `ColourInformationBox` (`colr`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "colr", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.5")]
#[wire_transient(
    colour_type,
    reference(spec = media_standards::QTFF, role = syntax),
    doc = "Four-character colour type selecting a coded description (`nclx` or QuickTime `nclc`) or an ICC profile (`rICC` or `prof`)."
)]
#[wire_transient(
    colour_primaries,
    reference(spec = media_standards::QTFF, role = syntax),
    doc = "Chromaticity coordinates code for `nclx` or `nclc` colour information."
)]
#[wire_transient(
    transfer_characteristics,
    reference(spec = media_standards::QTFF, role = syntax),
    doc = "Opto-electronic transfer function code for `nclx` or `nclc` colour information."
)]
#[wire_transient(
    matrix_coefficients,
    reference(spec = media_standards::QTFF, role = syntax),
    doc = "Matrix coefficients code used to derive luma and chroma signals for `nclx` or `nclc` colour information."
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
        let colour_type = if matches!(cc, FourCC::NCLX | FourCC::NCLC) {
            let colour_primaries = c.u16_be(f.colour_primaries)?;
            let transfer_characteristics = c.u16_be(f.transfer_characteristics)?;
            let matrix_coefficients = c.u16_be(f.matrix_coefficients)?;
            if cc == FourCC::NCLC {
                return Ok(Self {
                    colour_type: ColourType::Nclc {
                        colour_primaries,
                        transfer_characteristics,
                        matrix_coefficients,
                    },
                });
            }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "clap", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.4")]
pub struct CleanApertureBox {
    /// Numerator of the rational clean aperture width in pixels.
    pub clean_aperture_width_n: u32,
    /// Denominator of the rational clean aperture width.
    pub clean_aperture_width_d: u32,
    /// Numerator of the rational clean aperture height in pixels.
    pub clean_aperture_height_n: u32,
    /// Denominator of the rational clean aperture height.
    pub clean_aperture_height_d: u32,
    /// Signed numerator of the rational horizontal offset from the image center to the clean aperture center in pixels.
    pub horiz_off_n: i32,
    /// Denominator of the rational horizontal offset.
    pub horiz_off_d: u32,
    /// Signed numerator of the rational vertical offset from the image center to the clean aperture center in pixels.
    pub vert_off_n: i32,
    /// Denominator of the rational vertical offset.
    pub vert_off_d: u32,
}

impl WireInspect for CleanApertureBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            clean_aperture_width_n: c.u32_be(f.clean_aperture_width_n)?,
            clean_aperture_width_d: c.u32_be(f.clean_aperture_width_d)?,
            clean_aperture_height_n: c.u32_be(f.clean_aperture_height_n)?,
            clean_aperture_height_d: c.u32_be(f.clean_aperture_height_d)?,
            horiz_off_n: c.i32_be(f.horiz_off_n)?,
            horiz_off_d: c.u32_be(f.horiz_off_d)?,
            vert_off_n: c.i32_be(f.vert_off_n)?,
            vert_off_d: c.u32_be(f.vert_off_d)?,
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
        writer.write_u32_be(self.clean_aperture_width_n);
        writer.write_u32_be(self.clean_aperture_width_d);
        writer.write_u32_be(self.clean_aperture_height_n);
        writer.write_u32_be(self.clean_aperture_height_d);
        writer.write_i32_be(self.horiz_off_n);
        writer.write_u32_be(self.horiz_off_d);
        writer.write_i32_be(self.vert_off_n);
        writer.write_u32_be(self.vert_off_d);
        Ok(())
    }
}

/// CTA-861.3 / ISO BMFF `ContentLightLevelBox` (`clli`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "clli", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.6")]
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
#[wire(name = "mdcv", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.7")]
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
#[wire(name = "chnl_position", spec = media_standards::ISO_14496_12_2022, syntax = "12.2.4")]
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
#[wire(name = "chnl", spec = media_standards::ISO_14496_12_2022, syntax = "12.2.4")]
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

impl WireInspect for ChannelLayoutBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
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
                let tail = usize::from(has_objects);
                let mut idx = 0u32;
                while c.remaining() > tail {
                    positions.push(c.scope_indexed(
                        f.positions,
                        idx,
                        ChannelPosition::decode_wire,
                    )?);
                    idx = idx.saturating_add(1);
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

impl WireDecode for ChannelLayoutBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ChannelLayoutBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::CHNL)?;
        writer.write_u8(self.stream_structure);
        if (self.stream_structure & 0x01) != 0 {
            let layout = self.defined_layout.unwrap_or(0);
            writer.write_u8(layout);
            if layout == 0 {
                for pos in &self.positions {
                    writer.write_u8(pos.speaker_position);
                    if pos.speaker_position == 126 {
                        writer.write_i16_be(pos.azimuth.unwrap_or(0));
                        writer.write_i8(pos.elevation.unwrap_or(0));
                    }
                }
            } else {
                writer.write_u64_be(self.omitted_channels_map.unwrap_or(0));
            }
        }
        if (self.stream_structure & 0x02) != 0 {
            writer.write_u8(self.object_count.unwrap_or(0));
        }
        Ok(())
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
