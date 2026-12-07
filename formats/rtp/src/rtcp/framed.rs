use tokio_util::{
    bytes::BytesMut,
    codec::{Decoder, Encoder},
};
use wire_codec::FramedWireCodec;

use crate::errors::RtpError;

use super::compound_packet::RtcpCompoundPacket;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtcpPacketFramed;

impl Encoder<RtcpCompoundPacket> for RtcpPacketFramed {
    type Error = RtpError;

    fn encode(&mut self, item: RtcpCompoundPacket, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<RtcpCompoundPacket>::new().encode(item, dst)
    }
}

impl Decoder for RtcpPacketFramed {
    type Error = RtpError;
    type Item = RtcpCompoundPacket;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<RtcpCompoundPacket>::new().decode(src)
    }
}
