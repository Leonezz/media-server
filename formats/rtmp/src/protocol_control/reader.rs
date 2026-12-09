use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::chunk::errors::ChunkMessageError;

use super::{
    AbortMessage, Acknowledgement, ProtocolControlMessage, ProtocolControlMessageType,
    SetChunkSize, SetPeerBandwidth, WindowAckSize, consts::MAX_CHUNK_SIZE,
};

#[derive(WireSchema)]
#[wire(name = "rtmp_protocol_control_message")]
#[wire_scope(body)]
struct ProtocolControlMessageSchema;

impl WireInspectWith<ProtocolControlMessageType> for ProtocolControlMessage {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &ProtocolControlMessageSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: ProtocolControlMessageType,
    ) -> Result<Self, Self::Error> {
        let f = &ProtocolControlMessageSchema::F;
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

#[derive(WireSchema)]
#[wire(name = "rtmp_set_chunk_size")]
#[wire_transient(chunk_size)]
struct SetChunkSizeSchema;

impl WireInspect for SetChunkSize {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &SetChunkSizeSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let chunk_size = cursor.u32_be(SetChunkSizeSchema::F.chunk_size)?;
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

#[derive(WireSchema)]
#[wire(name = "rtmp_abort_message")]
#[wire_transient(chunk_stream_id)]
struct AbortMessageSchema;

impl WireInspect for AbortMessage {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &AbortMessageSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(AbortMessage {
            chunk_stream_id: cursor.u32_be(AbortMessageSchema::F.chunk_stream_id)?,
        })
    }
}

impl WireDecode for AbortMessage {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[derive(WireSchema)]
#[wire(name = "rtmp_acknowledgement")]
#[wire_transient(sequence_number)]
struct AcknowledgementSchema;

impl WireInspect for Acknowledgement {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &AcknowledgementSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(Acknowledgement {
            sequence_number: cursor.u32_be(AcknowledgementSchema::F.sequence_number)?,
        })
    }
}

impl WireDecode for Acknowledgement {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[derive(WireSchema)]
#[wire(name = "rtmp_window_ack_size")]
#[wire_transient(size)]
struct WindowAckSizeSchema;

impl WireInspect for WindowAckSize {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &WindowAckSizeSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(WindowAckSize {
            size: cursor.u32_be(WindowAckSizeSchema::F.size)?,
        })
    }
}

impl WireDecode for WindowAckSize {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[derive(WireSchema)]
#[wire(name = "rtmp_set_peer_bandwidth")]
#[wire_transient(size)]
#[wire_transient(limit_type)]
struct SetPeerBandwidthSchema;

impl WireInspect for SetPeerBandwidth {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &SetPeerBandwidthSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SetPeerBandwidthSchema::F;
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
