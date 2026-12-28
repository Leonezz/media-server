use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecode, WireFrame, WireInspect,
};

use crate::errors::{RtspMessageError, RtspMessageResult};

use super::{DOLLAR_SIGN, RtspInterleavedPacket};

impl RtspInterleavedPacket {
    fn read_header<C: ByteCursor>(c: &mut C) -> RtspMessageResult<(u8, usize)> {
        let f = &Self::F;
        c.try_map_u8(f.dollar_sign, |sign| {
            if sign != DOLLAR_SIGN {
                return Err(RtspMessageError::InvalidInterleavedSign(sign));
            }
            Ok(sign)
        })?;
        let channel_id = c.u8(f.channel_id)?;
        let data_length = usize::from(c.u16_be(f.length)?);
        Ok((channel_id, data_length))
    }

    /// Return (channel ID, total frame length) once the header is complete.
    /// The payload need not be present and is never copied.
    pub(crate) fn peek_header(buf: &[u8]) -> RtspMessageResult<Option<(u8, usize)>> {
        let mut reader = ByteReader::from_slice(buf);
        match Self::read_header(&mut reader) {
            Ok((channel, payload_len)) => {
                let header_len = buf.len() - reader.remaining();
                Ok(Some((channel, header_len + payload_len)))
            }
            Err(RtspMessageError::Wire(WireCodecError::UnexpectedEof { .. })) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl WireInspect for RtspInterleavedPacket {
    type Error = RtspMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let (channel_id, data_length) = Self::read_header(c)?;
        let payload = c.bytes(Self::F.payload, data_length)?;
        Ok(Self {
            channel_id,
            payload,
        })
    }
}

impl WireDecode for RtspInterleavedPacket {
    type Error = RtspMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for RtspInterleavedPacket {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(Self::peek_header(buf)?.map(|(_, len)| len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_peek_distinguishes_a_header_from_a_complete_packet() {
        let buf = b"$\x0f\x00\x03abc$";
        for end in 0..=buf.len() {
            let prefix = &buf[..end];
            let header = (end >= 4).then_some((15, 7));
            assert_eq!(RtspInterleavedPacket::peek_header(prefix).unwrap(), header);
            assert_eq!(
                RtspInterleavedPacket::peek_frame_len(prefix).unwrap(),
                header.map(|(_, len)| len)
            );
            let parsed = RtspInterleavedPacket::decode_prefix(prefix);
            let (report, suffix) =
                RtspInterleavedPacket::inspect_prefix(bytes::Bytes::copy_from_slice(prefix));
            assert_eq!(parsed.is_ok(), end >= 7);
            assert_eq!(report.parsed.is_ok(), parsed.is_ok());
            if let Ok((packet, remaining)) = parsed {
                assert_eq!(packet.channel_id, 15);
                assert_eq!(packet.payload().as_ref(), b"abc");
                assert_eq!(remaining, &prefix[7..]);
                assert_eq!(report.parsed.unwrap().channel_id, packet.channel_id);
                assert_eq!(suffix.as_ref(), remaining);
            }
        }
        assert!(matches!(
            RtspInterleavedPacket::peek_header(b"!"),
            Err(RtspMessageError::InvalidInterleavedSign(b'!'))
        ));
        assert_eq!(
            RtspInterleavedPacket::peek_header(b"$\xff\xff\xff").unwrap(),
            Some((255, 65539))
        );
    }
}
