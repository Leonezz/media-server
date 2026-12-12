use super::{ChunkMessageResult, RtmpChunkMessageBody, Writer, csid};
use crate::{
    chunk::errors::ChunkMessageError,
    protocol_control::{
        AbortMessage, Acknowledgement, ProtocolControlMessage, ProtocolControlMessageType,
        SetChunkSize, SetPeerBandWidthLimitType, SetPeerBandwidth, WindowAckSize,
        consts::PROTOCOL_CONTROL_MESSAGE_STREAM_ID,
    },
    user_control::{
        UserControlEvent,
        consts::{USER_CONTROL_MESSAGE_STREAM_ID, USER_CONTROL_MESSAGE_TYPE},
    },
};

impl Writer {
    pub fn write_set_chunk_size(&mut self, chunk_size: u32) -> ChunkMessageResult<()> {
        let chunk_size =
            (chunk_size & 0x7FFF_FFFF).min(crate::protocol_control::consts::MAX_CHUNK_SIZE);
        if chunk_size == 0 {
            return Err(ChunkMessageError::InvalidMessage(
                "invalid zero chunk size".into(),
            ));
        }
        self.write_protocol_control(ProtocolControlMessage::SetChunkSize(SetChunkSize {
            chunk_size,
        }))?;
        self.chunk_size = chunk_size as usize;
        Ok(())
    }

    pub fn write_abort_message(&mut self, chunk_stream_id: u32) -> ChunkMessageResult<()> {
        self.write_protocol_control(ProtocolControlMessage::Abort(AbortMessage {
            chunk_stream_id,
        }))
    }

    pub fn write_acknowledgement_message(
        &mut self,
        sequence_number: u32,
    ) -> ChunkMessageResult<()> {
        self.write_protocol_control(ProtocolControlMessage::Ack(Acknowledgement {
            sequence_number,
        }))
    }

    pub fn write_window_ack_size_message(
        &mut self,
        window_ack_size: u32,
    ) -> ChunkMessageResult<()> {
        self.write_protocol_control(ProtocolControlMessage::WindowAckSize(WindowAckSize {
            size: window_ack_size,
        }))
    }

    pub fn write_set_peer_bandwidth(
        &mut self,
        ack_window_size: u32,
        limit_type: SetPeerBandWidthLimitType,
    ) -> ChunkMessageResult<()> {
        self.write_protocol_control(ProtocolControlMessage::SetPeerBandwidth(SetPeerBandwidth {
            size: ack_window_size,
            limit_type,
        }))
    }

    pub fn write_stream_begin(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::StreamBegin { stream_id })
    }

    pub fn write_stream_eof(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::StreamEOF { stream_id })
    }

    pub fn write_stream_dry(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::StreamDry { stream_id })
    }

    pub fn write_set_buffer_length(
        &mut self,
        stream_id: u32,
        buffer_length: u32,
    ) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::SetBufferLength {
            stream_id,
            buffer_length,
        })
    }

    pub fn write_stream_ids_recorded(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::StreamIdsRecorded { stream_id })
    }

    pub fn write_ping_request(&mut self, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::PingRequest { timestamp })
    }

    pub fn write_ping_response(&mut self, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_user_control(UserControlEvent::PingResponse { timestamp })
    }

    fn write_protocol_control(
        &mut self,
        message: ProtocolControlMessage,
    ) -> ChunkMessageResult<()> {
        let kind = match &message {
            ProtocolControlMessage::SetChunkSize(_) => ProtocolControlMessageType::SetChunkSize,
            ProtocolControlMessage::Abort(_) => ProtocolControlMessageType::Abort,
            ProtocolControlMessage::Ack(_) => ProtocolControlMessageType::Acknowledgement,
            ProtocolControlMessage::WindowAckSize(_) => ProtocolControlMessageType::WindowAckSize,
            ProtocolControlMessage::SetPeerBandwidth(_) => {
                ProtocolControlMessageType::SetPeerBandwidth
            }
        };
        self.write_message(
            csid::PROTOCOL_CONTROL,
            PROTOCOL_CONTROL_MESSAGE_STREAM_ID.into(),
            0,
            kind.into(),
            RtmpChunkMessageBody::ProtocolControl(message),
            amf_formats::Version::Amf0,
        )
    }

    fn write_user_control(&mut self, event: UserControlEvent) -> ChunkMessageResult<()> {
        self.write_message(
            csid::USER_CONTROL,
            USER_CONTROL_MESSAGE_STREAM_ID.into(),
            0,
            USER_CONTROL_MESSAGE_TYPE,
            RtmpChunkMessageBody::UserControl(event),
            amf_formats::Version::Amf0,
        )
    }
}
