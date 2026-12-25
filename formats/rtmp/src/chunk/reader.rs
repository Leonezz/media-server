use std::{cmp::min, collections::HashMap};

use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

use crate::{
    chunk::errors::ChunkMessageError,
    commands::{RtmpS2CCommands, RtmpS2CCommandsType},
    message::{RtmpMessageType, RtmpUserMessageBody},
    protocol_control::{self, ChunkSize},
    user_control,
};

use super::{
    ChunkBasicHeader, ChunkMessage, ChunkMessageCommonHeader, ChunkMessageHeaderType0,
    ChunkMessageHeaderType1, ChunkMessageHeaderType2, ChunkMessageType, Csid, RtmpChunkMessageBody,
    consts::MAX_TIMESTAMP, errors::ChunkMessageResult,
};

#[derive(Debug, Clone)]
pub struct RawInboundChunk {
    pub csid: u32,
    pub msid: u32,
    pub msg_type_id: u8,
    pub timestamp: u32,
    pub fmt: u8,
    pub raw_header: Bytes,
    pub raw_chunk_data: Bytes,
}

#[derive(Debug)]
pub struct InboundChunkStep {
    pub raw_chunk: Option<RawInboundChunk>,
    pub completed: Option<(ChunkMessage, Option<Bytes>)>,
}

#[derive(Debug, Default)]
pub struct ChunkPayload {
    pub payload: BytesMut,
    pub total_length: usize,
    pub remaining_length: usize,
}

#[derive(Debug, Default)]
pub struct ReadContext {
    timestamp: u64,
    timestamp_delta: u64,
    extended_timestamp_enabled: bool,
    header_was_absolute: bool,
    message_length: u32,
    message_stream_id: u32,
    message_type_id: u8,
    pub incomplete_chunk: Option<ChunkPayload>,
}

type ChunkStreamReadContext = HashMap<Csid, ReadContext>;

#[derive(Debug)]
enum ParsedChunkHeader {
    Type0 {
        header: ChunkMessageHeaderType0,
        extended_timestamp_enabled: bool,
    },
    Type1 {
        header: ChunkMessageHeaderType1,
        extended_timestamp_enabled: bool,
    },
    Type2 {
        header: ChunkMessageHeaderType2,
        extended_timestamp_enabled: bool,
    },
    Type3 {
        extended_timestamp: Option<u32>,
    },
}

#[derive(Debug)]
struct StagedHeaderState {
    basic_header: ChunkBasicHeader,
    timestamp: u64,
    timestamp_delta: u64,
    extended_timestamp_enabled: bool,
    header_was_absolute: bool,
    message_length: u32,
    message_type_id: u8,
    message_stream_id: u32,
    reset_incomplete_chunk: bool,
}

#[derive(Debug)]
pub struct Reader {
    context: ChunkStreamReadContext,
    reserved: usize,
    chunk_size: usize,
    bytes_received: u32,
    total_bytes_read: u64,
}

enum Direction<'a> {
    ClientRequest,
    ServerMessage,
    ServerReply(&'a HashMap<u64, RtmpS2CCommandsType>),
}

impl Reader {
    pub fn new() -> Self {
        Self {
            context: HashMap::new(),
            reserved: 0,
            chunk_size: ChunkSize::INITIAL.effective(),
            bytes_received: 0,
            total_bytes_read: 0,
        }
    }

    #[inline]
    pub fn get_bytes_read(&self) -> u32 {
        self.bytes_received
    }

    #[inline]
    pub fn total_bytes_read(&self) -> u64 {
        self.total_bytes_read
    }

    pub fn set_chunk_size(&mut self, size: ChunkSize) {
        self.chunk_size = size.effective();
    }

    pub fn abort_chunk_message(&mut self, csid: u32) {
        if let Some(ctx) = self.context.get_mut(&csid)
            && let Some(chunk) = ctx.incomplete_chunk.take()
        {
            self.reserved -= chunk.total_length;
        }
    }

