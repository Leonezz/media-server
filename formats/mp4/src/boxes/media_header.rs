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

/// `VideoMediaHeaderBox` (`vmhd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vmhd", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.2")]
pub struct VideoMediaHeaderBox {
    /// FullBox header (version 0, flags conventionally set to 1).
    pub full_header: FullBoxHeader,
    /// Composition transfer mode for this video track (0 indicates direct copy).
    pub graphics_mode: u16,
    /// Three 16-bit RGB color values (indexed 0..3 as red, green, blue) used by graphics_mode.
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
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::VMHD,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)?;
        writer.write_u16_be(self.graphics_mode);
        for c in self.opcolor {
            writer.write_u16_be(c);
        }
        Ok(())
    }
}

/// `SoundMediaHeaderBox` (`smhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "smhd", spec = media_standards::ISO_14496_12_2022, syntax = "12.2.2")]
#[wire_transient(reserved, doc = "2-byte reserved zero padding following balance.")]
pub struct SoundMediaHeaderBox {
    /// Version and flags for the sound media header containing the stereo balance. YAMS accepts version 0.
    pub full_header: FullBoxHeader,
    /// Stereo balance as a signed 8.8 fixed-point value (-1.0 full left, 0.0 center, +1.0 full right).
    pub balance: i16,
}

impl WireInspect for SoundMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SMHD,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)?;
        writer.write_i16_be(self.balance);
        writer.write_u16_be(0);
        Ok(())
    }
}

/// `NullMediaHeaderBox` (`nmhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "nmhd", spec = media_standards::ISO_14496_12_2022, syntax = "8.4.5.2")]
pub struct NullMediaHeaderBox {
    /// FullBox header (must be version 0) for tracks without a specialized media header.
    pub full_header: FullBoxHeader,
}

impl WireInspect for NullMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::NMHD,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)
    }
}

/// `SubtitleMediaHeaderBox` (`sthd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sthd", spec = media_standards::ISO_14496_12_2022, syntax = "12.6.2")]
pub struct SubtitleMediaHeaderBox {
    /// FullBox header (must be version 0) for subtitle tracks.
    pub full_header: FullBoxHeader,
}

impl WireInspect for SubtitleMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::STHD,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)
    }
}

/// `HintMediaHeaderBox` (`hmhd` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hmhd", spec = media_standards::ISO_14496_12_2022, syntax = "12.4.3")]
#[wire_transient(reserved, doc = "4-byte reserved zero padding following avg_bitrate.")]
pub struct HintMediaHeaderBox {
    /// Version and flags for the hint track's packet size and bitrate statistics. YAMS accepts version 0.
    pub full_header: FullBoxHeader,
    /// Largest protocol data unit (PDU) size in bytes across this hint track.
    pub max_pdu_size: u16,
    /// Average protocol data unit (PDU) size in bytes across the presentation.
    pub avg_pdu_size: u16,
    /// Maximum bitrate in bits per second over any one-second window.
    pub max_bitrate: u32,
    /// Average bitrate in bits per second across the entire presentation.
    pub avg_bitrate: u32,
}

impl WireInspect for HintMediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::HMHD,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)?;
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
