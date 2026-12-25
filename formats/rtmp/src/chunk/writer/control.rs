use super::{ChunkMessage, ChunkMessageResult, RtmpChunkMessageBody, Writer, csid};
use crate::{
    chunk::errors::ChunkMessageError,
    protocol_control::{
        AbortMessage, Acknowledgement, ChunkSize, ProtocolControlMessage,
        ProtocolControlMessageType, SetChunkSize, SetPeerBandWidthLimitType, SetPeerBandwidth,
        WindowAckSize, consts::PROTOCOL_CONTROL_MESSAGE_STREAM_ID,
    },
    user_control::{
        UserControlEvent,
        consts::{USER_CONTROL_MESSAGE_STREAM_ID, USER_CONTROL_MESSAGE_TYPE},
    },
};

// The receiver dispatches by header type. A mismatch can change the chunk
// size on just one side and corrupt subsequent messages.
pub(super) fn validate_protocol_control(message: &ChunkMessage) -> ChunkMessageResult<()> {
    let header_type = message.header.message_type_id;
    let body_control_type = match &message.chunk_message_body {
        RtmpChunkMessageBody::ProtocolControl(control) => Some(u8::from(control.message_type())),
        _ => None,
    };
    match body_control_type {
        Some(expected) if header_type == expected => {
            // RTMP §5.4 routes all protocol control messages on the control
            // stream, including those sent through the generic writer.
            let csid = message.header.basic_header.chunk_stream_id();
            let message_stream_id = message.header.message_stream_id;
            if csid != u32::from(csid::PROTOCOL_CONTROL)
                || message_stream_id != u32::from(PROTOCOL_CONTROL_MESSAGE_STREAM_ID)
            {
                return Err(ChunkMessageError::InvalidControlRoute {
                    csid,
                    message_stream_id,
                });
            }
            Ok(())
        }
        None if ProtocolControlMessageType::try_from(header_type).is_err() => Ok(()),
        _ => Err(ChunkMessageError::ProtocolControlTypeMismatch {
            header_type,
            body_control_type,
        }),
    }
}

impl Writer {
    pub fn write_set_chunk_size(&mut self, chunk_size: ChunkSize) -> ChunkMessageResult<()> {
        self.write_protocol_control(ProtocolControlMessage::SetChunkSize(SetChunkSize {
            chunk_size,
        }))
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
        self.write_message(
            csid::PROTOCOL_CONTROL,
            PROTOCOL_CONTROL_MESSAGE_STREAM_ID.into(),
            0,
            message.message_type().into(),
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
