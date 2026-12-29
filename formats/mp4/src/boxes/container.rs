use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    boxes::HandlerBox,
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{
        FullBoxHeader, RawBox, decode_atom_list, decode_child_boxes, encode_box, finish_exact_sub,
    },
};

/// `FreeSpaceBox` (`free` / `skip`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "free_space", spec = media_standards::ISO_14496_12_2026, syntax = "8.1.2.2")]
pub struct FreeSpaceBox {
    #[wire(skip)]
    pub box_type: FourCC,
    /// Arbitrary ignored padding bytes spanning the remainder of the free or skip box.
    #[wire(domain = Reserved)]
    pub data: Bytes,
}

impl FreeSpaceBox {
    pub fn free(data: Bytes) -> Self {
        Self {
            box_type: FourCC::FREE,
            data,
        }
    }

    pub fn skip(data: Bytes) -> Self {
        Self {
            box_type: FourCC::SKIP,
            data,
        }
    }
}

impl WireInspect for FreeSpaceBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let data = c.remaining_bytes(f.data);
        Ok(Self {
            box_type: FourCC::FREE,
            data,
        })
    }
}

impl WireDecode for FreeSpaceBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FreeSpaceBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.data);
        Ok(())
    }
}

/// `MediaDataBox` (`mdat`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mdat", spec = media_standards::ISO_14496_12_2026, syntax = "8.1.1.2")]
pub struct MediaDataBox {
    /// Opaque media sample bytes spanning the remainder of the box, addressed by chunk and run offsets.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}

impl WireInspect for MediaDataBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let data = c.remaining_bytes(f.data);
        Ok(Self { data })
    }
}

impl WireDecode for MediaDataBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MediaDataBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.data);
        Ok(())
    }
}

/// Entry inside `ProgressiveDownloadInfoBox` (`pdin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pdin_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.1.3.2")]
pub struct ProgressiveDownloadInfoEntry {
    /// Download rate in bytes per second to which initial_delay applies.
    #[wire(domain = Numeric)]
    pub rate: u32,
    /// Suggested playback startup delay in milliseconds when downloading at rate.
    #[wire(domain = Numeric)]
    pub initial_delay: u32,
}

impl WireInspect for ProgressiveDownloadInfoEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            rate: c.u32_be(f.rate)?,
            initial_delay: c.u32_be(f.initial_delay)?,
        })
    }
}

/// `ProgressiveDownloadInfoBox` (`pdin` FullBox payload).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pdin", spec = media_standards::ISO_14496_12_2026, syntax = "8.1.3.2")]
pub struct ProgressiveDownloadInfoBox {
    /// Version and flags before the download rate and initial delay pairs. The version is 0.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Sequential 8-byte (rate, initial_delay) entries (indexed from 0) spanning the remainder of the box.
    #[wire(domain = Structure)]
    pub entries: Vec<ProgressiveDownloadInfoEntry>,
}

impl WireInspect for ProgressiveDownloadInfoBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::PDIN))?;
        if !c.remaining().is_multiple_of(8) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::PDIN,
                field: "entries",
                reason: "trailing non-8-byte-aligned progressive download entries".to_owned(),
            });
        }
        let mut entries = Vec::with_capacity(c.remaining() / 8);
        let mut idx = 0u32;
        while c.has_remaining() {
            entries.push(c.scope_indexed(
                f.entries,
                idx,
                ProgressiveDownloadInfoEntry::decode_wire,
            )?);
            idx = idx.saturating_add(1);
        }
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for ProgressiveDownloadInfoBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ProgressiveDownloadInfoBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::PDIN)?;
        for e in &self.entries {
            writer.write_u32_be(e.rate);
            writer.write_u32_be(e.initial_delay);
        }
        Ok(())
    }
}

/// `UserDataBox` (`udta`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "udta", spec = media_standards::ISO_14496_12_2026, syntax = "8.10.1.2")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the user data container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within udta.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within udta."
)]
#[wire_transient(terminator, domain = Fixed, direct_only, spec = media_standards::QTFF, doc = "Optional four-byte zero marking the end of the QuickTime user data atom list.")]
pub struct UserDataBox {
    /// A QuickTime list can include one final 32-bit zero size.
    #[wire(skip)]
    pub terminated: bool,
    /// Raw payload bytes of each child box preserved in encounter order.
    #[wire(domain = Opaque)]
    pub children: Vec<RawBox>,
}

