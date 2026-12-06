use byteorder::{BigEndian, LittleEndian, ReadBytesExt};
use std::{
    cmp::min,
    collections::HashMap,
    io::{Cursor, Read},
};
use tokio_util::bytes::{Buf, BytesMut};
use utils::{
    system::time::get_timestamp_ns,
    traits::reader::{ReadFrom, ReadRemainingFrom},
};

use crate::{
    chunk::errors::ChunkMessageError,
    message::{self, RtmpMessageType},
    protocol_control, user_control,
};

use super::{
    ChunkBasicHeader, ChunkBasicHeaderType, ChunkMessage, ChunkMessageCommonHeader,
    ChunkMessageHeaderType0, ChunkMessageHeaderType1, ChunkMessageHeaderType2, ChunkMessageType,
    Csid, RtmpChunkMessageBody, RuntimeStat, consts::MAX_TIMESTAMP, errors::ChunkMessageResult,
};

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
    chunk_size: usize,
    bytes_received: u32,
}

impl Reader {
    pub fn new() -> Self {
        Self {
            context: HashMap::new(),
            chunk_size: 128,
            bytes_received: 0,
        }
    }

    #[inline]
    pub fn get_bytes_read(&self) -> u32 {
        self.bytes_received
    }

    pub fn set_chunk_size(&mut self, size: usize) -> usize {
        let old_size = self.chunk_size;
        self.chunk_size = size;
        old_size
    }

    pub fn abort_chunk_message(&mut self, csid: u32) {
        if let Some(ctx) = self.context.get_mut(&csid) {
            ctx.incomplete_chunk = None;
        }
    }

    pub fn read(
        &mut self,
        reader: &mut Cursor<&BytesMut>,
        c2s: bool,
    ) -> ChunkMessageResult<Option<ChunkMessage>> {
        let Some(staged) = self.stage_common_header(reader)? else {
            return Ok(None);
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
        // Do NOT mutate `self.context` until the full chunk body is available in `reader`;
        // otherwise partial TCP reads re-parse the same chunk header and inflate timestamps!
        if reader.remaining() < bytes_need {
            return Ok(None);
        }

        let mut chunk_bytes = vec![0; bytes_need];
        reader.read_exact(&mut chunk_bytes)?;

        let ctx = self.context.entry(csid).or_default();
        ctx.timestamp = staged.timestamp;
        ctx.timestamp_delta = staged.timestamp_delta;
        ctx.extended_timestamp_enabled = staged.extended_timestamp_enabled;
        ctx.header_was_absolute = staged.header_was_absolute;
        ctx.message_length = staged.message_length;
        ctx.message_type_id = staged.message_type_id;
        ctx.message_stream_id = staged.message_stream_id;

        if staged.reset_incomplete_chunk || ctx.incomplete_chunk.is_none() {
            ctx.incomplete_chunk = Some(ChunkPayload {
                payload: BytesMut::with_capacity(staged.message_length as usize),
                total_length: staged.message_length as usize,
                remaining_length: staged.message_length as usize,
            });
        }

        let chunk = ctx.incomplete_chunk.as_mut().expect("this cannot be none");
        chunk.remaining_length -= bytes_need;
        chunk.payload.extend_from_slice(&chunk_bytes);

        let mut bytes_read: u32 = match staged.basic_header.header_type {
            ChunkBasicHeaderType::Type1 => 1,
            ChunkBasicHeaderType::Type2 => 2,
            ChunkBasicHeaderType::Type3 => 3,
        };
        bytes_read += match staged.basic_header.fmt {
            0 => 11,
            1 => 7,
            2 => 3,
            _ => 0,
        };
        if staged.extended_timestamp_enabled {
            bytes_read += 4;
        }
        bytes_read = bytes_read.saturating_add(bytes_need as u32);

        if self.bytes_received.saturating_add(bytes_read) > 0xF000_0000 {
            self.bytes_received = bytes_read;
        } else {
            self.bytes_received += bytes_read;
        }

        if chunk.remaining_length > 0 {
            return Err(ChunkMessageError::IncompleteChunk);
        }

        let bytes = ctx
            .incomplete_chunk
            .take()
            .expect("this cannot be none")
            .payload;

        let common_header = ChunkMessageCommonHeader {
            basic_header: staged.basic_header,
            timestamp: staged.timestamp as u32,
            message_length: staged.message_length,
            message_type_id: staged.message_type_id,
            message_stream_id: staged.message_stream_id,
            extended_timestamp_enabled: staged.extended_timestamp_enabled,
            runtime_stat: RuntimeStat {
                read_time_ns: get_timestamp_ns().unwrap_or(0),
                ..Default::default()
            },
        };

        let message_body = match common_header.message_type_id.try_into()? {
            ChunkMessageType::ProtocolControl(message_type) => {
                RtmpChunkMessageBody::ProtocolControl(
                    protocol_control::ProtocolControlMessage::read_remaining_from(
                        message_type,
                        &mut bytes.reader(),
                    )?,
                )
            }
            ChunkMessageType::UserControl => RtmpChunkMessageBody::UserControl(
                user_control::UserControlEvent::read_from(&mut bytes.reader())?,
            ),
            ChunkMessageType::RtmpUserMessage(message_type) => {
                let amf_version = match message_type {
                    RtmpMessageType::AMF3Command
                    | RtmpMessageType::AMF3Data
                    | RtmpMessageType::AMF3SharedObject => amf_formats::Version::Amf3,
                    _ => amf_formats::Version::Amf0,
                };
                RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    message::RtmpUserMessageBody::read_remaining_from(
                        (amf_version, c2s, &common_header),
                        &mut bytes.reader(),
                    )?,
                ))
            }
        };

