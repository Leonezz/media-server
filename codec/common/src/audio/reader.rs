use codec_opus::head::OpusHead;
use wire_codec::WireDecode;

use crate::errors::CodecCommonResult;

use super::{AudioConfig, OpusConfig};

impl AudioConfig {
    /// Parse an RFC 7845 §5.1 `OpusHead` configuration record into [`AudioConfig::Opus`].
    pub fn decode_opus_head(raw: &[u8]) -> CodecCommonResult<Self> {
        let head = OpusHead::decode_from_slice(raw)?;
        Ok(Self::Opus(OpusConfig::from_opus_head(&head)))
    }
}
