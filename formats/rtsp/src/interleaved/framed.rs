use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use wire_codec::FramedWireCodec;

use crate::errors::RtspMessageError;

use super::RtspInterleavedPacket;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspInterleavedPacketFramed;

impl Encoder<RtspInterleavedPacket> for RtspInterleavedPacketFramed {
    type Error = RtspMessageError;

    fn encode(
        &mut self,
        item: RtspInterleavedPacket,
        dst: &mut BytesMut,
    ) -> Result<(), Self::Error> {
        FramedWireCodec::<RtspInterleavedPacket>::new().encode(item, dst)
    }
}

impl Decoder for RtspInterleavedPacketFramed {
    type Error = RtspMessageError;
    type Item = RtspInterleavedPacket;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<RtspInterleavedPacket>::new().decode(src)
    }
}