    /// Read one RTMP wire chunk on the client side (Server-to-Client direction), using
    /// `pending_txs` (`transaction_id -> RtmpS2CCommandsType`) for unambiguous `_result`/`_error`
    /// decoding, and optionally capturing exact wire chunk headers/payloads when `capture_raw` is
    /// `true`.
    pub fn read_s2c_step(
        &mut self,
        src: &mut BytesMut,
        pending_txs: &HashMap<u64, RtmpS2CCommandsType>,
        capture_raw: bool,
    ) -> ChunkMessageResult<Option<InboundChunkStep>> {
        self.read_step(src, Direction::ServerReply(pending_txs), capture_raw)
    }

    /// None means more bytes are required. A step without a completed message
    /// consumed exactly one fragment and is normal progress.
    pub fn read_chunk(
        &mut self,
        src: &mut BytesMut,
        c2s: bool,
    ) -> ChunkMessageResult<Option<InboundChunkStep>> {
        self.read_step(
            src,
            if c2s {
                Direction::ClientRequest
            } else {
                Direction::ServerMessage
            },
            false,
        )
    }

    /// Positions count RTMP chunk bytes after the handshake. A completed
    /// chunk can already have been consumed when decoding its message fails.
    pub fn read_context(
        &self,
        start: u64,
        error: &ChunkMessageError,
    ) -> yams_diagnostics::ContextFrame {
        use yams_diagnostics::{Diagnostic, frame};
        frame!(
            "rtmp.read_chunk",
            chunk_offset = start,
            consumed_bytes = self.total_bytes_read(),
            reserved_bytes = self.incomplete_bytes()
        )
        .with_reason(error.diagnostic())
    }

    pub fn incomplete_bytes(&self) -> usize {
        self.reserved
    }

