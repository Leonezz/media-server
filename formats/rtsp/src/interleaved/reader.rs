use tokio_util::bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecode, WireFrame, WireInspect};

use crate::errors::RtspMessageError;

use super::{DOLLAR_SIGN, RtspInterleavedPacket};

impl WireInspect for RtspInterleavedPacket {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let _sign = c.try_map_u8(f.dollar_sign, |sign| {
            if sign != DOLLAR_SIGN {
                return Err(RtspMessageError::InvalidInterleavedSign(sign));
            }
            Ok(sign)
        })?;
        let channel_id = c.u8(f.channel_id)?;
        let data_length = c.u16_be(f.length)? as usize;
        let payload = c.bytes(f.payload, data_length)?;
        Ok(Self {
            channel_id,
            payload,
        })
    }
}

impl WireDecode for RtspInterleavedPacket {
    type Error = RtspMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for RtspInterleavedPacket {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        if buf[0] != DOLLAR_SIGN {
            return Err(RtspMessageError::InvalidInterleavedSign(buf[0]));
        }
        if buf.len() < 4 {
            return Ok(None);
        }
        let data_length = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        Ok(Some(4 + data_length))
    }
}
