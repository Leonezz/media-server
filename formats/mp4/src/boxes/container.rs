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

/// ISO/IEC 14496-12 §8.1.2 `FreeSpaceBox` (`free` / `skip`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "free_space")]
pub struct FreeSpaceBox {
    #[wire(skip)]
    pub box_type: FourCC,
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

/// ISO/IEC 14496-12 §8.1.1 `MediaDataBox` (`mdat`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mdat")]
pub struct MediaDataBox {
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
#[wire(name = "pdin_entry")]
pub struct ProgressiveDownloadInfoEntry {
    pub rate: u32,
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

/// ISO/IEC 14496-12 §8.1.3 `ProgressiveDownloadInfoBox` (`pdin` FullBox payload).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pdin")]
pub struct ProgressiveDownloadInfoBox {
    pub full_header: FullBoxHeader,
    pub entries: Vec<ProgressiveDownloadInfoEntry>,
}

impl WireInspect for ProgressiveDownloadInfoBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::PDIN,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)?;
        for e in &self.entries {
            writer.write_u32_be(e.rate);
            writer.write_u32_be(e.initial_delay);
        }
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.10.1 `UserDataBox` (`udta`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "udta")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(terminator)]
pub struct UserDataBox {
    /// A QuickTime list can include one final 32-bit zero size.
    #[wire(skip)]
    pub terminated: bool,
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
        for raw in &self.children {
            writer.write_slice(&raw.encode_to_bytes()?);
        }
        if self.terminated {
            writer.write_u32_be(0);
        }
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.11.1 `MetaBox` or QuickTime metadata atom.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "meta")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
pub struct MetaBox {
    /// Absent when a QuickTime handler starts at the first payload byte.
    pub full_header: Option<FullBoxHeader>,
    pub hdlr: Option<HandlerBox>,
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
                let header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
                if header.version != 0 {
                    return Err(Mp4FormatError::UnsupportedVersion {
                        box_type: FourCC::META,
                        version: header.version,
                    });
                }
                Some(header)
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
        Ok(Self {
            full_header,
            hdlr,
            children,
        })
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
        if let Some(full_header) = self.full_header {
            full_header.encode(writer)?;
        } else if self.hdlr.is_none() {
            return Err(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::META,
                child: FourCC::HDLR,
            });
        }
        if let Some(hdlr) = &self.hdlr {
            writer.write_slice(&encode_box(FourCC::HDLR, hdlr)?);
        }
        for raw in &self.children {
            writer.write_slice(&raw.encode_to_bytes()?);
        }
        Ok(())
    }
}
