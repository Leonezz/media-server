use std::borrow::Cow;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// ISO/IEC 14496-12 §8.4.3 track handler classification (`hdlr.handler_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum HandlerType {
    Video,
    /// An auxiliary picture track is not independently presented (§12.1.1).
    AuxiliaryVideo,
    Audio,
    Hint,
    Meta,
    #[inspect(none)]
    Other(FourCC),
}

impl From<FourCC> for HandlerType {
    #[inline]
    fn from(code: FourCC) -> Self {
        if code == FourCC::VIDE {
            Self::Video
        } else if code == FourCC::AUXV {
            Self::AuxiliaryVideo
        } else if code == FourCC::SOUN {
            Self::Audio
        } else if code == FourCC::HINT {
            Self::Hint
        } else if code == FourCC::META {
            Self::Meta
        } else {
            Self::Other(code)
        }
    }
}

impl From<HandlerType> for FourCC {
    #[inline]
    fn from(value: HandlerType) -> Self {
        match value {
            HandlerType::Video => FourCC::VIDE,
            HandlerType::AuxiliaryVideo => FourCC::AUXV,
            HandlerType::Audio => FourCC::SOUN,
            HandlerType::Hint => FourCC::HINT,
            HandlerType::Meta => FourCC::META,
            HandlerType::Other(code) => code,
        }
    }
}

/// `HandlerBox` (`hdlr` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hdlr", spec = media_standards::ISO_14496_12_2026, syntax = "8.4.3.2")]
#[wire_transient(
    pre_defined,
    doc = "4-byte pre-defined field, written as 0 and skipped on decode."
)]
#[wire_transient(
    reserved,
    doc = "12-byte reserved zero padding following handler_type."
)]
pub struct HandlerBox {
    /// Version and flags preceding the handler type and its display name.
    pub full_header: FullBoxHeader,
    /// Four-character media or metadata handler type code (such as 'vide', 'soun', 'hint', or 'meta').
    #[wire(fourcc)]
    pub handler_type: HandlerType,
    /// Human-readable handler name spanning remaining bytes (UTF-8 NUL-terminated in ISO BMFF, or legacy length-prefixed Pascal string).
    pub name: String,
}

impl HandlerBox {
    pub fn video(name: impl Into<String>) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            handler_type: HandlerType::Video,
            name: name.into(),
        }
    }

    pub fn audio(name: impl Into<String>) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            handler_type: HandlerType::Audio,
            name: name.into(),
        }
    }
}

impl WireInspect for HandlerBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::HDLR))?;
        c.advance(f.pre_defined, 4)?;
        let handler_type = c.try_map_u32_be(f.handler_type, |raw| {
            Ok::<_, Mp4FormatError>(HandlerType::from(FourCC::from_be_u32(raw)))
        })?;
        c.advance(f.reserved, 12)?;

        let raw_name = c.remaining_bytes(f.name);
        // ISOBMFF uses NUL-terminated UTF-8; legacy QuickTime uses length-prefixed Pascal string.
        let name_bytes = if raw_name.last() == Some(&0) {
            let end = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            &raw_name[..end]
        } else if !raw_name.is_empty() && usize::from(raw_name[0]) + 1 == raw_name.len() {
            &raw_name[1..]
        } else {
            &raw_name[..]
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        c.annotate_field(f.name, || {
            (SyntaxValue::Text(Cow::Owned(name.clone())), None)
        });

        Ok(Self {
            full_header,
            handler_type,
            name,
        })
    }
}

impl WireDecode for HandlerBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HandlerBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.name.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::HDLR,
                field: "name",
                reason: "handler name must not contain embedded NUL".to_owned(),
            });
        }
        self.full_header.encode_v0(writer, FourCC::HDLR)?;
        writer.write_u32_be(0);
        let code: FourCC = self.handler_type.into();
        writer.write_slice(code.as_bytes());
        writer.write_slice(&[0u8; 12]);
        writer.write_slice(self.name.as_bytes());
        writer.write_u8(0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::NodeStatus;

    use super::*;

    #[test]
    fn handler_is_version_zero_and_preserves_quicktime_pascal_names() {
        let mut h = HandlerBox::video("name");
        h.full_header.version = 1;
        let raw = [1, 0, 0, 0];
        let report = HandlerBox::inspect_slice(&raw);
        for error in [
            report.parsed.unwrap_err(),
            HandlerBox::decode_exact(raw.as_slice()).unwrap_err(),
            h.encode_to_bytes().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::HDLR,
                    version: 1
                }
            ));
        }
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
        assert!(matches!(
            HandlerBox::video("a\0b").encode_to_bytes(),
            Err(Mp4FormatError::InvalidField { field: "name", .. })
        ));
        let raw = b"\0\0\0\0mhlrvideappl\0\0\0\0\0\0\0\0\x04name";
        let report = HandlerBox::inspect_slice(raw);
        let parsed = HandlerBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(parsed.name, "name");
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(
            report.tree.find_by_path("name").unwrap().span.byte_range(),
            24..29
        );
    }
}
