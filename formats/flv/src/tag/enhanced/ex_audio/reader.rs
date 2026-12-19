use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecode, WireInspect,
};

use crate::{
    errors::FLVError,
    tag::enhanced::{
        AvMultiTrackType,
        ex_audio::ex_audio_header::{
            AudioFourCC, AudioPacketModExType, AudioPacketType, AudioTrackInfo,
        },
    },
};

use super::{
    ex_audio_body::{
        AUDIO_CHANNEL_INDEXES, AudioChannel, AudioChannelOrder, AudioMultichannelConfig,
    },
    ex_audio_header::{AudioModEx, ExAudioTagHeader},
};

impl WireInspect for ExAudioTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut audio_packet_type = cursor.msb_fields::<1, _, _, FLVError, _>(f.flags, |b| {
            b.try_map_bits(f.sound_format, 4, |raw| {
                if raw as u8 != Self::SOUND_FORMAT_EX_HEADER {
                    return Err(FLVError::UnknownAudioSoundFormat(raw as u8));
                }
                Ok(())
            })?;
            b.try_map_bits(f.packet_type, 4, |raw| AudioPacketType::try_from(raw as u8))
        })?;
        let mut timestamp_nano: Option<u32> = None;
        let mut audio_four_cc: AudioFourCC = AudioFourCC::AAC;
        let mut audio_multi_track_type: Option<AvMultiTrackType> = None;

        while audio_packet_type == AudioPacketType::ModEx {
            let first_size = cursor.u8(f.mod_ex_data_size)? as usize;
            let mut mod_ex_data_size = first_size + 1;
            if mod_ex_data_size == 256 {
                mod_ex_data_size = cursor.u16_be(f.mod_ex_data_size)? as usize + 1;
            }

            let mod_ex_data = cursor.sub_bytes(f.mod_ex_data_size, mod_ex_data_size, |sub| {
                Ok::<_, FLVError>(sub.remaining_bytes(f.mod_ex_data))
            })?;

            let byte = cursor.u8(f.packet_type)?;
            let audio_packet_mod_ex_type: AudioPacketModExType =
                ((byte >> 4) & 0b1111).try_into()?;
            audio_packet_type = (byte & 0b1111).try_into()?;

            match audio_packet_mod_ex_type {
                AudioPacketModExType::TimestampOffsetNano => {
                    let mut mod_ex_reader = ByteReader::new(mod_ex_data);
                    let nano = mod_ex_reader.read_u24_be()?;
                    cursor.computed(f.timestamp_nano, || (SyntaxValue::UInt(nano as u64), None));
                    timestamp_nano = Some(nano);
                }
            }
        }

        if audio_packet_type == AudioPacketType::MultiTrack {
            let mtt = cursor.try_map_u8(f.track_type, |byte| {
                let mtt: AvMultiTrackType = ((byte >> 4) & 0b1111).try_into()?;
                let pkt: AudioPacketType = (byte & 0b1111).try_into()?;
                if pkt == AudioPacketType::MultiTrack {
                    return Err(FLVError::UnknownAudioPacketType(pkt.into()));
                }
                audio_packet_type = pkt;
                Ok(mtt)
            })?;
            audio_multi_track_type = Some(mtt);

            if mtt != AvMultiTrackType::ManyTracksManyCodecs {
                audio_four_cc = cursor.try_map_u32_be(f.four_cc, AudioFourCC::try_from)?;
            }
        } else {
            audio_four_cc = cursor.try_map_u32_be(f.four_cc, AudioFourCC::try_from)?;
        }

        let mut tracks: HashMap<u8, AudioTrackInfo> = HashMap::new();

        loop {
            if !tracks.is_empty() && !cursor.has_remaining() {
                break;
            }
            match audio_multi_track_type {
                None => {
                    tracks.insert(
                        0,
                        AudioTrackInfo {
                            codec: audio_four_cc,
                            payload: None,
                        },
                    );
                    break;
                }
                Some(AvMultiTrackType::OneTrack) => {
                    let track_id = cursor.u8(f.track_id)?;
                    tracks.insert(
                        track_id,
                        AudioTrackInfo {
                            codec: audio_four_cc,
                            payload: None,
                        },
                    );
                    break;
                }
                Some(multi_track_type) => {
                    if multi_track_type == AvMultiTrackType::ManyTracksManyCodecs {
                        audio_four_cc = cursor.try_map_u32_be(f.four_cc, AudioFourCC::try_from)?;
                    }

                    let track_id = cursor.u8(f.track_id)?;
                    let track_data_size = cursor.u24_be(f.track_data_size)? as usize;
                    let payload = Some(cursor.bytes(f.track_payload, track_data_size)?);
                    tracks.insert(
                        track_id,
                        AudioTrackInfo {
                            codec: audio_four_cc,
                            payload,
                        },
                    );
                }
            }
        }
        Ok(Self {
            packet_type: audio_packet_type,
            packet_mod_ex: AudioModEx { timestamp_nano },
            track_type: audio_multi_track_type,
            tracks,
        })
    }
}

impl WireDecode for ExAudioTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl AudioMultichannelConfig {
    fn native_channels(b: &mut impl BitCursor, count: u8) -> Result<Vec<AudioChannel>, FLVError> {
        let f = &Self::F;
        // audioChannelFlags is UI32, with speakers assigned to bits 0..=23.
        // The stream carries the highest-numbered speaker first.
        b.try_map_bits(f.reserved, 8, |v| match v {
            0 => Ok(()),
            _ => Err(FLVError::ReservedChannelFlags(v as u8)),
        })?;
        let mut channels = Vec::with_capacity(count as usize);
        for &speaker in AUDIO_CHANNEL_INDEXES.iter().rev() {
            b.scope_indexed(f.speaker, speaker as u32, |b| {
                b.try_map_bit(f.present, |present| {
                    if present {
                        channels.push(speaker);
                    }
                    Ok::<_, FLVError>(speaker)
                })
            })?;
        }
        if channels.len() != count as usize {
            return Err(FLVError::ChannelCountMismatch {
                declared: count,
                actual: channels.len() as u8,
            });
        }
        channels.reverse();
        Ok(channels)
    }
}

impl WireInspect for AudioMultichannelConfig {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let audio_channel_order =
            cursor.try_map_u8(f.channel_order, AudioChannelOrder::try_from)?;
        let channel_cnt = cursor.try_map_u8(f.channel_count, |raw| {
            audio_channel_order.checked_count(raw as usize)
        })?;
        let mapping = match audio_channel_order {
            AudioChannelOrder::Unspecified => vec![AudioChannel::Unknown; channel_cnt as usize],
            AudioChannelOrder::Native => {
                cursor.msb_bits(f.channel_mask, cursor.remaining().min(4), |b| {
                    Self::native_channels(b, channel_cnt)
                })?
            }
            AudioChannelOrder::Custom => {
                let mut channel_mapping = Vec::with_capacity(channel_cnt as usize);
                for i in 0..channel_cnt {
                    channel_mapping.push(cursor.scope_indexed(f.channel, u32::from(i), |c| {
                        c.try_map_u8(f.channel_mapping, AudioChannel::try_from)
                    })?);
                }
                channel_mapping
            }
        };

        Ok(Self {
            channel_order: audio_channel_order,
            channel_mapping: mapping,
        })
    }
}

impl WireDecode for AudioMultichannelConfig {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
