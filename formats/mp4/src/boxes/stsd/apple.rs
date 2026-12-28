//! Apple Lossless carries a bounded decoder cookie and may separately
//! declare a Core Audio channel layout. A sibling `chan` is outside the
//! decoder record, even when its bytes happen to look like a cookie suffix.
use std::{borrow::Cow, fmt};

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

/// Inner `alac` FullBox. The codec owns the syntax inside the cookie.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="alac", reference(spec=media_standards::ALAC_COOKIE,role=syntax), note="MP4/M4A File",doc="Apple Lossless specific information.")]
pub struct AlacSpecificBox {
    /// Version zero with all flags cleared.
    full_header: FullBoxHeader,
    /// Original, contiguous Apple Lossless magic cookie.
    codec_config: Bytes,
}

impl fmt::Debug for AlacSpecificBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlacSpecificBox")
            .field("cookie_bytes", &self.codec_config.len())
            .finish()
    }
}

impl AlacSpecificBox {
    pub fn try_new(cookie: Bytes) -> Mp4FormatResult<Self> {
        if cookie.is_empty() {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::ALAC,
                field: "codec_config",
                reason: "missing Apple Lossless magic cookie".into(),
            });
        }
        Ok(Self {
            full_header: FullBoxHeader::default(),
            codec_config: cookie,
        })
    }

    pub fn cookie(&self) -> &Bytes {
        &self.codec_config
    }
}

impl WireInspect for AlacSpecificBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        c.scope(Self::F.full_header, |c| {
            FullBoxHeader::decode_v0_zero_flags(c, FourCC::ALAC)
        })?;
        let cookie = c.bytes(Self::F.codec_config, c.remaining())?;
        Self::try_new(cookie).map_err(|e| c.field_error(Self::F.codec_config, e))
    }
}

impl WireDecode for AlacSpecificBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(c)
    }
}

impl WireEncode for AlacSpecificBox {
    type Error = Mp4FormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        w.transaction(|w| {
            self.full_header.encode_v0(w, FourCC::ALAC)?;
            w.write_slice(&self.codec_config);
            Ok(())
        })
    }
}

/// A Core Audio AudioChannelLayoutTag. Preserve all other registered and
/// future tags verbatim. The low word of a predefined tag is its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickTimeLayoutTag(pub u32);

impl QuickTimeLayoutTag {
    pub const DESCRIPTIONS: Self = Self(0);
    pub const BITMAP: Self = Self(1 << 16);
    // The original ALAC cookie specification uses 113 for a different
    // channel order. These values apply only to the Core Audio atom.
    pub const MPEG_3_0_A: Self = Self((113 << 16) | 3);
    pub const MPEG_3_0_B: Self = Self((114 << 16) | 3);
}

impl InspectLabel for QuickTimeLayoutTag {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed(match *self {
            Self::DESCRIPTIONS => "Use channel descriptions",
            Self::BITMAP => "Use channel bitmap",
            Self::MPEG_3_0_A => "MPEG 3.0 A (L R C)",
            Self::MPEG_3_0_B => "MPEG 3.0 B (C L R)",
            _ => return None,
        }))
    }
}

/// One AudioChannelDescription from the Core Audio layout. Coordinates
/// retain the exact IEEE-754 binary32 representation, including signed zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::QTFF, note="Audio channel layout atom")]
pub struct QuickTimeChannelDescription {
    /// Core Audio channel label.
    pub label: u32,
    /// Coordinate system and units.
    #[wire(hex)]
    pub flags: u32,
    /// Left/right position or azimuth.
    pub x_bits: u32,
    /// Back/front position or elevation.
    pub y_bits: u32,
    /// Down/up position or distance.
    pub z_bits: u32,
}

impl QuickTimeChannelDescription {
    const LEN: usize = 20;

