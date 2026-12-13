//! RFC 4571 2-byte big-endian length-prefixed framing for STUN / DTLS / SRTP / SRTCP over TCP
//! (used by RFC 6544 ICE-TCP).

use std::io;

use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::{Decoder, Encoder},
};
use wire_codec::{ByteReader, ByteWriter};

/// Maximum permitted RFC 4571 frame length over ICE-TCP (16 KiB guards against OOM on rogue peers).
pub const MAX_RFC4571_FRAME_LEN: usize = 16_384;

#[derive(Debug, Clone, Copy)]
pub struct Rfc4571Framed {
    max_frame_len: usize,
}

impl Default for Rfc4571Framed {
    fn default() -> Self {
        Self {
            max_frame_len: MAX_RFC4571_FRAME_LEN,
        }
    }
}

impl Rfc4571Framed {
    pub fn new(max_frame_len: usize) -> Self {
        Self { max_frame_len }
    }

    /// Inspect `src` without consuming bytes and return the outer RFC 4571 frame length (`2 + len`).
    pub fn peek_frame_len(&self, src: &[u8]) -> Result<Option<usize>, io::Error> {
        if src.len() < 2 {
            return Ok(None);
        }
        let len = ByteReader::from_slice(src)
            .read_u16_be()
            .expect("2 bytes checked") as usize;
        if len > self.max_frame_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid RFC 4571 frame length: {}", len),
            ));
        }
        Ok(Some(2 + len))
    }
}

impl Decoder for Rfc4571Framed {
    type Item = BytesMut;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some(total_len) = self.peek_frame_len(src)? else {
            return Ok(None);
        };
        if src.len() < total_len {
            src.reserve(total_len - src.len());
            return Ok(None);
        }
        src.advance(2);
        Ok(Some(src.split_to(total_len - 2)))
    }
}

impl Encoder<Bytes> for Rfc4571Framed {
    type Error = io::Error;

    fn encode(&mut self, item: Bytes, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encode(item.as_ref(), dst)
    }
}

impl Encoder<&[u8]> for Rfc4571Framed {
    type Error = io::Error;

    fn encode(&mut self, item: &[u8], dst: &mut BytesMut) -> Result<(), Self::Error> {
        if item.len() > self.max_frame_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RFC 4571 frame exceeds configured limit",
            ));
        }
        let len = u16::try_from(item.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "RFC 4571 frame exceeds 65535")
        })?;
        dst.reserve(2 + item.len());
        let mut writer = ByteWriter::new(dst);
        writer.write_u16_be(len);
        writer.write_slice(item);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfc4571_roundtrip_and_partial_reads() {
        let mut codec = Rfc4571Framed::default();
        let mut buf = BytesMut::new();
        codec
            .encode(Bytes::from_static(&[0x80, 111, 0x00, 0x01]), &mut buf)
            .unwrap();
        codec
            .encode(Bytes::from_static(&[22, 0xfe, 0xfd]), &mut buf)
            .unwrap();

        // Partial 1-byte slice returns None
        let mut partial = buf.split_to(1);
        assert!(codec.decode(&mut partial).unwrap().is_none());
        partial.unsplit(buf);

        let f1 = codec.decode(&mut partial).unwrap().unwrap();
        assert_eq!(&f1[..], &[0x80, 111, 0x00, 0x01]);
        let f2 = codec.decode(&mut partial).unwrap().unwrap();
        assert_eq!(&f2[..], &[22, 0xfe, 0xfd]);
        assert!(codec.decode(&mut partial).unwrap().is_none());
    }
}
