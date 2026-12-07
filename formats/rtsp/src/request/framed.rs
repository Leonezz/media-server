use tokio_util::{
    bytes::{Buf, BytesMut},
    codec::{Decoder, Encoder},
};
use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtspMessageError;

use super::RtspRequest;

#[derive(Debug, Default, Clone, Copy)]
pub struct RtspRequestFramed;

impl Encoder<RtspRequest> for RtspRequestFramed {
    type Error = RtspMessageError;

    fn encode(&mut self, item: RtspRequest, dst: &mut BytesMut) -> Result<(), Self::Error> {
        item.encode(&mut ByteWriter::new(dst))
    }
}

impl Decoder for RtspRequestFramed {
    type Error = RtspMessageError;
    type Item = RtspRequest;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some((req, consumed)) = RtspRequest::try_parse_from_slice(&src[..])? else {
            return Ok(None);
        };
        src.advance(consumed);
        Ok(Some(req))
    }
}
