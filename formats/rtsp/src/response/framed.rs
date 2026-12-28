use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use wire_codec::FramedWireCodec;

use crate::errors::RtspMessageError;

use super::RtspResponse;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspResponseFramed;

impl Encoder<RtspResponse> for RtspResponseFramed {
    type Error = RtspMessageError;

    fn encode(&mut self, item: RtspResponse, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<RtspResponse>::new().encode(item, dst)
    }
}

impl Decoder for RtspResponseFramed {
    type Error = RtspMessageError;
    type Item = RtspResponse;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<RtspResponse>::new().decode(src)
    }
}
