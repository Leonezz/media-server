use std::borrow::Cow;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

// The QuickTime almo extension uses the same graphicsMode constants.
// Its presence does not make every track transfer mode an alpha mode.
wire_codec::value_table! {
    pub(crate) GraphicsMode, "mp4.quicktime.graphics_mode", media_standards::QTFF, None,
    [
        (Exact(0), Assigned, "Copy", "Replace the destination with the source."),
        (Exact(0x20), Assigned, "Blend", "Blend the images using the RGB weights in opcolor."),
        (Exact(0x24), Assigned, "Transparent", "Keep the destination wherever the source equals opcolor."),
        (Exact(0x40), Assigned, "DitherCopy", "Copy with dithering when needed."),
        (Exact(0x100), Assigned, "StraightAlpha", "Source colours are independent of alpha."),
        (Exact(0x101), Assigned, "PreWhiteAlpha", "Source colours are premultiplied against white."),
        (Exact(0x102), Assigned, "PreBlackAlpha", "Source colours are premultiplied against black."),
        (Exact(0x103), Assigned, "Composition", "Composite an offscreen track by dithered copy."),
        (Exact(0x104), Assigned, "StraightAlphaBlend", "Combine straight alpha with the per-channel opcolor weights."),
        (Exact(0x105), Assigned, "PreMulColorAlpha", "The premultiplication colour is supplied separately."),
        (Exact(0x110), Assigned, "PerComponentAlpha", "Each colour component has its own alpha."),
    ]
}

/// `VideoMediaHeaderBox` (`vmhd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vmhd", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.2.2")]
pub struct VideoMediaHeaderBox {
    /// FullBox header with version 0 and flags set to 1.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Composition transfer mode for this video track (0 indicates direct copy).
    #[wire(values = GraphicsMode, reference(spec = media_standards::QT_CONSTANTS, role = informative))]
    pub graphics_mode: u16,
    /// Three 16-bit RGB color values (indexed 0..3 as red, green, blue) used by graphics_mode.
    #[wire(domain = Numeric)]
    pub opcolor: [u16; 3],
}

impl Default for VideoMediaHeaderBox {
    fn default() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 1),
            graphics_mode: 0,
            opcolor: [0; 3],
        }
    }
}

impl WireInspect for VideoMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::VMHD))?;
        let graphics_mode = c.u16_be(f.graphics_mode)?;
        let r = c.u16_be_indexed(f.opcolor, 0)?;
        let g = c.u16_be_indexed(f.opcolor, 1)?;
        let b = c.u16_be_indexed(f.opcolor, 2)?;
        Ok(Self {
            full_header,
            graphics_mode,
            opcolor: [r, g, b],
        })
    }
}

impl WireDecode for VideoMediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for VideoMediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::VMHD)?;
        writer.write_u16_be(self.graphics_mode);
        for c in self.opcolor {
            writer.write_u16_be(c);
        }
        Ok(())
    }
}

/// `SoundMediaHeaderBox` (`smhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "smhd", spec = media_standards::ISO_14496_12_2026, syntax = "12.2.2.2")]
#[wire_transient(reserved, domain = Reserved, doc = "2-byte reserved zero padding following balance.")]
pub struct SoundMediaHeaderBox {
    /// Version and flags for the sound media header containing the stereo balance. The version is 0.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Stereo balance as a signed 8.8 fixed-point value (-1.0 full left, 0.0 center, +1.0 full right).
    #[wire(domain = Numeric)]
    pub balance: i16,
}

impl WireInspect for SoundMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::SMHD))?;
        let balance = c.i16_be(f.balance)?;
        c.advance(f.reserved, 2)?;
        Ok(Self {
            full_header,
            balance,
        })
    }
}

impl WireDecode for SoundMediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SoundMediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::SMHD)?;
        writer.write_i16_be(self.balance);
        writer.write_u16_be(0);
        Ok(())
    }
}