        Ok(Some(ChunkMessage {
            header: common_header,
            chunk_message_body: message_body,
        }))
    }

    fn stage_common_header(
        &self,
        reader: &mut Cursor<&BytesMut>,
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

        if prev.is_none() && fmt != 0 {
            tracing::error!(
                "new chunk stream {} started with non-type-0 header: {:?}",
                csid,
                basic_header,
            );
        }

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
                    return Err(ChunkMessageError::NeedContext);
                };
                let is_continuation = prev_ctx.incomplete_chunk.is_some();
                if is_continuation {
                    // Continuation chunk of a multi-chunk message: keep the current message's
                    // timestamp unchanged instead of re-adding `timestamp_delta` per chunk!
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
                    // First chunk of a new message sharing previous header parameters (RTMP 5.3.1.2.4)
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

    fn read_basic_header(
        &self,
        reader: &mut Cursor<&BytesMut>,
    ) -> ChunkMessageResult<Option<ChunkBasicHeader>> {
        if !reader.has_remaining() {
            return Ok(None);
        }

        let first_byte = reader.read_u8()?;

        let fmt = (first_byte >> 6) & 0b11;
        let maybe_csid = (first_byte & 0b00111111) as u32;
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

    fn read_message_header(
        &self,
        reader: &mut Cursor<&BytesMut>,
        fmt: u8,
        prev_extended_ts: bool,
    ) -> ChunkMessageResult<Option<ParsedChunkHeader>> {
        match fmt {
            0 => {
                if reader.remaining() < 11 {
                    return Ok(None);
                }
                let raw_ts = reader.read_u24::<BigEndian>()?;
                let message_length = reader.read_u24::<BigEndian>()?;
                let message_type_id = reader.read_u8()?;
                let message_stream_id = reader.read_u32::<LittleEndian>()?;
                let ext = raw_ts >= MAX_TIMESTAMP;
                let timestamp = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32::<BigEndian>()?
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
                let raw_delta = reader.read_u24::<BigEndian>()?;
                let message_length = reader.read_u24::<BigEndian>()?;
                let message_type_id = reader.read_u8()?;
                let ext = raw_delta >= MAX_TIMESTAMP;
                let timestamp_delta = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32::<BigEndian>()?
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
                let raw_delta = reader.read_u24::<BigEndian>()?;
                let ext = raw_delta >= MAX_TIMESTAMP;
                let timestamp_delta = if ext {
                    if reader.remaining() < 4 {
                        return Ok(None);
                    }
                    reader.read_u32::<BigEndian>()?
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
                    Some(reader.read_u32::<BigEndian>()?)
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
    use super::*;
    use byteorder::WriteBytesExt;

    #[test]
    fn partial_tcp_reads_and_type3_continuations_preserve_exact_timestamp() {
        let mut reader = Reader::new();
        reader.set_chunk_size(4096);

        // 1. Frame 0 (Type 0, csid=6, ts=0, len=100, video=9, stream_id=1)
        let mut wire = BytesMut::new();
        {
            let mut v = Vec::new();
            v.push(6); // fmt=0, csid=6
            v.write_u24::<BigEndian>(0).unwrap();
            v.write_u24::<BigEndian>(100).unwrap();
            v.push(9); // Video
            v.write_u32::<LittleEndian>(1).unwrap();
            v.extend_from_slice(&vec![0x17; 100]);
            wire.extend_from_slice(&v);
        }
        let mut cur = Cursor::new(&wire);
        let msg0 = reader.read(&mut cur, true).unwrap().unwrap();
        wire.advance(cur.position() as usize);
        assert_eq!(msg0.header.timestamp, 0);

        // 2. Frame 1 (Type 1, csid=6, delta=33ms, len=10000 -> 3 chunks: 4096 + 4096 + 1808)
        // Streamed incrementally in 500-byte TCP segments to exercise `Ok(None)` retries!
        let mut full_frame1 = Vec::new();
        full_frame1.push((1 << 6) | 6); // fmt=1, csid=6
        full_frame1.write_u24::<BigEndian>(33).unwrap();
        full_frame1.write_u24::<BigEndian>(10_000).unwrap();
        full_frame1.push(9); // Video
        full_frame1.extend_from_slice(&vec![0x27; 4096]);
        full_frame1.push((3 << 6) | 6); // fmt=3 continuation #1
        full_frame1.extend_from_slice(&vec![0x27; 4096]);
        full_frame1.push((3 << 6) | 6); // fmt=3 continuation #2
        full_frame1.extend_from_slice(&vec![0x27; 1808]);

        let mut got_msg1 = None;
        for seg in full_frame1.chunks(500) {
            wire.extend_from_slice(seg);
            loop {
                let mut c = Cursor::new(&wire);
                match reader.read(&mut c, true) {
                    Ok(Some(m)) => {
                        wire.advance(c.position() as usize);
                        got_msg1 = Some(m);
                    }
                    Ok(None) => break,
                    Err(ChunkMessageError::IncompleteChunk) => {
                        wire.advance(c.position() as usize);
                    }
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
}