    fn read(c: &mut impl ByteCursor) -> Mp4FormatResult<Self> {
        let f = Self::F;
        Ok(Self {
            label: c.u32_be(f.label)?,
            flags: c.u32_be(f.flags)?,
            x_bits: c.u32_be(f.x_bits)?,
            y_bits: c.u32_be(f.y_bits)?,
            z_bits: c.u32_be(f.z_bits)?,
        })
    }
}

/// QuickTime `chan`. ISO `chnl` and an optional layout inside the ALAC
/// cookie are distinct records with their own byte ranges.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="chan",spec=media_standards::QTFF, note="Audio channel layout atom")]
#[wire_transient(description_count, doc = "Number of explicit channel descriptions.")]
pub struct QuickTimeChannelLayout {
    /// Version zero and reserved flags.
    full_header: FullBoxHeader,
    /// Core Audio channel layout tag.
    #[wire(hex)]
    pub tag: QuickTimeLayoutTag,
    /// Speaker bitmap used by UseChannelBitmap.
    #[wire(hex)]
    pub bitmap: u32,
    /// Explicit channel positions in transmitted order.
    descriptions: Vec<QuickTimeChannelDescription>,
}

impl QuickTimeChannelLayout {
    /// A sound description can address at most a u16 channel count.
    const MAX_DESCRIPTIONS: usize = u16::MAX as usize;

    pub fn descriptions(&self) -> &[QuickTimeChannelDescription] {
        &self.descriptions
    }

    pub fn channel_count(&self) -> u16 {
        match self.tag {
            QuickTimeLayoutTag::DESCRIPTIONS => self.descriptions.len() as u16,
            QuickTimeLayoutTag::BITMAP => self.bitmap.count_ones() as u16,
            QuickTimeLayoutTag(raw) => raw as u16,
        }
    }
}

impl WireInspect for QuickTimeChannelLayout {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_zero_flags(c, FourCC::CHAN)
        })?;
        let tag = c.try_map_u32_be(f.tag, |raw| {
            Ok::<_, Mp4FormatError>(QuickTimeLayoutTag(raw))
        })?;
        let bitmap = c.u32_be(f.bitmap)?;
        let count = c.try_map_u32_be(f.description_count, |n| {
            if n as usize > Self::MAX_DESCRIPTIONS {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::CHAN,
                    field: "description_count",
                    reason: "channel count exceeds sound description limit".into(),
                });
            }
            Ok::<_, Mp4FormatError>(n)
        })?;
        let required = count as usize * QuickTimeChannelDescription::LEN;
        if required > c.remaining() {
            return Err(c.field_error(
                f.description_count,
                Mp4FormatError::BoxTruncated {
                    box_type: FourCC::CHAN,
                    expected: required as u64,
                    actual: c.remaining() as u64,
                },
            ));
        }
        let mut descriptions = Vec::with_capacity(count as usize);
        for i in 0..count {
            descriptions.push(c.scope_indexed(
                f.descriptions,
                i,
                QuickTimeChannelDescription::read,
            )?);
        }
        Ok(Self {
            full_header,
            tag,
            bitmap,
            descriptions,
        })
    }
}

impl WireDecode for QuickTimeChannelLayout {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(c)
    }
}

impl WireEncode for QuickTimeChannelLayout {
    type Error = Mp4FormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        w.transaction(|w| {
            self.full_header.encode_v0(w, FourCC::CHAN)?;
            w.write_u32_be(self.tag.0);
            w.write_u32_be(self.bitmap);
            w.write_u32_be(self.descriptions.len() as u32);
            for desc in &self.descriptions {
                w.write_u32_be(desc.label);
                w.write_u32_be(desc.flags);
                w.write_u32_be(desc.x_bits);
                w.write_u32_be(desc.y_bits);
                w.write_u32_be(desc.z_bits);
            }
            Ok(())
        })
    }
}

pub(super) fn duplicate_layout() -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::ALAC,
        field: "chan",
        reason: "duplicate Core Audio layout".into(),
    }
}
