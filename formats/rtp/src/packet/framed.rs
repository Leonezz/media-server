use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::{errors::RtpError, header::RtpHeader};

use super::RtpTrivialPacket;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtpTrivialPacketFramed;

impl Encoder<RtpTrivialPacket> for RtpTrivialPacketFramed {
    type Error = RtpError;

    fn encode(&mut self, item: RtpTrivialPacket, dst: &mut BytesMut) -> Result<(), Self::Error> {
        dst.reserve(item.encoded_len());
        item.encode(&mut ByteWriter::new(dst))
    }
}

impl Decoder for RtpTrivialPacketFramed {
    type Error = RtpError;
    type Item = RtpTrivialPacket;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.is_empty() {
            return Ok(None);
        }
        let Some(hdr_len) = RtpHeader::peek_header_len(&src[..]) else {
            return Ok(None);
        };
        if src.len() == hdr_len {
            return Err(RtpError::EmptyPayload);
        }
        let datagram = src.split().freeze();
        RtpTrivialPacket::decode_exact(datagram).map(Some)
    }
}
