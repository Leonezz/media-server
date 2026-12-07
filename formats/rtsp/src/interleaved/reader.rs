use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireFrame};

use crate::errors::RtspMessageError;

use super::{DOLLAR_SIGN, RtspInterleavedPacket};

impl WireDecode for RtspInterleavedPacket {
    type Error = RtspMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let sign = reader.read_u8()?;
        if sign != DOLLAR_SIGN {
            return Err(RtspMessageError::InvalidInterleavedSign(sign));
        }
        let channel_id = reader.read_u8()?;
        let data_length = reader.read_u16_be()? as usize;
        let payload = reader.read_bytes(data_length)?;
        Ok(Self {
            channel_id,
            payload,
        })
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