    fn read_step(
        &mut self,
        src: &mut BytesMut,
        direction: Direction<'_>,
        capture_raw: bool,
    ) -> ChunkMessageResult<Option<InboundChunkStep>> {
        let (staged, header_len) = {
            let mut lookahead = ByteReader::from_slice(&src[..]);
            let Some(staged) = self.stage_common_header(&mut lookahead)? else {
                return Ok(None);
            };
            let header_len = src.len() - lookahead.remaining();
            (staged, header_len)
        };

        let csid = staged.basic_header.chunk_stream_id;
        let rem_before = if staged.reset_incomplete_chunk {
            staged.message_length as usize
        } else {
            self.context
                .get(&csid)
                .and_then(|c| c.incomplete_chunk.as_ref())
                .map_or(staged.message_length as usize, |ic| ic.remaining_length)
        };

        let bytes_need = min(self.chunk_size, rem_before);
        // Commit the header only after a complete chunk is available. Retrying
        // a partial TCP read must not apply the same timestamp delta twice.
        if src.len() < header_len + bytes_need {
            return Ok(None);
        }

        // Charge the full declared size before allocating. A replacement
        // header removes the previous reservation for that CSID atomically.
        const MAX_INCOMPLETE_BYTES: usize = 32 * 1024 * 1024;
        const MAX_CHANNELS: usize = 1024;
        let previous = self.context.get(&csid);
        if previous.is_none() && self.context.len() >= MAX_CHANNELS {
            return Err(ChunkMessageError::ChannelLimit {
                csid,
                limit: MAX_CHANNELS,
            });
        }
        let old = previous
            .and_then(|c| c.incomplete_chunk.as_ref())
            .map_or(0, |p| p.total_length);
        let new = if rem_before > bytes_need {
            staged.message_length as usize
        } else {
            0
        };
        let next = self.reserved - old + new;
        if next > MAX_INCOMPLETE_BYTES {
            return Err(ChunkMessageError::ReassemblyLimit {
                csid,
                total_bytes: next,
                limit_bytes: MAX_INCOMPLETE_BYTES,
            });
        }
        self.reserved = next;
        let raw_chunk = if capture_raw {
            Some(RawInboundChunk {
                csid,
                msid: staged.message_stream_id,
                msg_type_id: staged.message_type_id,
                timestamp: staged.timestamp as u32,
                fmt: staged.basic_header.fmt,
                raw_header: Bytes::copy_from_slice(&src[..header_len]),
                raw_chunk_data: Bytes::copy_from_slice(&src[header_len..header_len + bytes_need]),
            })
        } else {
            None
        };

        src.advance(header_len);

        let ctx = self.context.entry(csid).or_default();
        ctx.timestamp = staged.timestamp;
        ctx.timestamp_delta = staged.timestamp_delta;
        ctx.extended_timestamp_enabled = staged.extended_timestamp_enabled;
        ctx.header_was_absolute = staged.header_was_absolute;
        ctx.message_length = staged.message_length;
        ctx.message_type_id = staged.message_type_id;
        ctx.message_stream_id = staged.message_stream_id;

        let bytes_read = (header_len + bytes_need) as u32;
        self.total_bytes_read = self.total_bytes_read.saturating_add(u64::from(bytes_read));
        self.bytes_received = self.bytes_received.wrapping_add(bytes_read);

        let is_fresh = staged.reset_incomplete_chunk || ctx.incomplete_chunk.is_none();
        let bytes: Bytes = if is_fresh && bytes_need == staged.message_length as usize {
            ctx.incomplete_chunk = None;
            // Avoid pinning the full receive buffer in the GOP cache.
            let payload = Bytes::copy_from_slice(&src[..bytes_need]);
            src.advance(bytes_need);
            payload
        } else {
            if is_fresh {
                ctx.incomplete_chunk = Some(ChunkPayload {
                    payload: BytesMut::with_capacity(staged.message_length as usize),
                    total_length: staged.message_length as usize,
                    remaining_length: staged.message_length as usize,
                });
            }

            let chunk = ctx.incomplete_chunk.as_mut().expect("this cannot be none");
            chunk.remaining_length -= bytes_need;
            chunk.payload.extend_from_slice(&src[..bytes_need]);
            src.advance(bytes_need);

            if chunk.remaining_length > 0 {
                return Ok(Some(InboundChunkStep {
                    raw_chunk,
                    completed: None,
                }));
            }

            ctx.incomplete_chunk
                .take()
                .expect("this cannot be none")
                .payload
                .freeze()
        };

        let raw_msg_payload = capture_raw.then(|| bytes.clone());
        let common_header = ChunkMessageCommonHeader {
            basic_header: staged.basic_header,
            timestamp: staged.timestamp as u32,
            message_length: staged.message_length,
            message_type_id: staged.message_type_id,
            message_stream_id: staged.message_stream_id,
            extended_timestamp_enabled: staged.extended_timestamp_enabled,
        };

        let message_body = match common_header.message_type_id.try_into()? {
            ChunkMessageType::ProtocolControl(message_type) => {
                RtmpChunkMessageBody::ProtocolControl(
                    protocol_control::ProtocolControlMessage::decode_with_exact(
                        bytes,
                        message_type,
                    )?,
                )
            }
            ChunkMessageType::UserControl => RtmpChunkMessageBody::UserControl(
                user_control::UserControlEvent::decode_exact(bytes)?,
            ),
            ChunkMessageType::RtmpUserMessage(message_type) => {
                let amf_version = match message_type {
                    RtmpMessageType::AMF3Command
                    | RtmpMessageType::AMF3Data
                    | RtmpMessageType::AMF3SharedObject => amf_formats::Version::Amf3,
                    _ => amf_formats::Version::Amf0,
                };
                let user_body = match (message_type, direction) {
                    (
                        RtmpMessageType::AMF0Command | RtmpMessageType::AMF3Command,
                        Direction::ServerReply(pending_txs),
                    ) => {
                        let mut r = ByteReader::from_bytes(bytes);
                        if message_type == RtmpMessageType::AMF3Command && r.has_remaining() {
                            // Leading 0x00 selector byte before AMF3 command values when present
                            if r.peek_u8()? == 0 {
                                r.read_u8()?;
                            }
                        }
                        RtmpUserMessageBody::S2Command(RtmpS2CCommands::decode_with_tx_context(
                            &mut r,
                            amf_version,
                            pending_txs,
                        )?)
                    }
                    (_, direction) => RtmpUserMessageBody::decode_with_exact(
                        bytes,
                        (
                            amf_version,
                            matches!(direction, Direction::ClientRequest),
                            &common_header,
                        ),
                    )?,
                };
                RtmpChunkMessageBody::RtmpUserMessage(Box::new(user_body))
            }
        };

        Ok(Some(InboundChunkStep {
            raw_chunk,
            completed: Some((
                ChunkMessage {
                    header: common_header,
                    chunk_message_body: message_body,
                },
                raw_msg_payload,
            )),
        }))
    }

