use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecode, WireDecodeWith, WireInspect,
    WireInspectWith, WireSchema,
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
        AudioChannel, AudioChannelOrder, AudioMultichannelConfig, read_channels_from_mask,
    },
    ex_audio_header::{AudioModEx, ExAudioTagHeader},
};

#[derive(WireSchema)]
#[wire(name = "ex_audio_tag_header")]
#[wire_transient(packet_type)]
#[wire_transient(mod_ex_data_size)]
#[wire_transient(mod_ex_data)]
#[wire_computed(timestamp_nano)]
#[wire_transient(multi_track_type)]
#[wire_transient(four_cc, fourcc)]
#[wire_transient(track_id)]
#[wire_transient(track_data_size)]
#[wire_transient(track_payload)]
struct ExAudioTagHeaderSchema;

impl WireInspectWith<u8> for ExAudioTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &ExAudioTagHeaderSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, header: u8) -> Result<Self, Self::Error> {
        let f = &ExAudioTagHeaderSchema::F;
        let mut audio_packet_type: AudioPacketType = (header & 0b1111).try_into()?;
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
            let mtt = cursor.try_map_u8(f.multi_track_type, |byte| {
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
            match audio_multi_track_type {
                None => {
                    tracks.insert(
                        0,
                        AudioTrackInfo {
                            codec: audio_four_cc,
                        },
                    );
                    break;
                }
                Some(multi_track_type) => {
                    if multi_track_type == AvMultiTrackType::ManyTracksManyCodecs {
                        audio_four_cc = cursor.try_map_u32_be(f.four_cc, AudioFourCC::try_from)?;
                    }

                    let track_id = cursor.u8(f.track_id)?;
                    tracks.insert(
                        track_id,
                        AudioTrackInfo {
                            codec: audio_four_cc,
                        },
                    );
                    if multi_track_type != AvMultiTrackType::OneTrack {
                        let track_data_size = cursor.u24_be(f.track_data_size)? as usize;
                        cursor.advance(f.track_payload, track_data_size)?;
                    } else {
                        break;
                    }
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

impl WireDecodeWith<u8> for ExAudioTagHeader {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: u8,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

#[derive(WireSchema)]
#[wire(name = "audio_multichannel_config")]
#[wire_transient(channel_order)]
#[wire_transient(channel_count)]
#[wire_transient(channel_mask, hex)]
#[wire_transient(channel_mapping)]
struct AudioMultichannelConfigSchema;

impl WireInspect for AudioMultichannelConfig {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &AudioMultichannelConfigSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &AudioMultichannelConfigSchema::F;
        let audio_channel_order =
            cursor.try_map_u8(f.channel_order, AudioChannelOrder::try_from)?;
        let channel_cnt = cursor.u8(f.channel_count)? as usize;
        let mapping = match audio_channel_order {
            AudioChannelOrder::Unspecified => vec![AudioChannel::Unknown; channel_cnt],
            AudioChannelOrder::Native => {
                let channel_mask = cursor.u32_be(f.channel_mask)?;
                read_channels_from_mask(channel_mask)
            }
            AudioChannelOrder::Custom => {
                let channels = cursor.bytes(f.channel_mapping, channel_cnt)?;
                let mut channel_mapping = Vec::with_capacity(channel_cnt);
                for v in channels {
                    channel_mapping.push(v.try_into()?);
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