impl WireInspect for UserDataBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut children = Vec::new();
        let terminated = decode_atom_list(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            Some((FourCC::UDTA, f.terminator)),
            |hdr, sub| {
                let payload = sub.remaining_bytes(f.children);
                children.push(RawBox {
                    header: hdr,
                    payload,
                });
                Ok(())
            },
        )?;
        Ok(Self {
            children,
            terminated,
        })
    }
}

impl WireDecode for UserDataBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for UserDataBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            for raw in &self.children {
                writer.write_slice(&raw.encode_to_bytes()?);
            }
            if self.terminated {
                writer.write_u32_be(0);
            }
            Ok(())
        })
    }
}

/// ISO `meta` FullBox or QuickTime metadata atom.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec = media_standards::QTFF, role = syntax))]
#[wire(name = "meta", spec = media_standards::ISO_14496_12_2026, syntax = "8.11.1.2", constraint = "8.11.1.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the metadata container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within meta.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within meta."
)]
pub struct MetaBox {
    /// ISO version and flags, absent when a QuickTime handler starts at the first payload byte.
    #[wire(domain = Structure)]
    pub full_header: Option<FullBoxHeader>,
    /// QuickTime starts with the handler. ISO permits omission for primary items or entity groups.
    #[wire(domain = Structure)]
    pub hdlr: Option<HandlerBox>,
    /// Raw payload bytes of all remaining child boxes in encounter order.
    #[wire(domain = Opaque)]
    pub children: Vec<RawBox>,
}

impl Default for MetaBox {
    fn default() -> Self {
        Self {
            full_header: Some(FullBoxHeader::default()),
            hdlr: None,
            children: Vec::new(),
        }
    }
}

impl MetaBox {
    fn validate_handler(&self) -> Result<(), Mp4FormatError> {
        if self.hdlr.is_some() {
            return Ok(());
        }
        if self.full_header.is_some() {
            let mut can_omit = false;
            for child in &self.children {
                match child.header.box_type.as_bytes() {
                    b"pitm" | b"grpl" => can_omit = true,
                    // A caller can supply the handler as a raw child when encoding.
                    b"hdlr" => return HandlerBox::decode_exact(child.payload.clone()).map(drop),
                    _ => {}
                }
            }
            if can_omit {
                return Ok(());
            }
        }
        Err(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::META,
            child: FourCC::HDLR,
        })
    }
}

impl WireInspect for MetaBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut start = [0; 8];
        let full_header =
            if c.peek_up_to(&mut start) == start.len() && start[4..] == *FourCC::HDLR.as_bytes() {
                None
            } else {
                Some(c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::META))?)
            };
        let mut hdlr = None;
        let mut children = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if hdr.box_type == FourCC::HDLR && hdlr.is_none() {
                let parsed = sub.scope(f.hdlr, HandlerBox::decode_wire)?;
                finish_exact_sub(sub)?;
                hdlr = Some(parsed);
            } else {
                let payload = sub.remaining_bytes(f.children);
                children.push(RawBox {
                    header: hdr,
                    payload,
                });
            }
            Ok(())
        })?;
        let meta = Self {
            full_header,
            hdlr,
            children,
        };
        meta.validate_handler()?;
        Ok(meta)
    }
}

