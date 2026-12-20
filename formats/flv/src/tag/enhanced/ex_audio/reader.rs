use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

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

impl ExAudioTagHeader {
    fn read_mod_ex<C: ByteCursor>(cursor: &mut C) -> Result<(u32, AudioPacketType), FLVError> {
        let f = &Self::F;
        // The type follows the data. TimestampOffsetNano is the only supported
        // modifier and its payload is exactly one UI24, in either size encoding.
        let extended = cursor.try_map_u8(f.mod_ex_data_size, |raw| match raw {
            2 => Ok(false),
            0xff => Ok(true),
            _ => Err(FLVError::InvalidAudioTimestampOffsetSize(
                usize::from(raw) + 1,
            )),
        })?;
        if extended {
            cursor.try_map_u16_be(f.mod_ex_data_size_extended, |raw| match raw {
                2 => Ok(()),
                _ => Err(FLVError::InvalidAudioTimestampOffsetSize(
                    usize::from(raw) + 1,
                )),
            })?;
        }
        let nano = cursor.u24_be(f.timestamp_nano)?;
        let packet_type = cursor.msb_fields::<1, _, _, FLVError, _>(f.flags, |b| {
            b.try_map_bits(f.mod_ex_type, 4, |raw| {
                AudioPacketModExType::try_from(raw as u8)
            })?;
            b.try_map_bits(f.packet_type, 4, |raw| AudioPacketType::try_from(raw as u8))
        })?;
        Ok((nano, packet_type))
    }
}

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

        let mut index = 0;
        while audio_packet_type == AudioPacketType::ModEx {
            let (nano, next) = cursor.scope_indexed(f.mod_ex, index, Self::read_mod_ex)?;
            timestamp_nano = Some(nano);
            audio_packet_type = next;
            index += 1;
        }

        if audio_packet_type == AudioPacketType::MultiTrack {
            let (mtt, next) =
                cursor.msb_fields::<1, _, _, FLVError, _>(f.multitrack_flags, |b| {
                    let mtt = b.try_map_bits(f.track_type, 4, |raw| {
                        AvMultiTrackType::try_from(raw as u8)
                    })?;
                    let pkt = b.try_map_bits(f.packet_type, 4, |raw| {
                        let pkt = AudioPacketType::try_from(raw as u8)?;
                        if pkt == AudioPacketType::MultiTrack {
                            return Err(FLVError::UnknownAudioPacketType(pkt.into()));
                        }
                        Ok(pkt)
                    })?;
                    Ok((mtt, pkt))
                })?;
            audio_packet_type = next;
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
                    let (track_id, track) =
                        cursor.scope_indexed(f.track, tracks.len() as u32, |c| {
                            let codec =
                                if multi_track_type == AvMultiTrackType::ManyTracksManyCodecs {
                                    c.try_map_u32_be(f.four_cc, AudioFourCC::try_from)?
                                } else {
                                    audio_four_cc
                                };
                            let id = c.try_map_u8(f.track_id, |id| {
                                if tracks.contains_key(&id) {
                                    return Err(FLVError::DuplicateAudioTrackId(id));
                                }
                                Ok(id)
                            })?;
                            let size = c.u24_be(f.track_data_size)? as usize;
                            let payload = Some(c.bytes(f.track_payload, size)?);
                            Ok::<_, FLVError>((id, AudioTrackInfo { codec, payload }))
                        })?;
                    tracks.insert(track_id, track);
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
