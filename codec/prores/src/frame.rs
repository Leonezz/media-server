use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireFrame, WireInspect, WireSchema,
};

use crate::{
    FrameHeader, Picture, ProResError,
    error::{bounded, invalid},
};

const PREFIX: usize = 8;
const MAX_FRAME: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "prores_frame")]
#[wire_transient(frame_identifier, hex)]
#[wire_scope(body)]
#[wire_scope(picture)]
#[wire_transient(stuffing)]
pub struct ProResFrame {
    pub frame_size: u32,
    pub header: FrameHeader,
    #[wire(skip)]
    pub pictures: Vec<Picture>,
}

impl ProResFrame {
    fn prefix(c: &mut impl ByteCursor) -> Result<u32, ProResError> {
        let f = Self::F;
        let size = c.try_map_u32_be(f.frame_size, |n| {
            bounded("frame bytes", n as usize, MAX_FRAME)?;
            if n < 28 {
                return Err(invalid("frame_size", n));
            }
            Ok(n)
        })?;
        c.try_map_u32_be(f.frame_identifier, |v| {
            if v != u32::from_be_bytes(*b"icpf") {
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
        Self::read_with(c, |_| Ok(()))
    }
}

impl ProResFrame {
    /// Allow reconstruction to bound decoded area before reading the
    /// slice tables. Pure syntax inspection does not allocate these planes.
    pub(super) fn read_with(
        c: &mut impl ByteCursor,
        check: impl FnOnce(&FrameHeader) -> Result<(), ProResError>,
    ) -> Result<Self, ProResError> {
        let f = Self::F;
        let frame_size = Self::prefix(c)?;
        let body_len = frame_size as usize - PREFIX;
        // Keep a short prefix inspectable without ever borrowing a byte
        // from a following frame. Every declared extent must be consumed.
        c.sub_bytes(f.body, body_len.min(c.remaining()), |body| {
            let header = body.scope(f.header, |c| {
                let h = FrameHeader::read(c, body_len)?;
                check(&h)?;
                Ok::<_, ProResError>(h)
            })?;
            let mut offset = PREFIX + usize::from(header.frame_header_size);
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
