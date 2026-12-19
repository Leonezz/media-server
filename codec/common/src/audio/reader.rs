use codec_opus::head::OpusHead;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{AudioCodecCommon, AudioConfig, OpusConfig};

impl AudioConfig {
    /// One complete access unit. A second frame is not part of this record.
    pub fn from_inband_frame(codec: AudioCodecCommon, payload: Bytes) -> CodecCommonResult<Self> {
        let (config, rest) = Self::from_inband_prefix(codec, payload)?;
        if !rest.is_empty() {
            return Err(wire_codec::WireCodecError::TrailingBytes(rest.len()).into());
        }
        Ok(config)
    }

    /// Parse the first frame of a bounded aggregate without consuming the next one.
    pub fn from_inband_prefix(
        codec: AudioCodecCommon,
        payload: Bytes,
    ) -> CodecCommonResult<(Self, Bytes)> {
        match codec {
            AudioCodecCommon::MP3 => {
                let (frame, rest) = codec_mp3::Mp3Frame::decode_prefix(payload)?;
                Ok((Self::Mp3(frame.config()), rest))
            }
            AudioCodecCommon::AC3 => {
                let (frame, rest) = codec_ac3::Ac3Frame::decode_prefix(payload)?;
                frame.validate_crc()?;
                Ok((Self::Ac3(frame.config()), rest))
            }
            _ => Err(CodecCommonError::UnsupportedInbandAudio(codec)),
        }
    }

    /// Parse an RFC 7845 §5.1 `OpusHead` configuration record into [`AudioConfig::Opus`].
    pub fn decode_opus_head(raw: &[u8]) -> CodecCommonResult<Self> {
        let head = OpusHead::decode_exact(raw)?;
        Ok(Self::Opus(OpusConfig::from_opus_head(&head)))
    }
}
