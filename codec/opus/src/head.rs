//! RFC 7845 §5.1 Opus Identification Header (`OpusHead`) and multistream channel mapping table.
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |      'O'      |      'p'      |      'u'      |      's'      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |      'H'      |      'e'      |      'a'      |      'd'      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |  Version = 1  | Channel Count |           Pre-Skip            |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                     Input Sample Rate (Hz)                    |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |   Output Gain (Q7.8 in dB)    | Mapping Family|               |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+               :
//! |               Optional Channel Mapping Table...               |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::errors::{OpusCodecError, OpusCodecResult};

/// 8-byte magic signature at the start of an RFC 7845 §5.1 Identification Header.
pub const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";

/// Canonical RFC 7845 §5.1.1 `OpusHead` version (`1`, major version `0`).
pub const OPUS_HEAD_VERSION: u8 = 1;

/// Default algorithmic encoder lookahead pre-skip at 48 kHz (`312` samples = `6.5 ms`).
pub const DEFAULT_OPUS_PRE_SKIP: u16 = 312;

/// RFC 7845 §5.1.1 Channel Mapping Family and optional multistream mapping table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OpusChannelMapping {
    /// Family `0`: RTP / mono or stereo single-stream layout (`1` or `2` channels, no mapping table).
    Family0,
    /// Family `1`: Vorbis surround channel order (`1..=8` channels: mono, stereo, 3.0, quad, 5.0, 5.1, 6.1, 7.1).
    Family1 {
        stream_count: u8,
        coupled_count: u8,
        channel_mapping: Vec<u8>,
    },
    /// Family `2..=255` (e.g. RFC 8486 Ambisonics families `2`/`3` or application-defined family `255`).
    Extended {
        family: u8,
        stream_count: u8,
        coupled_count: u8,
        channel_mapping: Vec<u8>,
    },
}

impl OpusChannelMapping {
    #[inline]
    pub const fn family(&self) -> u8 {
        match self {
            Self::Family0 => 0,
            Self::Family1 { .. } => 1,
            Self::Extended { family, .. } => *family,
        }
    }

    pub fn validate(&self, output_channel_count: u8) -> OpusCodecResult<()> {
        if output_channel_count == 0 {
            return Err(OpusCodecError::InvalidChannelCount(0));
        }
        match self {
            Self::Family0 => {
                if output_channel_count > 2 {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: 0,
                        reason: format!(
                            "channel mapping family 0 allows only 1 or 2 channels, got {output_channel_count}"
                        ),
                    });
                }
                Ok(())
            }
            Self::Family1 {
                stream_count,
                coupled_count,
                channel_mapping,
            } => {
                if !(1..=8).contains(&output_channel_count) {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: 1,
                        reason: format!(
                            "Vorbis channel mapping family 1 requires 1..=8 channels, got {output_channel_count}"
                        ),
                    });
                }
                validate_mapping_table(
                    1,
                    output_channel_count,
                    *stream_count,
                    *coupled_count,
                    channel_mapping,
                )
            }
            Self::Extended {
                family,
                stream_count,
                coupled_count,
                channel_mapping,
            } => {
                if *family < 2 {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: *family,
                        reason: "Extended variant requires family >= 2".to_owned(),
                    });
                }
                // Note: RFC 8486 Family 3 (Projection Ambisonics) carries a demixing matrix after the mapping
                // table; here `channel_mapping` holds the `2 * (N + M)` matrix bytes or `C` mapping bytes.
                if *family == 3 {
                    validate_stream_counts(*family, *stream_count, *coupled_count)?;
                    return Ok(());
                }
                validate_mapping_table(
                    *family,
                    output_channel_count,
                    *stream_count,
                    *coupled_count,
                    channel_mapping,
                )
            }
        }
    }

    pub(crate) fn decode_table<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        family: u8,
        output_channel_count: u8,
    ) -> OpusCodecResult<Self> {
        if family == 0 {
            let m = Self::Family0;
            m.validate(output_channel_count)?;
            return Ok(m);
        }
        let stream_count = reader.read_u8()?;
        let coupled_count = reader.read_u8()?;
        let channel_mapping = if family == 3 {
            reader.read_remaining_vec()
        } else {
            reader.read_vec(output_channel_count as usize)?
        };
        let parsed = if family == 1 {
            Self::Family1 {
                stream_count,
                coupled_count,
                channel_mapping,
            }
        } else {
            Self::Extended {
                family,
                stream_count,
                coupled_count,
                channel_mapping,
            }
        };
        parsed.validate(output_channel_count)?;
        Ok(parsed)
    }

    pub(crate) fn encode_table(&self, writer: &mut ByteWriter<'_>) {
        match self {
            Self::Family0 => {}
            Self::Family1 {
                stream_count,
                coupled_count,
                channel_mapping,
            }
            | Self::Extended {
                stream_count,
                coupled_count,
                channel_mapping,
                ..
            } => {
                writer.write_u8(*stream_count);
                writer.write_u8(*coupled_count);
                writer.write_slice(channel_mapping);
            }
        }
    }

    #[inline]
    pub(crate) fn table_encoded_len(&self) -> usize {
        match self {
            Self::Family0 => 0,
            Self::Family1 {
                channel_mapping, ..
            }
            | Self::Extended {
                channel_mapping, ..
            } => 2 + channel_mapping.len(),
        }
    }
}

