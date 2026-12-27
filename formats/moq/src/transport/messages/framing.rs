//! MOQT draft-23 §§8.1, 9. Shared envelope for control and request streams.
use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteCursor, ByteReader, ByteWriter, FieldSpec, ScopeSpec, WireCodecError};

use crate::errors::{MoqFormatError, MoqFormatResult};

/// §9.1.8. Each direction starts with this budget, including the SETUP message.
/// YAMS keeps the default receive limit and never emits larger messages.
pub const DEFAULT_MAX_CONTROL_MESSAGE_SIZE: u64 = 65_535;

/// Write one complete message. Do not publish a type or partial length on error.
pub fn encode_framed_message<F>(
    msg_type: u64,
    writer: &mut ByteWriter<'_>,
    write_body: F,
) -> MoqFormatResult<()>
where
    F: FnOnce(&mut ByteWriter<'_>) -> MoqFormatResult<()>,
{
    writer.transaction(|writer| {
        writer.write_vi64(msg_type);
        writer
            .try_with_vi64_len(DEFAULT_MAX_CONTROL_MESSAGE_SIZE as usize, write_body)
            .map_err(|err| match err {
                MoqFormatError::Wire(WireCodecError::LengthOverflow { value, .. }) => {
                    MoqFormatError::MessageTooLarge(value)
                }
                other => other,
            })?;
        Ok(())
    })
}

fn bounded_length(length: u64) -> MoqFormatResult<usize> {
    if length > DEFAULT_MAX_CONTROL_MESSAGE_SIZE {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "message_length",
            length,
            max: DEFAULT_MAX_CONTROL_MESSAGE_SIZE,
        });
    }
    Ok(length as usize)
}

struct FrameHeader {
    msg_type: u64,
    header_len: usize,
    payload_len: usize,
}

impl FrameHeader {
    fn peek(buf: &[u8]) -> MoqFormatResult<Option<Self>> {
        let mut reader = ByteReader::from_slice(buf);
        let Some(msg_type) = reader.try_read_vi64() else {
            return Ok(None);
        };
        let Some(raw_len) = reader.try_read_vi64() else {
            return Ok(None);
        };
        Ok(Some(Self {
            msg_type,
            // Non-minimal vi64 values are legal. Use bytes consumed, not re-encoded widths.
            header_len: buf.len() - reader.remaining(),
            payload_len: bounded_length(raw_len)?,
        }))
    }

    fn frame_len(&self) -> usize {
        self.header_len + self.payload_len
    }
}

pub(super) fn peek_framed_len(buf: &[u8]) -> MoqFormatResult<Option<usize>> {
    Ok(FrameHeader::peek(buf)?.map(|header| header.frame_len()))
}

/// Leave incomplete frames and rejected length prefixes untouched.
pub fn try_extract_raw_frame(buf: &mut BytesMut) -> MoqFormatResult<Option<(u64, Bytes)>> {
    let Some(header) = FrameHeader::peek(buf)? else {
        return Ok(None);
    };
    if buf.len() < header.frame_len() {
        return Ok(None);
    }
    buf.advance(header.header_len);
    let payload = buf.split_to(header.payload_len).freeze();
    Ok(Some((header.msg_type, payload)))
}

pub(super) fn decode_framed_message<C: ByteCursor, T>(
    cursor: &mut C,
    stream: &'static str,
    (kind, kind_ctx): (FieldSpec, &'static str),
    (length, length_ctx): (FieldSpec, &'static str),
    (payload, payload_ctx): (ScopeSpec, &'static str),
    decode: impl FnOnce(u64, &mut C::Sub) -> MoqFormatResult<T>,
) -> MoqFormatResult<T> {
    let msg_type = cursor
        .vi64(kind)
        .map_err(|e| MoqFormatError::wire_field(kind_ctx, e))?;
    let len = cursor
        .try_map_vi64(length, bounded_length)
        .map_err(|e| e.at_field(length_ctx))?;
    cursor
        .sub_bytes(payload, len, |body| {
            let msg = decode(msg_type, body)?;
            if body.has_remaining() {
                return Err(MoqFormatError::MalformedMessage(stream));
            }
            Ok(msg)
        })
        .map_err(|e| e.at_field(payload_ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{error_codes::SessionErrorCode, messages::MSG_SETUP};

    #[test]
    fn frame_boundaries_follow_the_consumed_vi64_widths() {
        for (frame, kind, payload) in [
            (&[0xaf, 0, 0][..], MSG_SETUP, &[][..]),
            (&[4, 2, 64, 0], 4, &[64, 0]),
            (&[0x80, 4, 0x80, 2, 64, 0], 4, &[64, 0]),
            (&[0xff, 0, 0, 0, 0, 0, 0, 0, 4, 0x80, 2, 64, 0], 4, &[64, 0]),
        ] {
            let mut buf = BytesMut::new();
            for &octet in frame {
                let before = buf.clone();
                assert!(try_extract_raw_frame(&mut buf).unwrap().is_none());
                assert_eq!(buf, before);
                buf.extend_from_slice(&[octet]);
            }
            buf.extend_from_slice(&[0xaa, 0xbb]);
            assert_eq!(peek_framed_len(&buf).unwrap(), Some(frame.len()));
            let (actual, data) = try_extract_raw_frame(&mut buf).unwrap().unwrap();
            assert_eq!((actual, data.as_ref()), (kind, payload));
            assert_eq!(&buf[..], &[0xaa, 0xbb]);
        }
    }

    #[test]
    fn length_is_checked_before_body_allocation_and_on_transaction_commit() {
        for prefix in [
            &[4, 0xc1, 0, 0][..],
            &[4, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ] {
            let mut buf = BytesMut::from(prefix);
            let error = try_extract_raw_frame(&mut buf).unwrap_err();
            assert_eq!(
                error.session_error_code(),
                SessionErrorCode::FieldLengthExceeded
            );
            assert_eq!(buf, prefix);
        }
        let mut buf = BytesMut::from(&b"prefix"[..]);
        let mut writer = ByteWriter::new(&mut buf);
        let error = encode_framed_message(MSG_SETUP, &mut writer, |w| {
            w.write_slice(&vec![0; 65_536]);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            error.session_error_code(),
            SessionErrorCode::FieldLengthExceeded
        );
        assert_eq!(writer.as_slice(), b"prefix");
        encode_framed_message(MSG_SETUP, &mut writer, |_| Ok(())).unwrap();
        assert_eq!(writer.as_slice(), b"prefix\xaf\0\0");
    }
}
