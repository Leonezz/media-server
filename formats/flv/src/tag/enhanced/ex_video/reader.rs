use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecodeWith, WireInspectWith, WireSchema,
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

#[derive(WireSchema)]
#[wire(name = "ex_video_tag_header")]
#[wire_transient(packet_type)]
#[wire_transient(mod_ex_data_size)]
#[wire_transient(mod_ex_data)]
#[wire_computed(timestamp_nano)]
#[wire_transient(video_command)]
#[wire_transient(multi_track_type)]
#[wire_transient(four_cc, fourcc)]
#[wire_transient(track_id)]
#[wire_transient(track_data_size)]
#[wire_transient(track_payload)]
#[wire_transient(composition_time)]
struct ExVideoTagHeaderSchema;

impl WireInspectWith<u8> for ExVideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &ExVideoTagHeaderSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, header: u8) -> Result<Self, Self::Error> {
        let f = &ExVideoTagHeaderSchema::F;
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
        } else if video_packet_type == VideoPacketType::Multitrack {
            let mtt = cursor.try_map_u8(f.multi_track_type, |byte| {
                let mtt: AvMultiTrackType = ((byte >> 4) & 0b1111).try_into()?;
                let pkt: VideoPacketType = (byte & 0b1111).try_into()?;
                assert!(pkt != VideoPacketType::Multitrack);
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
            let (track_id, track_data_size) = match video_multi_track_type {
                None => (0_u8, None),
                Some(multi_track_type) => {
                    if multi_track_type == AvMultiTrackType::ManyTracksManyCodecs {
                        video_four_cc = cursor.try_map_u32_be(f.four_cc, VideoFourCC::try_from)?;
                    }
                    let id = cursor.u8(f.track_id)?;
                    let mut size = None;
                    if multi_track_type != AvMultiTrackType::OneTrack {
                        size = Some(cursor.u24_be(f.track_data_size)? as usize);
                    }
                    (id, size)
                }
            };

            let mut composition_time = None;
            if video_packet_type == VideoPacketType::CodedFrames
                && (video_four_cc == VideoFourCC::AVC || video_four_cc == VideoFourCC::HEVC)
            {
                composition_time = Some(cursor.u24_be(f.composition_time)?);
            }

            tracks.insert(
                track_id,
                VideoTrackInfo {
                    codec: video_four_cc,
                    composition_time,
                },
            );

            match track_data_size {
                None => {
                    break;
                }
                Some(size) => {
                    cursor.advance(f.track_payload, size)?;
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