    fn stage_common_header<B: Buf + Clone>(
        &self,
        reader: &mut ByteReader<B>,
    ) -> ChunkMessageResult<Option<StagedHeaderState>> {
        let Some(basic_header) = self.read_basic_header(reader)? else {
            return Ok(None);
        };

        let fmt = basic_header.fmt;
        let csid = basic_header.chunk_stream_id;
        let prev = self.context.get(&csid);
        let prev_ext = prev.is_some_and(|c| c.extended_timestamp_enabled);

        let Some(parsed_header) = self.read_message_header(reader, fmt, prev_ext)? else {
            return Ok(None);
        };
        // A first delta header can use the zero defaults below. A continuation
        // requires an existing stream and returns NeedContext before consuming input.

        let staged = match parsed_header {
            ParsedChunkHeader::Type0 {
                header,
                extended_timestamp_enabled,
            } => StagedHeaderState {
                basic_header,
                timestamp: header.timestamp as u64,
                timestamp_delta: 0,
                extended_timestamp_enabled,
                header_was_absolute: true,
                message_length: header.message_length,
                message_type_id: header.message_type_id,
                message_stream_id: header.message_stream_id,
                reset_incomplete_chunk: true,
            },
            ParsedChunkHeader::Type1 {
                header,
                extended_timestamp_enabled,
            } => {
                let base_ts = prev.map_or(0, |c| c.timestamp);
                let stream_id = prev.map_or(0, |c| c.message_stream_id);
                let delta = header.timestamp_delta as u64;
                StagedHeaderState {
                    basic_header,
                    timestamp: base_ts.wrapping_add(delta),
                    timestamp_delta: delta,
                    extended_timestamp_enabled,
                    header_was_absolute: false,
                    message_length: header.message_length,
                    message_type_id: header.message_type_id,
                    message_stream_id: stream_id,
                    reset_incomplete_chunk: true,
                }
            }
            ParsedChunkHeader::Type2 {
                header,
                extended_timestamp_enabled,
            } => {
                let base_ts = prev.map_or(0, |c| c.timestamp);
                let msg_len = prev.map_or(0, |c| c.message_length);
                let msg_type = prev.map_or(0, |c| c.message_type_id);
                let stream_id = prev.map_or(0, |c| c.message_stream_id);
                let delta = header.timestamp_delta as u64;
                StagedHeaderState {
                    basic_header,
                    timestamp: base_ts.wrapping_add(delta),
                    timestamp_delta: delta,
                    extended_timestamp_enabled,
                    header_was_absolute: false,
                    message_length: msg_len,
                    message_type_id: msg_type,
                    message_stream_id: stream_id,
                    reset_incomplete_chunk: true,
                }
            }
            ParsedChunkHeader::Type3 { extended_timestamp } => {
                let Some(prev_ctx) = prev else {
                    return Err(ChunkMessageError::NeedContext { csid });
                };
                let is_continuation = prev_ctx.incomplete_chunk.is_some();
                if is_continuation {
                    StagedHeaderState {
                        basic_header,
                        timestamp: prev_ctx.timestamp,
                        timestamp_delta: prev_ctx.timestamp_delta,
                        extended_timestamp_enabled: prev_ctx.extended_timestamp_enabled,
                        header_was_absolute: prev_ctx.header_was_absolute,
                        message_length: prev_ctx.message_length,
                        message_type_id: prev_ctx.message_type_id,
                        message_stream_id: prev_ctx.message_stream_id,
                        reset_incomplete_chunk: false,
                    }
                } else {
                    let (ts, delta) = if let Some(ext) = extended_timestamp {
                        if prev_ctx.header_was_absolute {
                            (ext as u64, 0)
                        } else {
                            (prev_ctx.timestamp.wrapping_add(ext as u64), ext as u64)
                        }
                    } else {
                        (
                            prev_ctx.timestamp.wrapping_add(prev_ctx.timestamp_delta),
                            prev_ctx.timestamp_delta,
                        )
                    };
                    StagedHeaderState {
                        basic_header,
                        timestamp: ts,
                        timestamp_delta: delta,
                        extended_timestamp_enabled: prev_ctx.extended_timestamp_enabled,
                        header_was_absolute: prev_ctx.header_was_absolute,
                        message_length: prev_ctx.message_length,
                        message_type_id: prev_ctx.message_type_id,
                        message_stream_id: prev_ctx.message_stream_id,
                        reset_incomplete_chunk: true,
                    }
                }
            }
        };

        Ok(Some(staged))
    }

