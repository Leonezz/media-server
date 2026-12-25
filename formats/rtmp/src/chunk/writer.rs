use std::{cmp::min, collections::HashMap};

use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

use crate::{
    message::{RtmpMessageType, RtmpUserMessageBody},
    protocol_control::{ChunkSize, ProtocolControlMessage},
};

mod commands;
mod control;
mod media;
#[cfg(test)]
mod tests;

use super::{
    ChunkBasicHeader, ChunkBasicHeaderType, ChunkMessage, ChunkMessageCommonHeader, Csid,
    RtmpChunkMessageBody,
    consts::{MAX_MESSAGE_LENGTH, MAX_TIMESTAMP, csid},
    errors::ChunkMessageResult,
};

#[derive(Debug, Clone)]
pub struct RawOutboundChunk {
    pub csid: u32,
    pub msid: u32,
    pub msg_type_id: u8,
    pub timestamp: u32,
    pub fmt: u8,
    pub raw_header: Bytes,
    pub raw_chunk_data: Bytes,
}

#[derive(Debug, Default)]
struct WriteContext {
    timestamp: u32,
    timestamp_delta: u32,
    extended_timestamp: Option<u32>,
    message_length: u32,
    message_stream_id: u32,
    message_type_id: u8,
}

type ChunkMessageWriteContext = HashMap<Csid, WriteContext>;

#[derive(Debug)]
pub struct Writer {
    inner: BytesMut,
    context: ChunkMessageWriteContext,
    chunk_size: usize,
    bytes_written: u64,
}

impl Writer {
    pub fn new() -> Self {
        Self {
            inner: BytesMut::with_capacity(4096),
            context: ChunkMessageWriteContext::new(),
            chunk_size: ChunkSize::INITIAL.effective(),
            bytes_written: 0,
        }
    }

    #[inline]
    pub fn get_bytes_written(&self) -> u64 {
        self.bytes_written
    }

