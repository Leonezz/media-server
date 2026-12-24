//! Elementary files have no container sample boundaries. Keep the
//! multiplexed E-AC-3 clock here, outside the fixed-frame transport API.
use codec_ac3::{Eac3Packet, EnhancedBitStreamInfo};

use super::{
    AudioConfig, Binding, Bytes, EAC3_ID, FrameError, FrameInfo, Framing, ParsedFrame, WireDecode,
};

#[derive(Debug, Clone)]
pub(crate) enum Config {
    Media(AudioConfig),
    Enhanced(EnhancedBitStreamInfo),
}

impl Config {
    pub(crate) fn media(&self) -> Option<&AudioConfig> {
        match self {
            Self::Media(v) => Some(v),
            Self::Enhanced(_) => None,
        }
    }
    pub(crate) fn same_stream_config(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Media(a), Self::Media(b)) => a.same_stream_config(b),
            (Self::Enhanced(a), Self::Enhanced(b)) => {
                a.same_decoder_config(b) && a.blocks() == b.blocks()
            }
            _ => false,
        }
    }
    pub(crate) fn same_decoder_config(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Media(a), Self::Media(b)) => a.same_decoder_config(b),
            (Self::Enhanced(a), Self::Enhanced(b)) => a.same_decoder_config(b),
            _ => false,
        }
    }
}

pub(crate) enum Reader {
    Single(Framing),
    Enhanced,
}

impl Reader {
    pub(crate) fn for_binding(binding: &Binding) -> Option<Self> {
        if binding.id() == EAC3_ID {
            Some(Self::Enhanced)
        } else {
            binding.framing.map(Self::Single)
        }
    }

    pub(crate) fn length(&self, raw: &[u8]) -> Result<Option<usize>, FrameError> {
        match self {
            Self::Single(f) => (f.length)(raw),
            Self::Enhanced => Ok(Eac3Packet::elementary_len(raw)?),
        }
    }

    pub(crate) fn parse(&self, raw: Bytes) -> Result<ParsedFrame<Config>, FrameError> {
        match self {
            Self::Single(f) => {
                let ParsedFrame { info, checksum } = (f.parse)(raw)?;
                Ok(ParsedFrame {
                    info: FrameInfo {
                        config: Config::Media(info.config),
                        rate: info.rate,
                        samples: info.samples,
                        channels: info.channels,
                        bitrate: info.bitrate,
                    },
                    checksum,
                })
            }
            Self::Enhanced => {
                let packet = Eac3Packet::decode_exact(raw)?;
                let rate = packet.sample_rate();
                let samples = packet.samples_per_channel();
                Ok(ParsedFrame {
                    checksum: packet.validate_crc().map_err(Into::into),
                    info: FrameInfo {
                        config: Config::Enhanced(packet.primary().bsi().clone()),
                        rate,
                        samples,
                        channels: packet.primary().channels(),
                        bitrate: packet.bit_rate(),
                    },
                })
            }
        }
    }
}