    fn read_basic_header<B: Buf + Clone>(
        &self,
        reader: &mut ByteReader<B>,
    ) -> ChunkMessageResult<Option<ChunkBasicHeader>> {
        if !reader.has_remaining() {
            return Ok(None);
        }

        let first_byte = reader.read_u8()?;

        let fmt = (first_byte >> 6) & 0b11;
        let maybe_csid = (first_byte & 0b0011_1111) as u32;
        match maybe_csid {
            0 => {
                if !reader.has_remaining() {
                    return Ok(None);
                }
                let csid = reader.read_u8()?;

                Ok(Some(ChunkBasicHeader {
                    header_type: super::ChunkBasicHeaderType::Type2,
                    fmt,
                    chunk_stream_id: csid as Csid + 64,
                }))
            }
            1 => {
                if reader.remaining() < 2 {
                    return Ok(None);
                }
                let mut csid = 64;
                csid += reader.read_u8()? as u32;
                csid += reader.read_u8()? as u32 * 256;

                Ok(Some(ChunkBasicHeader {
                    header_type: super::ChunkBasicHeaderType::Type3,
                    fmt,
                    chunk_stream_id: csid,
                }))
            }
            csid => Ok(Some(ChunkBasicHeader {
                header_type: super::ChunkBasicHeaderType::Type1,
                fmt,
                chunk_stream_id: csid,
            })),
        }
    }