impl WireDecode for MetaBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MetaBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            if let Some(full_header) = self.full_header {
                full_header.encode_v0(writer, FourCC::META)?;
            }
            self.validate_handler()?;
            if let Some(hdlr) = &self.hdlr {
                writer.write_slice(&encode_box(FourCC::HDLR, hdlr)?);
            }
            for raw in &self.children {
                writer.write_slice(&raw.encode_to_bytes()?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use wire_codec::NodeStatus;

    use super::*;
    use crate::{boxes::SchemeInformationBox, mp4_box::Mp4Box};

    #[test]
    fn raw_child_containers_roll_back_when_a_late_uuid_is_reserved() {
        let raw = b"\0\0\0\x08free\0\0\0\x18uuidabcd\0\x11\0\x10\x80\0\0\xaa\0\x38\x9b\x70";
        let tenc = b"\0\0\0\x20tenc\0\0\0\0\0\0\x01\x08abcdefghijklmnop";
        let scheme = [tenc.as_slice(), raw.as_slice()].concat();
        let mut udta = UserDataBox::decode_exact(raw.as_slice()).unwrap();
        let mut schi = SchemeInformationBox::decode_exact(scheme.as_slice()).unwrap();
        assert_eq!(UserDataBox::inspect_slice(raw).parsed.unwrap(), udta);
        assert_eq!(
            SchemeInformationBox::inspect_slice(&scheme).parsed.unwrap(),
            schi
        );
        assert_eq!(udta.encode_to_bytes().unwrap().as_ref(), raw);
        assert_eq!(schi.encode_to_bytes().unwrap().as_ref(), scheme);
        for child in [&mut udta.children[1], &mut schi.children[1]] {
            child.header.user_type.as_mut().unwrap()[15] = 0x71;
        }
        let outer = Mp4Box::Udta(udta.clone());
        for value in [
            &udta as &dyn WireEncode<Error = Mp4FormatError>,
            &schi,
            &outer,
        ] {
            let mut output = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                value.encode(&mut ByteWriter::new(&mut output)),
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::UUID,
                    field: "user_type",
                    ..
                })
            ));
            assert_eq!(output.as_ref(), b"prefix");
        }
    }

    #[test]
    fn meta_requires_a_handler_unless_a_primary_item_or_groups_list_is_present() {
        for raw in [b"\0\0\0\0".as_slice(), b"\0\0\0\0\0\0\0\x10freepitmgrpl"] {
            let report = MetaBox::inspect_slice(raw);
            let meta = MetaBox {
                children: crate::header::parse_child_boxes(Bytes::copy_from_slice(&raw[4..]))
                    .unwrap(),
                ..MetaBox::default()
            };
            let mut output = BytesMut::from(&b"prefix"[..]);
            for error in [
                MetaBox::decode_exact(raw).unwrap_err(),
                report.parsed.unwrap_err(),
                meta.encode(&mut ByteWriter::new(&mut output)).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    Mp4FormatError::MissingRequiredBox {
                        parent: FourCC::META,
                        child: FourCC::HDLR,
                    }
                ));
            }
            assert_eq!(report.tree.nodes[0].status, NodeStatus::Invalid);
            assert_eq!(output.as_ref(), b"prefix");
        }
        for raw in [
            b"\0\0\0\0\0\0\0\x0epitm\0\0\0\0\0\x01".as_slice(),
            b"\0\0\0\0\0\0\0\x08free\0\0\0\x24grpl\0\0\0\x1caltr\
              \0\0\0\0\0\0\0\x03\0\0\0\x02\0\0\0\x01\0\0\0\x02",
        ] {
            let meta = MetaBox::decode_exact(raw).unwrap();
            assert_eq!(MetaBox::inspect_slice(raw).parsed.unwrap(), meta);
            assert!(meta.hdlr.is_none());
            assert_eq!(meta.encode_to_bytes().unwrap().as_ref(), raw);

            // A QuickTime metadata atom has no version word. Its first child
            // must identify the handler even when an ISO item or group exists.
            let quicktime = MetaBox {
                full_header: None,
                ..meta
            };
            let mut output = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                quicktime.encode(&mut ByteWriter::new(&mut output)),
                Err(Mp4FormatError::MissingRequiredBox {
                    parent: FourCC::META,
                    child: FourCC::HDLR,
                })
            ));
            assert_eq!(output.as_ref(), b"prefix");
        }
    }

    #[test]
    fn meta_checks_a_handler_supplied_as_a_raw_child() {
        let handler = HandlerBox::video("name");
        let raw = encode_box(FourCC::HDLR, &handler).unwrap();
        let mut meta = MetaBox {
            children: crate::header::parse_child_boxes(raw).unwrap(),
            ..MetaBox::default()
        };
        let encoded = meta.encode_to_bytes().unwrap();
        assert_eq!(MetaBox::decode_exact(encoded).unwrap().hdlr, Some(handler));
        meta.children[0].payload = Bytes::from_static(&[1, 0, 0, 0]);
        assert!(matches!(
            meta.encode_to_bytes(),
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::HDLR,
                version: 1
            })
        ));
    }

    #[test]
    fn meta_rolls_back_the_full_header_on_invalid_handler_name() {
        let meta = MetaBox {
            hdlr: Some(HandlerBox::video("a\0b")),
            ..MetaBox::default()
        };
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            meta.encode(&mut ByteWriter::new(&mut output)),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::HDLR,
                field: "name",
                ..
            })
        ));
        assert_eq!(output.as_ref(), b"prefix");
    }
}
