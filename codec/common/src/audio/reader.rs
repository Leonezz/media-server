use bytes::Bytes;
use codec_ac3::{Eac3Aggregate, Eac3Config, Eac3Packet};
use codec_opus::head::OpusHead;
use wire_codec::{WireDecode, WireDecodeWith};

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{AudioCodecCommon, AudioConfig, OpusConfig};

impl AudioConfig {
    /// One complete access unit. A second frame is not part of this record.
    pub fn from_inband_frame(codec: AudioCodecCommon, payload: Bytes) -> CodecCommonResult<Self> {
        let (config, _, rest) = Self::from_inband_prefix(codec, payload)?;
        if !rest.is_empty() {
            return Err(wire_codec::WireCodecError::TrailingBytes(rest.len()).into());
        }
        Ok(config)
    }

    /// Parse the first access unit and its per-channel sample count, leaving
    /// the next unit untouched. E-AC-3 may have fewer than six blocks.
    pub fn from_inband_prefix(
        codec: AudioCodecCommon,
        payload: Bytes,
    ) -> CodecCommonResult<(Self, u32, Bytes)> {
        match codec {
            AudioCodecCommon::MP3 => {
                let (frame, rest) = codec_mp3::Mp3Frame::decode_prefix(payload)?;
                let config = frame.config();
                Ok((Self::Mp3(config), config.samples_per_frame(), rest))
            }
            AudioCodecCommon::AC3 => {
                let (frame, rest) = codec_ac3::Ac3Frame::decode_prefix(payload)?;
                frame.validate_crc()?;
                let config = frame.config();
                Ok((Self::Ac3(config), config.samples_per_frame(), rest))
            }
            AudioCodecCommon::EAC3 => {
                let (packet, rest) = Eac3Packet::decode_with_prefix(payload, Eac3Aggregate)?;
                packet.validate_crc()?;
                Ok((
                    Self::Eac3(Eac3Config::from_packet(&packet)?),
                    packet.samples_per_channel(),
                    rest,
                ))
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
