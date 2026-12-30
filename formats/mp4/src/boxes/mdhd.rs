use std::{borrow::Cow, num::NonZeroU32};

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    boxes::mvhd::write_header_times, errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader,
};

/// `MediaHeaderBox` (`mdhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mdhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.4.2.2")]
#[wire_transient(
    pre_defined,
    domain = Fixed,
    doc = "2-byte pre-defined field following language, written as 0 and skipped on decode."
)]
pub struct MediaHeaderBox {
    /// FullBox header. Version 0 uses 32-bit and version 1 uses 64-bit timestamps and duration.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Media creation time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric)]
    pub creation_time: u64,
    /// Media last modification time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric)]
    pub modification_time: u64,
    /// Nonzero media clock frequency in ticks per second used by sample durations and timestamps in this track.
    #[wire(domain = Numeric, unit = "ticks/s")]
    pub timescale: NonZeroU32,
    /// Media duration in media timescale ticks (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric, unit = "ticks")]
    pub duration: u64,
    /// Unpacked ISO-639-2/T 3-letter language code (`"und"` by default).
    #[wire(domain = Text)]
    pub language: [u8; 3],
}

impl Default for MediaHeaderBox {
    fn default() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            creation_time: 0,
            modification_time: 0,
            timescale: NonZeroU32::new(90_000).expect("non-zero"),
            duration: 0,
            language: *b"und",
        }
    }
}

fn unpack_language(raw: u16) -> [u8; 3] {
    [
        (((raw >> 10) & 0x1F) as u8).saturating_add(0x60),
        (((raw >> 5) & 0x1F) as u8).saturating_add(0x60),
        ((raw & 0x1F) as u8).saturating_add(0x60),
    ]
}

fn pack_language(lang: [u8; 3]) -> u16 {
    let c0 = u16::from(lang[0].saturating_sub(0x60) & 0x1F);
    let c1 = u16::from(lang[1].saturating_sub(0x60) & 0x1F);
    let c2 = u16::from(lang[2].saturating_sub(0x60) & 0x1F);
    (c0 << 10) | (c1 << 5) | c2
}

impl WireInspect for MediaHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::MDHD)
        })?;
        let (creation_time, modification_time, timescale, duration) = if full_header.version == 0 {
            let ct = u64::from(c.u32_be(f.creation_time)?);
            let mt = u64::from(c.u32_be(f.modification_time)?);
            let ts = c.try_map_u32_be(f.timescale, |raw| {
                NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                    box_type: FourCC::MDHD,
                    field: "timescale",
                    reason: "mdhd timescale cannot be zero".to_owned(),
                })
            })?;
            let dur = u64::from(c.u32_be(f.duration)?);
            (ct, mt, ts, dur)
        } else {
            let ct = c.u64_be(f.creation_time)?;
            let mt = c.u64_be(f.modification_time)?;
            let ts = c.try_map_u32_be(f.timescale, |raw| {
                NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                    box_type: FourCC::MDHD,
                    field: "timescale",
                    reason: "mdhd timescale cannot be zero".to_owned(),
                })
            })?;
            let dur = c.u64_be(f.duration)?;
            (ct, mt, ts, dur)
        };
        let raw_lang = c.u16_be(f.language)?;
        let language = unpack_language(raw_lang);
        c.annotate_field(f.language, || {
            (
                SyntaxValue::Text(Cow::Owned(String::from_utf8_lossy(&language).into_owned())),
                None,
            )
        });
        c.advance(f.pre_defined, 2)?;

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            timescale,
            duration,
            language,
        })
    }
}

impl WireDecode for MediaHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write_header_times(
            writer,
            self.full_header,
            FourCC::MDHD,
            [self.creation_time, self.modification_time, self.duration],
            |w| w.write_u32_be(self.timescale.get()),
        )?;
        writer.write_u16_be(pack_language(self.language));
        writer.write_u16_be(0);
        Ok(())
    }
}