    fn read_message_header<B: Buf + Clone>(
        &self,
        reader: &mut ByteReader<B>,
        fmt: u8,
        prev_extended_ts: bool,
    ) -> ChunkMessageResult<Option<ParsedChunkHeader>> {
        match fmt {
            0 => {
                if reader.remaining() < 11 {
                    return Ok(None);
                }
                let raw_ts = reader.read_u24_be()?;
                let message_length = reader.read_u24_be()?;
                let message_type_id = reader.read_u8()?;
                let message_stream_id = reader.read_u32_le()?;
                let ext = raw_ts >= MAX_TIMESTAMP;
                let timestamp = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32_be()?
                } else {
                    raw_ts
                };
                Ok(Some(ParsedChunkHeader::Type0 {
                    header: ChunkMessageHeaderType0 {
                        timestamp,
                        message_length,
                        message_type_id,
                        message_stream_id,
                    },
                    extended_timestamp_enabled: ext,
                }))
            }
            1 => {
                if reader.remaining() < 7 {
                    return Ok(None);
                }
                let raw_delta = reader.read_u24_be()?;
                let message_length = reader.read_u24_be()?;
                let message_type_id = reader.read_u8()?;
                let ext = raw_delta >= MAX_TIMESTAMP;
                let timestamp_delta = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32_be()?
                } else {
                    raw_delta
                };
                Ok(Some(ParsedChunkHeader::Type1 {
                    header: ChunkMessageHeaderType1 {
                        timestamp_delta,
                        message_length,
                        message_type_id,
                    },
                    extended_timestamp_enabled: ext,
                }))
            }
            2 => {
                if reader.remaining() < 3 {
                    return Ok(None);
                }
                let raw_delta = reader.read_u24_be()?;
                let ext = raw_delta >= MAX_TIMESTAMP;
                let timestamp_delta = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32_be()?
                } else {
                    raw_delta
                };
                Ok(Some(ParsedChunkHeader::Type2 {
                    header: ChunkMessageHeaderType2 { timestamp_delta },
                    extended_timestamp_enabled: ext,
                }))
            }
            3 => {
                let extended_timestamp = if prev_extended_ts {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    Some(reader.read_u32_be()?)
                } else {
                    None
                };
                Ok(Some(ParsedChunkHeader::Type3 { extended_timestamp }))
            }
            _ => Err(super::errors::ChunkMessageError::UnexpectedFmt(fmt)),
        }
    }
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::ByteWriter;

    use super::*;

    #[test]
    fn pending_transaction_disambiguates_error_with_and_without_capture() {
        let mut writer = crate::chunk::writer::Writer::new();
        writer.write_call_response(false, 7.0, None, None).unwrap();
        let wire = writer.take_bytes();
        let ordinary = Reader::new()
            .read_chunk(&mut wire.clone(), false)
            .unwrap()
            .unwrap()
            .completed
            .unwrap()
            .0;
        assert!(matches!(
            ordinary.chunk_message_body,
            RtmpChunkMessageBody::RtmpUserMessage(body)
                if matches!(*body, RtmpUserMessageBody::S2Command(RtmpS2CCommands::Call(_)))
        ));
        let pending = HashMap::from([(7, RtmpS2CCommandsType::CreateStream)]);
        for capture in [false, true] {
            let step = Reader::new()
                .read_s2c_step(&mut wire.clone(), &pending, capture)
                .unwrap()
                .unwrap();
            assert_eq!(step.raw_chunk.is_some(), capture);
            let (message, raw) = step.completed.unwrap();
            assert_eq!(raw.is_some(), capture);
            let RtmpChunkMessageBody::RtmpUserMessage(body) = message.chunk_message_body else {
                panic!("expected AMF command");
            };
            let RtmpUserMessageBody::S2Command(RtmpS2CCommands::CreateStream(reply)) = *body else {
                panic!("expected createStream response");
            };
            assert!(!reply.success);
            assert_eq!(reply.transaction_id, 7.0);
            assert_eq!(reply.stream_id, 0.0);
        }
    }

    #[test]
    fn fractional_transaction_does_not_select_a_nearby_pending_reply() {
        let mut writer = crate::chunk::writer::Writer::new();
        writer.write_call_response(false, 7.25, None, None).unwrap();
        let wire = writer.take_bytes();
        let pending = HashMap::from([(7, RtmpS2CCommandsType::CreateStream)]);
        for capture in [false, true] {
            let step = Reader::new()
                .read_s2c_step(&mut wire.clone(), &pending, capture)
                .unwrap()
                .unwrap();
            let (message, raw) = step.completed.unwrap();
            assert_eq!(raw.is_some(), capture);
            let RtmpChunkMessageBody::RtmpUserMessage(body) = message.chunk_message_body else {
                panic!("expected AMF command");
            };
            assert!(
                matches!(*body, RtmpUserMessageBody::S2Command(RtmpS2CCommands::Call(reply))
                if reply.transaction_id == 7.25)
            );
        }
    }

    #[test]
    fn partial_tcp_reads_and_type3_continuations_preserve_exact_timestamp() {
        let mut reader = Reader::new();
        reader.set_chunk_size(ChunkSize::try_from(4096).unwrap());

        // 1. Frame 0 (Type 0, csid=6, ts=0, len=100, video=9, stream_id=1)
        let mut wire = BytesMut::new();
        {
            let mut w = ByteWriter::new(&mut wire);
            w.write_u8(6); // fmt=0, csid=6
            w.write_u24_be(0).unwrap();
            w.write_u24_be(100).unwrap();
            w.write_u8(9); // Video
            w.write_u32_le(1);
            w.write_slice(&[0x17; 100]);
        }
        let msg0 = reader
            .read_chunk(&mut wire, true)
            .unwrap()
            .unwrap()
            .completed
            .unwrap()
            .0;
        assert_eq!(msg0.header.timestamp, 0);
        assert!(wire.is_empty());

        // 2. Frame 1 (Type 1, csid=6, delta=33ms, len=10000 -> 3 chunks: 4096 + 4096 + 1808)
        // Streamed incrementally in 500-byte TCP segments to exercise `Ok(None)` retries!
        let mut full_frame1 = BytesMut::new();
        {
            let mut w = ByteWriter::new(&mut full_frame1);
            w.write_u8((1 << 6) | 6); // fmt=1, csid=6
            w.write_u24_be(33).unwrap();
            w.write_u24_be(10_000).unwrap();
            w.write_u8(9); // Video
            w.write_slice(&vec![0x27; 4096]);
            w.write_u8((3 << 6) | 6); // fmt=3 continuation #1
            w.write_slice(&vec![0x27; 4096]);
            w.write_u8((3 << 6) | 6); // fmt=3 continuation #2
            w.write_slice(&vec![0x27; 1808]);
        }

        let mut got_msg1 = None;
        for seg in full_frame1.chunks(500) {
            wire.extend_from_slice(seg);
            loop {
                match reader.read_chunk(&mut wire, true) {
                    Ok(Some(InboundChunkStep {
                        completed: Some((m, _)),
                        ..
                    })) => {
                        got_msg1 = Some(m);
                    }
                    Ok(None) => break,
                    Ok(Some(InboundChunkStep {
                        completed: None, ..
                    })) => {}
                    Err(e) => panic!("unexpected err: {e:?}"),
                }
            }
        }
        let msg1 = got_msg1.expect("frame 1 should complete");
        assert_eq!(
            msg1.header.timestamp, 33,
            "timestamp must advance once (+33ms), not per TCP segment or Type 3 continuation!"
        );
    }

    #[test]
    fn stream_limit_is_distinct_from_the_incomplete_byte_budget() {
        let mut reader = Reader::new();
        let mut msg = BytesMut::from(&[3, 0, 0, 0, 0, 0, 1, 9, 1, 0, 0, 0, 0][..]);
        for csid in 64..1088 {
            reader.context.insert(csid, Default::default());
        }
        let error = reader.read_chunk(&mut msg, true).unwrap_err();
        assert!(matches!(
            error,
            ChunkMessageError::ChannelLimit {
                csid: 3,
                limit: 1024
            }
        ));
        assert_eq!(reader.total_bytes_read(), 0);
        assert_eq!(reader.incomplete_bytes(), 0);
        assert_eq!(msg.len(), 13);
    }

    #[test]
    fn reassembly_is_bounded_across_csids_and_abort_returns_credit() {
        let mut reader = Reader::new();
        let fragment = |id: u8| {
            let mut bytes = BytesMut::from(&[id, 0, 0, 0, 0xff, 0xff, 0xff, 9, 1, 0, 0, 0][..]);
            bytes.resize(140, 0);
            bytes
        };
        for id in [3, 4] {
            let step = reader.read_chunk(&mut fragment(id), true).unwrap().unwrap();
            assert!(step.completed.is_none());
        }
        let mut third = fragment(5);
        assert!(matches!(
            reader.read_chunk(&mut third, true),
            Err(ChunkMessageError::ReassemblyLimit {
                csid: 5,
                total_bytes: 50_331_645,
                limit_bytes: 33_554_432
            })
        ));
        assert_eq!(third.len(), 140);
        reader.abort_chunk_message(3);
        reader.read_chunk(&mut third, true).unwrap().unwrap();
        reader.abort_chunk_message(4);
        reader.abort_chunk_message(5);
        assert_eq!(reader.incomplete_bytes(), 0);
    }
}