fn validate_stream_counts(family: u8, stream_count: u8, coupled_count: u8) -> OpusCodecResult<u16> {
    if stream_count == 0 {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: "stream_count must be >= 1".to_owned(),
        });
    }
    if coupled_count > stream_count {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!("coupled_count ({coupled_count}) > stream_count ({stream_count})"),
        });
    }
    let total_decoded = u16::from(stream_count) + u16::from(coupled_count);
    if total_decoded > 255 {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!("stream_count + coupled_count ({total_decoded}) > 255"),
        });
    }
    Ok(total_decoded)
}

fn validate_mapping_table(
    family: u8,
    output_channel_count: u8,
    stream_count: u8,
    coupled_count: u8,
    channel_mapping: &[u8],
) -> OpusCodecResult<()> {
    let total_decoded = validate_stream_counts(family, stream_count, coupled_count)? as u8;
    if channel_mapping.len() != output_channel_count as usize {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!(
                "channel_mapping length ({}) != output_channel_count ({output_channel_count})",
                channel_mapping.len()
            ),
        });
    }
    for &idx in channel_mapping {
        if idx != 255 && idx >= total_decoded {
            return Err(OpusCodecError::InvalidChannelMapping {
                family,
                reason: format!(
                    "channel mapping index {idx} >= decoded stream channels {total_decoded}"
                ),
            });
        }
    }
    Ok(())
}

/// RFC 7845 §5.1 Opus Identification Header (`OpusHead`).
///
/// Used across Ogg Opus, Matroska/WebM `CodecPrivate`, WebCodecs `AudioDecoderConfig.description`,
/// MoQ LOC / MSF `initData`, and Enhanced RTMP/FLV v2 (`AudioFourCC::OPUS` `SequenceStart`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OpusHead {
    /// Encapsulation version (`1`, upper 4 major-version bits must be `0`).
    pub version: u8,
    /// Output channel count (`1..=255`).
    pub output_channel_count: u8,
    /// Number of samples (at 48 kHz) to discard from decoder output at startup.
    pub pre_skip: u16,
    /// Informational original input sample rate in Hz (e.g. `48_000`, or `0` if unspecified).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB (`0` for unity gain).
    pub output_gain: i16,
    /// Channel mapping family and optional multistream mapping table.
    pub channel_mapping: OpusChannelMapping,
}

impl Default for OpusHead {
    fn default() -> Self {
        Self::stereo_48k(DEFAULT_OPUS_PRE_SKIP)
    }
}

impl OpusHead {
    pub const MIN_LEN: usize = 19;

    pub const fn mono_48k(pre_skip: u16) -> Self {
        Self {
            version: OPUS_HEAD_VERSION,
            output_channel_count: 1,
            pre_skip,
            input_sample_rate: 48_000,
            output_gain: 0,
            channel_mapping: OpusChannelMapping::Family0,
        }
    }

