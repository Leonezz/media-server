use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

use crate::chunk::errors::ChunkMessageError;

use super::{
    AbortMessage, Acknowledgement, ProtocolControlMessage, ProtocolControlMessageType,
    SetChunkSize, SetPeerBandwidth, WindowAckSize, consts::MAX_CHUNK_SIZE,
};

impl WireDecodeWith<ProtocolControlMessageType> for ProtocolControlMessage {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: ProtocolControlMessageType,
    ) -> Result<Self, Self::Error> {
        match header {
            ProtocolControlMessageType::SetChunkSize => Ok(ProtocolControlMessage::SetChunkSize(
                SetChunkSize::decode(reader)?,
            )),
            ProtocolControlMessageType::Abort => {
                Ok(ProtocolControlMessage::Abort(AbortMessage::decode(reader)?))
            }
            ProtocolControlMessageType::Acknowledgement => Ok(ProtocolControlMessage::Ack(
                Acknowledgement::decode(reader)?,
            )),
            ProtocolControlMessageType::WindowAckSize => Ok(ProtocolControlMessage::WindowAckSize(
                WindowAckSize::decode(reader)?,
            )),
            ProtocolControlMessageType::SetPeerBandwidth => Ok(
                ProtocolControlMessage::SetPeerBandwidth(SetPeerBandwidth::decode(reader)?),
            ),
        }
    }
}

impl WireDecode for SetChunkSize {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let chunk_size = reader.read_u32_be()?;
        if (chunk_size as i32) < 0 {
            return Err(ChunkMessageError::InvalidMessage(format!(
                "invalid set chunk size message, the first bit of chunk size is not zero, chunk size bits: {:#b}",
                chunk_size
            )));
        }
        if chunk_size < 1 {
            return Err(ChunkMessageError::InvalidMessage(
                "invalid set chunk size message, the chunk size is 0".to_owned(),
            ));
        }

        Ok(SetChunkSize {
            chunk_size: chunk_size.min(MAX_CHUNK_SIZE),
        })
    }
}

impl WireDecode for AbortMessage {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Ok(AbortMessage {
            chunk_stream_id: reader.read_u32_be()?,
        })
    }
}

impl WireDecode for Acknowledgement {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Ok(Acknowledgement {
            sequence_number: reader.read_u32_be()?,
        })
    }
}

impl WireDecode for WindowAckSize {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Ok(WindowAckSize {
            size: reader.read_u32_be()?,
        })
    }
}

impl WireDecode for SetPeerBandwidth {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let size = reader.read_u32_be()?;
        let limit_type = reader.read_u8()?;

        Ok(SetPeerBandwidth {
            size,
            limit_type: limit_type.try_into()?,
        })
    }
}