    #[inline]
    pub fn buffer(&self) -> &[u8] {
        &self.inner
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    pub fn has_pending_bytes(&self) -> bool {
        !self.inner.is_empty()
    }

    #[inline]
    pub fn take_bytes(&mut self) -> BytesMut {
        self.inner.split()
    }

    #[inline]
    pub fn drain_into(&mut self, dst: &mut BytesMut) -> usize {
        let n = self.inner.len();
        if n > 0 {
            dst.extend_from_slice(&self.inner);
            self.inner.clear();
        }
        n
    }

    pub fn write(
        &mut self,
        value: ChunkMessage,
        version: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        let _ = self.write_observed(value, version, None::<fn(RawOutboundChunk)>)?;
        Ok(())
    }

    pub fn write_observed<F>(
        &mut self,
        mut value: ChunkMessage,
        version: amf_formats::Version,
        mut observer: Option<F>,
    ) -> ChunkMessageResult<Bytes>
    where
        F: FnMut(RawOutboundChunk),
    {
        control::validate_protocol_control_type(&value)?;

        // The control message itself still uses the old size, including
        // continuations. Commit the change only after writing every chunk.
        let mut new_chunk_size = None;
        let bytes: Bytes = match value.chunk_message_body {
            RtmpChunkMessageBody::ProtocolControl(message) => {
                if let ProtocolControlMessage::SetChunkSize(size) = &message {
                    new_chunk_size = Some(size.chunk_size);
                }
                message.encode_to_bytes()?
            }
            RtmpChunkMessageBody::UserControl(message) => message.encode_to_bytes()?,
            RtmpChunkMessageBody::RtmpUserMessage(message) => match *message {
                RtmpUserMessageBody::MetaData { payload }
                | RtmpUserMessageBody::Audio { payload }
                | RtmpUserMessageBody::Video { payload }
                | RtmpUserMessageBody::Aggregate { payload } => payload,
                other => other.encode_with_to_bytes(version)?,
            },
        };

        if bytes.len() > MAX_MESSAGE_LENGTH {
            return Err(wire_codec::WireCodecError::LengthOverflow {
                value: bytes.len(),
                max: MAX_MESSAGE_LENGTH,
            }
            .into());
        }
        value.header.message_length = bytes.len() as u32;
        let mut basic = value.header.basic_header.clone();
        let csid = basic.chunk_stream_id;
        let mut offset = 0;
        // Empty messages still need one header. Continuations repeat exactly
        // the extended field of the initial header (absolute or delta).
        let mut extended = None;
        loop {
            let start = self.inner.len();
            if offset == 0 {
                extended = self.write_first_header(&mut basic, &value.header)?;
            } else {
                basic.fmt = 3;
                self.write_basic_header(&basic);
            }
            if let Some(timestamp) = extended {
                ByteWriter::new(&mut self.inner).write_u32_be(timestamp);
            }

            let end = min(offset + self.chunk_size, bytes.len());
            if let Some(cb) = &mut observer {
                cb(RawOutboundChunk {
                    csid,
                    msid: value.header.message_stream_id,
                    msg_type_id: value.header.message_type_id,
                    timestamp: value.header.timestamp,
                    fmt: basic.fmt,
                    raw_header: Bytes::copy_from_slice(&self.inner[start..]),
                    raw_chunk_data: bytes.slice(offset..end),
                });
            }
            self.inner.extend_from_slice(&bytes[offset..end]);
            self.bytes_written += (self.inner.len() - start) as u64;
            if end == bytes.len() {
                break;
            }
            offset = end;
        }
        if let Some(size) = new_chunk_size {
            self.chunk_size = size.effective();
        }
        Ok(bytes)
    }

    fn write_message(
        &mut self,
        csid: u8,
        message_stream_id: u32,
        timestamp: u32,
        message_type_id: u8,
        chunk_message_body: RtmpChunkMessageBody,
        version: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid.into())?,
                    timestamp,
                    message_length: 0, // Computed from the encoded payload in write_observed.
                    message_type_id,
                    message_stream_id,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body,
            },
            version,
        )
    }

    fn write_first_header(
        &mut self,
        basic: &mut ChunkBasicHeader,
        message: &ChunkMessageCommonHeader,
    ) -> ChunkMessageResult<Option<u32>> {
        let csid = basic.chunk_stream_id;
        let previous = self.context.get(&csid).filter(|ctx| {
            ctx.message_stream_id == message.message_stream_id && message.timestamp >= ctx.timestamp
        });

        // A new stream or a timestamp rollback requires an absolute header.
        let delta = previous.map_or(0, |ctx| message.timestamp - ctx.timestamp);
        basic.fmt = match previous {
            None => 0,
            Some(ctx)
                if ctx.message_type_id != message.message_type_id
                    || ctx.message_length != message.message_length =>
            {
                1
            }
            Some(ctx) if ctx.timestamp_delta != delta => 2,
            Some(_) => 3,
        };
        let field = if basic.fmt == 0 {
            message.timestamp
        } else {
            delta
        };
        let extended = if basic.fmt == 3 {
            previous.and_then(|ctx| ctx.extended_timestamp)
        } else {
            (field >= MAX_TIMESTAMP).then_some(field)
        };
        self.write_basic_header(basic);
        let mut writer = ByteWriter::new(&mut self.inner);
        if basic.fmt < 3 {
            writer.write_u24_be(field.min(MAX_TIMESTAMP))?;
        }
        if basic.fmt < 2 {
            writer.write_u24_be(message.message_length)?;
            writer.write_u8(message.message_type_id);
        }
        if basic.fmt == 0 {
            writer.write_u32_le(message.message_stream_id);
        }

        self.context.insert(
            csid,
            WriteContext {
                timestamp: message.timestamp,
                timestamp_delta: delta,
                extended_timestamp: extended,
                message_length: message.message_length,
                message_stream_id: message.message_stream_id,
                message_type_id: message.message_type_id,
            },
        );
        Ok(extended)
    }

    fn write_basic_header(&mut self, header: &ChunkBasicHeader) {
        self.inner.reserve(20);
        let mut w = ByteWriter::new(&mut self.inner);
        match header.header_type {
            ChunkBasicHeaderType::Type1 => {
                let first_byte = (header.fmt << 6) + header.chunk_stream_id as u8;
                w.write_u8(first_byte);
            }
            ChunkBasicHeaderType::Type2 => {
                let first_byte = header.fmt << 6;
                w.write_u8(first_byte);
                w.write_u8((header.chunk_stream_id - 64) as u8);
            }
            ChunkBasicHeaderType::Type3 => {
                let first_byte = (header.fmt << 6) | 1;
                w.write_u8(first_byte);
                w.write_u16_le((header.chunk_stream_id - 64) as u16);
            }
        }
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}