    pub const fn stereo_48k(pre_skip: u16) -> Self {
        Self {
            version: OPUS_HEAD_VERSION,
            output_channel_count: 2,
            pre_skip,
            input_sample_rate: 48_000,
            output_gain: 0,
            channel_mapping: OpusChannelMapping::Family0,
        }
    }

    /// Construct a standard Family 0 (`1..=2`ch) or Family 1 Vorbis surround (`3..=8`ch) `OpusHead`.
    pub fn with_channels_and_sample_rate(
        channels: u8,
        input_sample_rate: u32,
        pre_skip: u16,
    ) -> OpusCodecResult<Self> {
        let channel_mapping = match channels {
            0 => return Err(OpusCodecError::InvalidChannelCount(0)),
            1 | 2 => OpusChannelMapping::Family0,
            // Canonical RFC 7845 §5.1.1.2 Vorbis surround layouts:
            3 => OpusChannelMapping::Family1 {
                stream_count: 2,
                coupled_count: 1,
                channel_mapping: vec![0, 2, 1],
            },
            4 => OpusChannelMapping::Family1 {
                stream_count: 2,
                coupled_count: 2,
                channel_mapping: vec![0, 1, 2, 3],
            },
            5 => OpusChannelMapping::Family1 {
                stream_count: 3,
                coupled_count: 2,
                channel_mapping: vec![0, 4, 1, 2, 3],
            },
            6 => OpusChannelMapping::Family1 {
                stream_count: 4,
                coupled_count: 2,
                channel_mapping: vec![0, 4, 1, 2, 3, 5],
            },
            7 => OpusChannelMapping::Family1 {
                stream_count: 5,
                coupled_count: 2,
                channel_mapping: vec![0, 4, 1, 2, 3, 5, 6],
            },
            8 => OpusChannelMapping::Family1 {
                stream_count: 5,
                coupled_count: 3,
                channel_mapping: vec![0, 6, 1, 2, 3, 4, 5, 7],
            },
            n => OpusChannelMapping::Extended {
                family: 255,
                stream_count: n,
                coupled_count: 0,
                channel_mapping: (0..n).collect(),
            },
        };
        let head = Self {
            version: OPUS_HEAD_VERSION,
            output_channel_count: channels,
            pre_skip,
            input_sample_rate,
            output_gain: 0,
            channel_mapping,
        };
        head.validate()?;
        Ok(head)
    }

    pub fn validate(&self) -> OpusCodecResult<()> {
        // RFC 7845 §5.1.1: major version (high nibble) MUST be 0 (versions 0..=15 accepted, 1 written).
        if (self.version >> 4) != 0 {
            return Err(OpusCodecError::UnsupportedVersion(self.version));
        }
        self.channel_mapping.validate(self.output_channel_count)
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::MIN_LEN + self.channel_mapping.table_encoded_len()
    }
}

impl WireDecode for OpusHead {
    type Error = OpusCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let magic = reader.read_array::<8>()?;
        if &magic != OPUS_HEAD_MAGIC {
            return Err(OpusCodecError::InvalidMagicSignature {
                expected: "OpusHead",
            });
        }
        let version = reader.read_u8()?;
        if (version >> 4) != 0 {
            return Err(OpusCodecError::UnsupportedVersion(version));
        }
        let output_channel_count = reader.read_u8()?;
        let pre_skip = reader.read_u16_le()?;
        let input_sample_rate = reader.read_u32_le()?;
        let output_gain = reader.read_i16_le()?;
        let mapping_family = reader.read_u8()?;
        let channel_mapping =
            OpusChannelMapping::decode_table(reader, mapping_family, output_channel_count)?;

        let head = Self {
            version,
            output_channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            channel_mapping,
        };
        head.validate()?;
        Ok(head)
    }
}

impl WireEncode for OpusHead {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.write_slice(OPUS_HEAD_MAGIC);
        writer.write_u8(self.version);
        writer.write_u8(self.output_channel_count);
        writer.write_u16_le(self.pre_skip);
        writer.write_u32_le(self.input_sample_rate);
        writer.write_i16_le(self.output_gain);
        writer.write_u8(self.channel_mapping.family());
        self.channel_mapping.encode_table(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
