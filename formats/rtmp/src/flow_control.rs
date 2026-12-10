//! Symmetric RTMP Chunk Stream & Window Acknowledgement flow-control state shared between
//! `servers/rtmp` and `clients/rtmp`.

use std::cmp::min;

use crate::{
    chunk::{self, errors::ChunkMessageResult},
    protocol_control::{
        AbortMessage, Acknowledgement, ProtocolControlMessage, SetChunkSize,
        SetPeerBandWidthLimitType, SetPeerBandwidth, WindowAckSize,
    },
};

#[derive(Debug, Clone)]
pub struct RtmpFlowControl {
    pub in_chunk_size: u32,
    pub out_chunk_size: u32,
    pub peer_window_ack_size: Option<u32>,
    pub last_acked_total_rx: u64,
    pub peer_bandwidth: Option<SetPeerBandwidth>,
    pub peer_acked_sequence: Option<u32>,
}

impl RtmpFlowControl {
    pub fn new(out_chunk_size: u32) -> Self {
        Self {
            in_chunk_size: 128,
            out_chunk_size: out_chunk_size.max(1),
            peer_window_ack_size: None,
            last_acked_total_rx: 0,
            peer_bandwidth: None,
            peer_acked_sequence: None,
        }
    }

    pub fn handle_protocol_control(
        &mut self,
        msg: ProtocolControlMessage,
        reader: &mut chunk::reader::Reader,
        writer: &mut chunk::writer::Writer,
    ) -> ChunkMessageResult<()> {
        match msg {
            ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }) => {
                let effective = (chunk_size & 0x7FFF_FFFF).max(1);
                self.in_chunk_size = effective;
                let _ = reader.set_chunk_size(effective as usize);
            }
            ProtocolControlMessage::Abort(AbortMessage { chunk_stream_id }) => {
                reader.abort_chunk_message(chunk_stream_id);
            }
            ProtocolControlMessage::Ack(Acknowledgement { sequence_number }) => {
                self.peer_acked_sequence = Some(sequence_number);
            }
            ProtocolControlMessage::WindowAckSize(WindowAckSize { size }) => {
                self.peer_window_ack_size = Some(size);
            }
            ProtocolControlMessage::SetPeerBandwidth(request) => {
                let mut reply_window_ack = None;
                match &mut self.peer_bandwidth {
                    None => {
                        reply_window_ack = Some(request.size);
                        self.peer_bandwidth = Some(request);
                    }
                    Some(limit) => match request.limit_type {
                        SetPeerBandWidthLimitType::Hard => {
                            if limit.size != request.size {
                                reply_window_ack = Some(request.size);
                            }
                            *limit = request;
                        }
                        SetPeerBandWidthLimitType::Soft => {
                            let new_size = min(limit.size, request.size);
                            if new_size != limit.size {
                                reply_window_ack = Some(new_size);
                            }
                            limit.size = new_size;
                            limit.limit_type = SetPeerBandWidthLimitType::Soft;
                        }
                        SetPeerBandWidthLimitType::Dynamic => {
                            if limit.limit_type == SetPeerBandWidthLimitType::Hard {
                                if limit.size != request.size {
                                    reply_window_ack = Some(request.size);
                                }
                                limit.size = request.size;
                            }
                        }
                    },
                }
                if let Some(size) = reply_window_ack {
                    writer.write_window_ack_size_message(size)?;
                }
            }
        }
        Ok(())
    }

    pub fn maybe_queue_read_ack(
        &mut self,
        reader: &chunk::reader::Reader,
        writer: &mut chunk::writer::Writer,
    ) -> ChunkMessageResult<()> {
        let Some(win) = self.peer_window_ack_size else {
            return Ok(());
        };
        if win == 0 {
            return Ok(());
        }
        let total = reader.total_bytes_read();
        if total.saturating_sub(self.last_acked_total_rx) >= u64::from(win) {
            self.last_acked_total_rx = total;
            let seq = reader.get_bytes_read();
            writer.write_acknowledgement_message(seq)?;
        }
        Ok(())
    }
}
