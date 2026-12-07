use tokio_util::{
    bytes::{Buf, BytesMut},
    codec::{Decoder, Encoder},
};
use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtspMessageError;

use super::RtspResponse;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspResponseFramed;

impl Encoder<RtspResponse> for RtspResponseFramed {
    type Error = RtspMessageError;

    fn encode(&mut self, item: RtspResponse, dst: &mut BytesMut) -> Result<(), Self::Error> {
        item.encode(&mut ByteWriter::new(dst))
    }
}

impl Decoder for RtspResponseFramed {
    type Error = RtspMessageError;
    type Item = RtspResponse;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some((res, consumed)) = RtspResponse::try_parse_from_slice(&src[..])? else {
            return Ok(None);
        };
        src.advance(consumed);
        Ok(Some(res))
    }
}
