//! Shared type, length and bounded payload handling for both MOQT stream families.
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteCursor, ByteReader, ByteWriter, FieldSpec, WireCodecError};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{read_varint_u64_cursor, write_varint_u64},
};

/// Single-pass MOQT message encoder (`Type (vi64) + Length (u16 BE) + Payload`) using
/// [`ByteWriter`] backpatching slots without an intermediate payload buffer.
pub fn encode_framed_message<F>(
    msg_type: u64,
    writer: &mut ByteWriter<'_>,
    write_body: F,
) -> MoqFormatResult<()>
where
    F: FnOnce(&mut ByteWriter<'_>) -> MoqFormatResult<()>,
{
    writer.transaction(|writer| {
        write_varint_u64(writer, msg_type)?;
        writer
            .try_with_u16_be_len(write_body)
            .map_err(|err| match err {
                MoqFormatError::Wire(WireCodecError::LengthOverflow { value, .. }) => {
                    MoqFormatError::MessageTooLarge(value)
                }
                other => other,
            })?;
        Ok(())
    })
}

struct FrameHeader {
    msg_type: u64,
    header_len: usize,
    payload_len: usize,
}

impl FrameHeader {
    fn peek(buf: &[u8]) -> Option<Self> {
        let mut reader = ByteReader::from_slice(buf);
        let msg_type = reader.try_read_quic_varint()?;
        let payload_len = reader.read_u16_be().ok()? as usize;
        Some(Self {
            msg_type,
            header_len: buf.len() - reader.remaining(),
            payload_len,
        })
    }

    fn frame_len(&self) -> usize {
        self.header_len + self.payload_len
    }
}

pub(super) fn peek_framed_len(buf: &[u8]) -> Option<usize> {
    FrameHeader::peek(buf).map(|header| header.frame_len())
}

/// Non-blocking raw frame extractor for Sans-I/O stream buffers.
/// Returns `Ok(None)` if `buf` does not yet hold a complete `Type (vi64) + Length (16) + Payload`.
pub fn try_extract_raw_frame(buf: &mut BytesMut) -> MoqFormatResult<Option<(u64, Bytes)>> {
    let Some(header) = FrameHeader::peek(buf) else {
        return Ok(None);
    };
    if buf.len() < header.frame_len() {
        return Ok(None);
    }
    buf.advance(header.header_len);
    let payload = buf.split_to(header.payload_len).freeze();
    Ok(Some((header.msg_type, payload)))
}

// Each caller supplies its own schema fields and the matching error contexts.
pub(super) fn decode_framed_message<C: ByteCursor, T>(
    cursor: &mut C,
    stream: &'static str,
    (kind, kind_ctx): (FieldSpec, &'static str),
    (length, length_ctx): (FieldSpec, &'static str),
    (payload, payload_ctx): (FieldSpec, &'static str),
    decode: impl FnOnce(u64, &mut C::Sub) -> MoqFormatResult<T>,
) -> MoqFormatResult<T> {
    let msg_type = read_varint_u64_cursor(cursor, kind, kind_ctx)?;
    let len = cursor
        .u16_be(length)
        .map_err(|_| MoqFormatError::UnexpectedEof(length_ctx))?;
    cursor
        .sub_bytes(payload, usize::from(len), |body| {
            let msg = decode(msg_type, body)?;
            if body.has_remaining() {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "trailing bytes in {stream} message {msg_type:#x}"
                )));
            }
            Ok(msg)
        })
        .map_err(|e| match e {
            MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                MoqFormatError::UnexpectedEof(payload_ctx)
            }
            other => other,
        })
}
