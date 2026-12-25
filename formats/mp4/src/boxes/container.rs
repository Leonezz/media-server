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
#[wire(name = "free_space", spec = media_standards::ISO_14496_12_2022, syntax = "8.1.2")]
pub struct FreeSpaceBox {
    #[wire(skip)]
    pub box_type: FourCC,
    /// Arbitrary ignored padding bytes spanning the remainder of the free or skip box.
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
#[wire(name = "mdat", spec = media_standards::ISO_14496_12_2022, syntax = "8.1.1")]
pub struct MediaDataBox {
    /// Opaque media sample bytes spanning the remainder of the box, addressed by chunk and run offsets.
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
#[wire(name = "pdin_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.1.3")]
pub struct ProgressiveDownloadInfoEntry {
    /// Download rate in bytes per second to which initial_delay applies.
    pub rate: u32,
    /// Suggested playback startup delay in milliseconds when downloading at rate.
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
#[wire(name = "pdin", spec = media_standards::ISO_14496_12_2022, syntax = "8.1.3")]
pub struct ProgressiveDownloadInfoBox {
    /// Version and flags before the download rate and initial delay pairs. The version is 0.
    pub full_header: FullBoxHeader,
    /// Sequential 8-byte (rate, initial_delay) entries (indexed from 0) spanning the remainder of the box.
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
#[wire(name = "udta", spec = media_standards::ISO_14496_12_2022, syntax = "8.10.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the user data container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within udta.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within udta."
)]
#[wire_transient(terminator, direct_only, spec = media_standards::QTFF, doc = "Optional four-byte zero marking the end of the QuickTime user data atom list.")]
pub struct UserDataBox {
    /// A QuickTime list can include one final 32-bit zero size.
    #[wire(skip)]
    pub terminated: bool,
    /// Raw payload bytes of each child box preserved in encounter order.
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

/// ISO `meta` FullBox or QuickTime metadata atom.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec = media_standards::QTFF, role = syntax))]
#[wire(name = "meta", spec = media_standards::ISO_14496_12_2022, syntax = "8.11.1")]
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
    pub full_header: Option<FullBoxHeader>,
    /// First 'hdlr' child box declaring the metadata format handler.
    pub hdlr: Option<HandlerBox>,
    /// Raw payload bytes of all remaining child boxes in encounter order.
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
            full_header.encode_v0(writer, FourCC::META)?;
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