/// `NullMediaHeaderBox` (`nmhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "nmhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.4.5.2.2")]
pub struct NullMediaHeaderBox {
    /// FullBox header (must be version 0) for tracks without a specialized media header.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
}

impl WireInspect for NullMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::NMHD))?;
        Ok(Self { full_header })
    }
}

impl WireDecode for NullMediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for NullMediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::NMHD)
    }
}

/// `SubtitleMediaHeaderBox` (`sthd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sthd", spec = media_standards::ISO_14496_12_2026, syntax = "12.6.2.2")]
pub struct SubtitleMediaHeaderBox {
    /// FullBox header (must be version 0) for subtitle tracks.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
}

impl WireInspect for SubtitleMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STHD))?;
        Ok(Self { full_header })
    }
}

impl WireDecode for SubtitleMediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SubtitleMediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::STHD)
    }
}

/// `HintMediaHeaderBox` (`hmhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hmhd", spec = media_standards::ISO_14496_12_2026, syntax = "12.4.3.1.2")]
#[wire_transient(reserved, domain = Reserved, doc = "4-byte reserved zero padding following avg_bitrate.")]
pub struct HintMediaHeaderBox {
    /// Version and flags for the hint track's packet size and bitrate statistics. The version is 0.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Largest protocol data unit (PDU) size in bytes across this hint track.
    #[wire(domain = Numeric)]
    pub max_pdu_size: u16,
    /// Average protocol data unit (PDU) size in bytes across the presentation.
    #[wire(domain = Numeric)]
    pub avg_pdu_size: u16,
    /// Maximum bitrate in bits per second over any one-second window.
    #[wire(domain = Numeric)]
    pub max_bitrate: u32,
    /// Average bitrate in bits per second across the entire presentation.
    #[wire(domain = Numeric)]
    pub avg_bitrate: u32,
}

impl WireInspect for HintMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::HMHD))?;
        let max_pdu_size = c.u16_be(f.max_pdu_size)?;
        let avg_pdu_size = c.u16_be(f.avg_pdu_size)?;
        let max_bitrate = c.u32_be(f.max_bitrate)?;
        let avg_bitrate = c.u32_be(f.avg_bitrate)?;
        c.advance(f.reserved, 4)?;
        Ok(Self {
            full_header,
            max_pdu_size,
            avg_pdu_size,
            max_bitrate,
            avg_bitrate,
        })
    }
}

impl WireDecode for HintMediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HintMediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::HMHD)?;
        writer.write_u16_be(self.max_pdu_size);
        writer.write_u16_be(self.avg_pdu_size);
        writer.write_u32_be(self.max_bitrate);
        writer.write_u32_be(self.avg_bitrate);
        writer.write_u32_be(0);
        Ok(())
    }
}

/// Specific media header inside `MediaInformationBox` (`minf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaHeaderVariant {
    Video(VideoMediaHeaderBox),
    Sound(SoundMediaHeaderBox),
    Null(NullMediaHeaderBox),
    Subtitle(SubtitleMediaHeaderBox),
    Hint(HintMediaHeaderBox),
}

impl MediaHeaderVariant {
    pub const fn box_type(&self) -> FourCC {
        match self {
            Self::Video(_) => FourCC::VMHD,
            Self::Sound(_) => FourCC::SMHD,
            Self::Null(_) => FourCC::NMHD,
            Self::Subtitle(_) => FourCC::STHD,
            Self::Hint(_) => FourCC::HMHD,
        }
    }

    pub fn encode_box_bytes(&self) -> crate::errors::Mp4FormatResult<Bytes> {
        match self {
            Self::Video(v) => encode_box(FourCC::VMHD, v),
            Self::Sound(s) => encode_box(FourCC::SMHD, s),
            Self::Null(n) => encode_box(FourCC::NMHD, n),
            Self::Subtitle(s) => encode_box(FourCC::STHD, s),
            Self::Hint(h) => encode_box(FourCC::HMHD, h),
        }
    }
}

impl InspectLabel for MediaHeaderVariant {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(self.box_type().to_string()))
    }
}
