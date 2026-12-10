use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
};

use crate::chunk::errors::ChunkMessageError;

use super::{
    AbortMessage, Acknowledgement, ProtocolControlMessage, ProtocolControlMessageType,
    SetChunkSize, SetPeerBandwidth, WindowAckSize, consts::MAX_CHUNK_SIZE,
};

impl WireInspectWith<ProtocolControlMessageType> for ProtocolControlMessage {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: ProtocolControlMessageType,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        match header {
            ProtocolControlMessageType::SetChunkSize => Ok(ProtocolControlMessage::SetChunkSize(
                cursor.scope(f.body, SetChunkSize::decode_wire)?,
            )),
            ProtocolControlMessageType::Abort => Ok(ProtocolControlMessage::Abort(
                cursor.scope(f.body, AbortMessage::decode_wire)?,
            )),
            ProtocolControlMessageType::Acknowledgement => Ok(ProtocolControlMessage::Ack(
                cursor.scope(f.body, Acknowledgement::decode_wire)?,
            )),
            ProtocolControlMessageType::WindowAckSize => Ok(ProtocolControlMessage::WindowAckSize(
                cursor.scope(f.body, WindowAckSize::decode_wire)?,
            )),
            ProtocolControlMessageType::SetPeerBandwidth => {
                Ok(ProtocolControlMessage::SetPeerBandwidth(
                    cursor.scope(f.body, SetPeerBandwidth::decode_wire)?,
                ))
            }
        }
    }
}

impl WireDecodeWith<ProtocolControlMessageType> for ProtocolControlMessage {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: ProtocolControlMessageType,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspect for SetChunkSize {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let chunk_size = cursor.u32_be(Self::F.chunk_size)?;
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

impl WireDecode for SetChunkSize {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for AbortMessage {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(AbortMessage {
            chunk_stream_id: cursor.u32_be(Self::F.chunk_stream_id)?,
        })
    }
}

impl WireDecode for AbortMessage {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for Acknowledgement {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(Acknowledgement {
            sequence_number: cursor.u32_be(Self::F.sequence_number)?,
        })
    }
}

impl WireDecode for Acknowledgement {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for WindowAckSize {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(WindowAckSize {
            size: cursor.u32_be(Self::F.size)?,
        })
    }
}

impl WireDecode for WindowAckSize {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for SetPeerBandwidth {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let size = cursor.u32_be(f.size)?;
        let limit_type = cursor.u8(f.limit_type)?;

        Ok(SetPeerBandwidth {
            size,
            limit_type: limit_type.try_into()?,
        })
    }
}

impl WireDecode for SetPeerBandwidth {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
