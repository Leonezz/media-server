//! RFC 4571 §2 record boundaries. A null record is valid and consumes its
//! length field. Callers choose whether to count it or suppress delivery.
use bytes::{Buf, BytesMut};

use crate::{ByteWriter, WireCodecError, WireCodecResult};

pub const PREFIX_BYTES: usize = size_of::<u16>();
pub const MAX_PAYLOAD_BYTES: usize = u16::MAX as usize;

#[derive(Clone, Copy, Debug)]
pub struct Rfc4571Framed {
    max_frame_len: u16,
}

impl Rfc4571Framed {
    pub const fn new(max_frame_len: u16) -> Self {
        Self { max_frame_len }
    }

    fn check(&self, value: usize) -> WireCodecResult<()> {
        let max = usize::from(self.max_frame_len);
        if value > max {
            return Err(WireCodecError::LengthOverflow { value, max });
        }
        Ok(())
    }

    /// Return the full record length as soon as the prefix is present.
    pub fn peek_frame_len(&self, src: &[u8]) -> WireCodecResult<Option<usize>> {
        let Some(&prefix) = src.first_chunk::<PREFIX_BYTES>() else {
            return Ok(None);
        };
        let len = usize::from(u16::from_be_bytes(prefix));
        self.check(len)?;
        Ok(Some(PREFIX_BYTES + len))
    }

    pub fn decode_frame(&self, src: &mut BytesMut) -> WireCodecResult<Option<BytesMut>> {
        let Some(total) = self.peek_frame_len(src)? else {
            return Ok(None);
        };
        if src.len() < total {
            return Ok(None);
        }
        src.advance(PREFIX_BYTES);
        Ok(Some(src.split_to(total - PREFIX_BYTES)))
    }

    /// Reserve the prefix and derive the length from the actual bytes written.
    pub fn write_frame<E: From<WireCodecError>>(
        &self,
        dst: &mut BytesMut,
        write: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        ByteWriter::new(dst).try_with_u16_be_len(|writer| {
            let start = writer.len();
            write(writer)?;
            self.check(writer.len() - start)?;
            Ok::<_, E>(())
        })?;
        Ok(())
    }

    pub fn encode_frame(&self, payload: &[u8], dst: &mut BytesMut) -> WireCodecResult<()> {
        self.check(payload.len())?;
        self.write_frame(dst, |writer| {
            writer.write_slice(payload);
            Ok(())
        })
    }
}

#[cfg(feature = "framed")]
mod tokio_codec {
    use bytes::{Bytes, BytesMut};
    use std::io;
    use tokio_util::codec::{Decoder, Encoder};

    use super::Rfc4571Framed;

    impl Decoder for Rfc4571Framed {
        type Item = BytesMut;
        type Error = io::Error;

        fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<Self::Item>> {
            self.decode_frame(src)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
    }

    impl Encoder<Bytes> for Rfc4571Framed {
        type Error = io::Error;
        fn encode(&mut self, item: Bytes, dst: &mut BytesMut) -> io::Result<()> {
            self.encode_frame(&item, dst)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_records_nulls_and_limits_preserve_the_input_boundary() {
        let codec = Rfc4571Framed::new(4);
        let wire = [0, 4, 0x80, 111, 0, 1, 0, 0, 0, 3, 22, 0xfe, 0xfd];
        for end in 0..6 {
            let mut bytes = BytesMut::from(&wire[..end]);
            assert!(codec.decode_frame(&mut bytes).unwrap().is_none());
            assert_eq!(&bytes[..], &wire[..end]);
            bytes.extend_from_slice(&wire[end..]);
            for expected in [&wire[2..6], &[][..], &wire[10..]] {
                assert_eq!(
                    &codec.decode_frame(&mut bytes).unwrap().unwrap()[..],
                    expected
                );
            }
            assert!(bytes.is_empty());
        }
        let mut bytes = BytesMut::from(&[0, 5][..]);
        assert!(codec.decode_frame(&mut bytes).is_err());
        assert_eq!(&bytes[..], &[0, 5]);
        let result: WireCodecResult<()> = codec.write_frame(&mut bytes, |out| {
            out.write_slice(&[0; 5]);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(&bytes[..], &[0, 5]);
        codec.encode_frame(&[], &mut bytes).unwrap();
        assert_eq!(&bytes[..], &[0, 5, 0, 0]);
    }

    #[test]
    fn full_length_prefix_has_a_checked_encoding_limit() {
        let codec = Rfc4571Framed::new(u16::MAX);
        let mut output = BytesMut::new();
        codec
            .encode_frame(&vec![1; MAX_PAYLOAD_BYTES], &mut output)
            .unwrap();
        assert_eq!(&output[..PREFIX_BYTES], &[255, 255]);
        assert_eq!(
            codec.decode_frame(&mut output).unwrap().unwrap().len(),
            MAX_PAYLOAD_BYTES
        );
        assert!(
            codec
                .encode_frame(&vec![0; MAX_PAYLOAD_BYTES + 1], &mut output)
                .is_err()
        );
        assert!(output.is_empty());
    }
}
