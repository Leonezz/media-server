use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
use wire_codec::FramedWireCodec;

use crate::errors::FLVError;

use super::FLVTag;

#[derive(Debug, Default, Clone, Copy)]
pub struct FLVTagFramed;

impl Encoder<FLVTag> for FLVTagFramed {
    type Error = FLVError;

    fn encode(&mut self, item: FLVTag, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<FLVTag>::new().encode(item, dst)
    }
}

impl Decoder for FLVTagFramed {
    type Error = FLVError;
    type Item = FLVTag;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<FLVTag>::new().decode(src)
    }
}
