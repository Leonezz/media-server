use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecode, WireDecodeWith, WireFrame,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    FrameHeader, Picture, ProResError,
    error::{bounded, invalid},
};

const PREFIX: usize = 8;
const IDENTIFIER: [u8; 4] = *b"icpf";
const MAX_FRAME: usize = 256 * 1024 * 1024;

/// The enclosing format decides whether the length and identifier are
/// present. A body is always bounded by the enclosing sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Frame,
    Body,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::SMPTE_RDD_36_2015, syntax = "5.1", semantics = "6.1")]
#[wire(name = "prores_frame")]
#[wire_transient(
    frame_identifier,
    domain = Fixed,
    hex,
    doc = "Four-character signature icpf identifying a ProRes frame."
)]
#[wire_scope(
    body,
    doc = "Frame header and coded pictures with any trailing stuffing, excluding the length and signature."
)]
#[wire_scope(
    picture,
    syntax = "5.2",
    doc = "One progressive picture or one of two coded fields in field order."
)]
#[wire_transient(
    stuffing,
    domain = Reserved,
    syntax = "5.1.2",
    semantics = "6.1.2",
    doc = "Zero-valued bytes filling the declared frame extent after its pictures."
)]
pub struct ProResFrame {
    /// Physical record length, including the prefix only when present.
    #[wire(domain = Numeric)]
    pub frame_size: u32,
    /// Frame-level coding parameters common to the pictures of this frame.
    #[wire(syntax = "5.1.1", semantics = "6.1.1", domain = Structure)]
    pub header: FrameHeader,
    #[wire(skip)]
    pub pictures: Vec<Picture>,
}

impl ProResFrame {
    /// Prefix for a bounded body when a consumer requires a complete frame.
    /// This describes the envelope only. It never changes the stored body.
    pub fn prefix_for_body(len: usize) -> Result<[u8; PREFIX], ProResError> {
        bounded("frame body bytes", len, MAX_FRAME - PREFIX)?;
        let size = Self::checked_size((len + PREFIX) as u32)?;
        let mut prefix = [0; PREFIX];
        prefix[..4].copy_from_slice(&size.to_be_bytes());
        prefix[4..].copy_from_slice(&IDENTIFIER);
        Ok(prefix)
    }

    fn checked_size(n: u32) -> Result<u32, ProResError> {
        bounded("frame bytes", n as usize, MAX_FRAME)?;
        if n < 28 {
            return Err(invalid("frame_size", n));
        }
        Ok(n)
    }

    fn prefix(c: &mut impl ByteCursor) -> Result<u32, ProResError> {
        let f = Self::F;
        let size = c.try_map_u32_be(f.frame_size, Self::checked_size)?;
        c.try_map_u32_be(f.frame_identifier, |v| {
            if v != u32::from_be_bytes(IDENTIFIER) {
                return Err(invalid("frame_identifier", v));
            }
            Ok(v)
        })?;
        Ok(size)
    }
}

impl WireFrame for ProResFrame {
    fn peek_frame_len(bytes: &[u8]) -> Result<Option<usize>, ProResError> {
        if bytes.len() < PREFIX {
            return Ok(None);
        }
        Self::prefix(&mut ByteReader::from_slice(bytes)).map(|n| Some(n as usize))
    }
}

impl WireDecode for ProResFrame {
    type Error = ProResError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(r)
    }
}

impl WireInspect for ProResFrame {
    type Error = ProResError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, Framing::Frame)
    }
}

impl WireDecodeWith<Framing> for ProResFrame {
    type Error = ProResError;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        framing: Framing,
    ) -> Result<Self, ProResError> {
        Self::decode_wire_with(r, framing)
    }
}

impl WireInspectWith<Framing> for ProResFrame {
    type Error = ProResError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, framing: Framing) -> Result<Self, ProResError> {
        Self::read_with(c, framing, |_| Ok(()))
    }
}

impl ProResFrame {
    fn extent(c: &mut impl ByteCursor, framing: Framing) -> Result<(u32, usize), ProResError> {
        match framing {
            Framing::Frame => Ok((Self::prefix(c)?, PREFIX)),
            Framing::Body => {
                bounded("frame body bytes", c.remaining(), MAX_FRAME - PREFIX)?;
                Ok((c.remaining() as u32, 0))
            }
        }
    }

    /// Resolve the colour and picture layout of a bounded record without
    /// allocating slice tables. This does not validate compressed pictures.
    pub fn header_from_record(raw: &[u8], framing: Framing) -> Result<FrameHeader, ProResError> {
        let mut reader = ByteReader::from_slice(raw);
        let (frame_size, prefix) = Self::extent(&mut reader, framing)?;
        let size = frame_size as usize;
        if raw.len() < size {
            return Err(WireCodecError::eof_bytes(size, raw.len()).into());
        }
        if raw.len() > size {
            return Err(WireCodecError::TrailingBytes(raw.len() - size).into());
        }
        FrameHeader::read(&mut reader, size - prefix)
    }

    /// Allow reconstruction to bound decoded area before reading the
    /// slice tables. Pure syntax inspection does not allocate these planes.
    pub(super) fn read_with(
        c: &mut impl ByteCursor,
        framing: Framing,
        check: impl FnOnce(&FrameHeader) -> Result<(), ProResError>,
    ) -> Result<Self, ProResError> {
        let f = Self::F;
        let (frame_size, prefix) = Self::extent(c, framing)?;
        let body_len = frame_size as usize - prefix;
        // Keep a short prefix inspectable without ever borrowing a byte
        // from a following frame. Every declared extent must be consumed.
        c.sub_bytes(f.body, body_len.min(c.remaining()), |body| {
            let header = body.scope(f.header, |c| {
                let h = FrameHeader::read(c, body_len)?;
                check(&h)?;
                Ok::<_, ProResError>(h)
            })?;
            let mut offset = prefix + usize::from(header.frame_header_size);
            let mut pictures = Vec::with_capacity(header.order.pictures());
            for index in 0..header.order.pictures() {
                let picture = body.scope_indexed(f.picture, index as u32, |c| {
                    Picture::read(c, &header, index, offset, frame_size as usize - offset)
                })?;
                offset += picture.picture_size as usize;
                pictures.push(picture);
            }
            if offset < frame_size as usize {
                body.try_map_bytes(f.stuffing, frame_size as usize - offset, |bytes| {
                    if let Some(v) = bytes.iter().copied().find(|&v| v != 0) {
                        return Err(invalid("stuffing", v));
                    }
                    Ok(())
                })?;
            }
            Ok(Self {
                frame_size,
                header,
                pictures,
            })
        })
    }
}
