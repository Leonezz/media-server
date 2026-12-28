use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use wire_codec::FramedWireCodec;

use crate::errors::RtspMessageError;

use super::RtspRequest;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspRequestFramed;

impl Encoder<RtspRequest> for RtspRequestFramed {
    type Error = RtspMessageError;

    fn encode(&mut self, item: RtspRequest, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<RtspRequest>::new().encode(item, dst)
    }
}

impl Decoder for RtspRequestFramed {
    type Error = RtspMessageError;
    type Item = RtspRequest;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<RtspRequest>::new().decode(src)
    }
}
