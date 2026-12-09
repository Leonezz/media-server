use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecodeWith, WireInspectWith,
};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::{
            AvMultiTrackType,
            ex_video::ex_video_header::{
                VideoFourCC, VideoModEx, VideoPacketModExType, VideoPacketType, VideoTrackInfo,
            },
        },
        video_tag_header::{FrameTypeFLV, VideoCommand},
    },
};

use super::ex_video_header::ExVideoTagHeader;

impl WireInspectWith<u8> for ExVideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, header: u8) -> Result<Self, Self::Error> {
        let f = &Self::F;
        assert!(((header >> 7) & 0b1) == 0b1);
        let video_frame_type: FrameTypeFLV = ((header >> 4) & 0b111).try_into()?;
        let mut video_packet_type: VideoPacketType = (header & 0b1111).try_into()?;
        let mut timestamp_nano = None;
        while video_packet_type == VideoPacketType::ModEx {
            let mut mod_ex_data_size: usize = cursor.u8(f.mod_ex_data_size)? as usize + 1;
            if mod_ex_data_size == 256 {
                mod_ex_data_size = cursor.u16_be(f.mod_ex_data_size)? as usize + 1;
            }
            let mod_ex_data = cursor.sub_bytes(f.mod_ex_data_size, mod_ex_data_size, |sub| {
                Ok::<_, FLVError>(sub.remaining_bytes(f.mod_ex_data))
            })?;

            let byte = cursor.u8(f.packet_type)?;
            let video_packet_mod_ex_type: VideoPacketModExType =
                ((byte >> 4) & 0b1111).try_into()?;
            video_packet_type = (byte & 0b1111).try_into()?;

            if video_packet_mod_ex_type == VideoPacketModExType::TimestampOffsetNano {
                let mut mod_ex_reader = ByteReader::new(mod_ex_data);
                let nano = mod_ex_reader.read_u24_be()?;
                cursor.computed(f.timestamp_nano, || (SyntaxValue::UInt(nano as u64), None));
                timestamp_nano = Some(nano);
            }
        }

        let mut video_command: Option<VideoCommand> = None;
        let mut video_multi_track_type: Option<AvMultiTrackType> = None;
        let mut video_four_cc: VideoFourCC = VideoFourCC::HEVC;

        if video_packet_type != VideoPacketType::Metadata
            && video_frame_type == FrameTypeFLV::CommandFrame
        {
            video_command = Some(cursor.try_map_u8(f.video_command, VideoCommand::try_from)?);
            return Ok(ExVideoTagHeader {
                packet_type: video_packet_type,
                frame_type: video_frame_type,
                packet_mod_ex: VideoModEx { timestamp_nano },
                track_type: None,
                video_command,
                tracks: HashMap::new(),
            });
        } else if video_packet_type == VideoPacketType::Multitrack {
            let mtt = cursor.try_map_u8(f.track_type, |byte| {
                let mtt: AvMultiTrackType = ((byte >> 4) & 0b1111).try_into()?;
                let pkt: VideoPacketType = (byte & 0b1111).try_into()?;
                if pkt == VideoPacketType::Multitrack {
                    return Err(FLVError::UnknownVideoPacketType(pkt.into()));
                }
                video_packet_type = pkt;
                Ok::<_, FLVError>(mtt)
            })?;
            video_multi_track_type = Some(mtt);

            if mtt != AvMultiTrackType::ManyTracksManyCodecs {
                video_four_cc = cursor.try_map_u32_be(f.four_cc, VideoFourCC::try_from)?;
            }
        } else {
            video_four_cc = cursor.try_map_u32_be(f.four_cc, VideoFourCC::try_from)?;
        }

        let mut tracks: HashMap<u8, VideoTrackInfo> = HashMap::new();

        loop {
            if !tracks.is_empty() && !cursor.has_remaining() {
                break;
            }
            match video_multi_track_type {
                None => {
                    let mut composition_time = None;
                    if video_packet_type == VideoPacketType::CodedFrames
                        && (video_four_cc == VideoFourCC::AVC || video_four_cc == VideoFourCC::HEVC)
                    {
                        composition_time = Some(cursor.u24_be(f.composition_time)?);
                    }
                    tracks.insert(
                        0,
                        VideoTrackInfo {
                            codec: video_four_cc,
                            composition_time,
                            payload: None,
                        },
                    );
                    break;
                }
                Some(AvMultiTrackType::OneTrack) => {
                    let id = cursor.u8(f.track_id)?;
                    let mut composition_time = None;
                    if video_packet_type == VideoPacketType::CodedFrames
                        && (video_four_cc == VideoFourCC::AVC || video_four_cc == VideoFourCC::HEVC)
                    {
                        composition_time = Some(cursor.u24_be(f.composition_time)?);
                    }
                    tracks.insert(
                        id,
                        VideoTrackInfo {
                            codec: video_four_cc,
                            composition_time,
                            payload: None,
                        },
                    );
                    break;
                }
                Some(multi_track_type) => {
                    if multi_track_type == AvMultiTrackType::ManyTracksManyCodecs {
                        video_four_cc = cursor.try_map_u32_be(f.four_cc, VideoFourCC::try_from)?;
                    }
                    let id = cursor.u8(f.track_id)?;
                    let size = cursor.u24_be(f.track_data_size)? as usize;
                    let (composition_time, payload) =
                        cursor.sub_bytes(f.track_data_size, size, |sub| {
                            let mut composition_time = None;
                            if video_packet_type == VideoPacketType::CodedFrames
                                && (video_four_cc == VideoFourCC::AVC
                                    || video_four_cc == VideoFourCC::HEVC)
                            {
                                composition_time = Some(sub.u24_be(f.composition_time)?);
                            }
                            let payload = Some(sub.remaining_bytes(f.track_payload));
                            Ok::<_, FLVError>((composition_time, payload))
                        })?;
                    tracks.insert(
                        id,
                        VideoTrackInfo {
                            codec: video_four_cc,
                            composition_time,
                            payload,
                        },
                    );
                }
            }
        }
        Ok(ExVideoTagHeader {
            packet_type: video_packet_type,
            frame_type: video_frame_type,
            packet_mod_ex: VideoModEx { timestamp_nano },
            track_type: video_multi_track_type,
            video_command,
            tracks,
        })
    }
}

impl WireDecodeWith<u8> for ExVideoTagHeader {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: u8,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}
