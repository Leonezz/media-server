use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::{
            AvMultiTrackType,
            ex_video::ex_video_header::{
                ExVideoTagHeader, VideoFourCC, VideoPacketModExType, VideoPacketType,
            },
        },
        video_tag_header::FrameTypeFLV,
    },
};

impl WireEncode for ExVideoTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| self.encode_fields(writer))
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len().unwrap_or(8)
    }
}

impl ExVideoTagHeader {
    fn encode_fields(&self, writer: &mut ByteWriter<'_>) -> Result<(), FLVError> {
        if self.packet_type == VideoPacketType::CodedFramesX
            && self
                .tracks
                .values()
                .any(|t| t.composition_time.unwrap_or(0) != 0)
        {
            return Err(FLVError::InconsistentHeader(
                "CodedFramesX implies zero composition time".to_owned(),
            ));
        }
        let base_packet_type = if self.track_type.is_some() {
            VideoPacketType::Multitrack
        } else {
            self.packet_type
        };
        let frame_bits = (u8::from(self.frame_type) & 0b111) << 4;

        if let Some(ts_nano) = self.packet_mod_ex.timestamp_nano {
            let first_byte =
                Self::IS_EX_HEADER_BIT | frame_bits | (u8::from(VideoPacketType::ModEx) & 0x0F);
            writer.write_u8(first_byte);
            // ModEx data size minus 1: 3-byte u24_be nanosecond offset => `2`
            writer.write_u8(2);
            writer.write_u24_be(ts_nano)?;
            let mod_ex_tail = (u8::from(VideoPacketModExType::TimestampOffsetNano) << 4)
                | (u8::from(base_packet_type) & 0x0F);
            writer.write_u8(mod_ex_tail);
        } else {
            let first_byte =
                Self::IS_EX_HEADER_BIT | frame_bits | (u8::from(base_packet_type) & 0x0F);
            writer.write_u8(first_byte);
        }

        if self.packet_type != VideoPacketType::Metadata
            && self.frame_type == FrameTypeFLV::CommandFrame
        {
            let cmd = self.video_command.ok_or_else(|| {
                FLVError::InconsistentHeader(
                    "ExVideoTagHeader CommandFrame requires video_command".to_owned(),
                )
            })?;
            writer.write_u8(u8::from(cmd));
            return Ok(());
        }

        match self.track_type {
            None => {
                let track = self.tracks.get(&0).ok_or_else(|| {
                    FLVError::InconsistentHeader(
                        "ExVideoTagHeader single-track mode requires track_id 0".to_owned(),
                    )
                })?;
                writer.write_u32_be(u32::from(track.codec));
                if self.packet_type == VideoPacketType::CodedFrames
                    && matches!(track.codec, VideoFourCC::AVC | VideoFourCC::HEVC)
                {
                    writer.write_i24_be(track.composition_time.unwrap_or(0))?;
                }
            }
            Some(AvMultiTrackType::OneTrack) => {
                if self.tracks.len() != 1 {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader OneTrack mode requires exactly 1 track".to_owned(),
                    ));
                }
                let (&track_id, track) = self.tracks.iter().next().unwrap();
                let mt_byte = (u8::from(AvMultiTrackType::OneTrack) << 4)
                    | (u8::from(self.packet_type) & 0x0F);
                writer.write_u8(mt_byte);
                writer.write_u32_be(u32::from(track.codec));
                writer.write_u8(track_id);
                if self.packet_type == VideoPacketType::CodedFrames
                    && matches!(track.codec, VideoFourCC::AVC | VideoFourCC::HEVC)
                {
                    writer.write_i24_be(track.composition_time.unwrap_or(0))?;
                }
            }
            Some(AvMultiTrackType::ManyTracks) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader ManyTracks mode requires at least 1 track".to_owned(),
                    ));
                }
                let mut sorted_ids: Vec<u8> = self.tracks.keys().copied().collect();
                sorted_ids.sort_unstable();
                let shared_codec = self.tracks[&sorted_ids[0]].codec;
                let mt_byte = (u8::from(AvMultiTrackType::ManyTracks) << 4)
                    | (u8::from(self.packet_type) & 0x0F);
                writer.write_u8(mt_byte);
                writer.write_u32_be(u32::from(shared_codec));
                for track_id in sorted_ids {
                    let track = &self.tracks[&track_id];
                    if track.codec != shared_codec {
                        return Err(FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracks requires identical codec across tracks"
                                .to_owned(),
                        ));
                    }
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracks requires per-track payload".to_owned(),
                        )
                    })?;
                    let has_cts = self.packet_type == VideoPacketType::CodedFrames
                        && matches!(track.codec, VideoFourCC::AVC | VideoFourCC::HEVC);
                    let track_size = (payload.len() + if has_cts { 3 } else { 0 }) as u32;
                    writer.write_u8(track_id);
                    writer.write_u24_be(track_size)?;
                    if has_cts {
                        writer.write_i24_be(track.composition_time.unwrap_or(0))?;
                    }
                    writer.write_slice(payload);
                }
            }
            Some(AvMultiTrackType::ManyTracksManyCodecs) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader ManyTracksManyCodecs requires at least 1 track"
                            .to_owned(),
                    ));
                }
                let mut sorted_ids: Vec<u8> = self.tracks.keys().copied().collect();
                sorted_ids.sort_unstable();
                let mt_byte = (u8::from(AvMultiTrackType::ManyTracksManyCodecs) << 4)
                    | (u8::from(self.packet_type) & 0x0F);
                writer.write_u8(mt_byte);
                for track_id in sorted_ids {
                    let track = &self.tracks[&track_id];
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracksManyCodecs requires per-track payload"
                                .to_owned(),
                        )
                    })?;
                    let has_cts = self.packet_type == VideoPacketType::CodedFrames
                        && matches!(track.codec, VideoFourCC::AVC | VideoFourCC::HEVC);
                    let track_size = (payload.len() + if has_cts { 3 } else { 0 }) as u32;
                    writer.write_u32_be(u32::from(track.codec));
                    writer.write_u8(track_id);
                    writer.write_u24_be(track_size)?;
                    if has_cts {
                        writer.write_i24_be(track.composition_time.unwrap_or(0))?;
                    }
                    writer.write_slice(payload);
                }
            }
        }
        Ok(())
    }
}

#[test]
fn enhanced_video_errors_roll_back_the_entire_header() {
    use tokio_util::bytes::BytesMut;
    let mut bytes = BytesMut::from(&b"prefix"[..]);
    let mut header = ExVideoTagHeader::single_track(
        FrameTypeFLV::KeyFrame,
        VideoPacketType::CodedFrames,
        VideoFourCC::HEVC,
        Some(1 << 23),
        Some(1),
    );
    assert!(header.encode(&mut ByteWriter::new(&mut bytes)).is_err());
    assert_eq!(bytes.as_ref(), b"prefix");
    header.packet_type = VideoPacketType::CodedFramesX;
    assert!(header.encode(&mut ByteWriter::new(&mut bytes)).is_err());
    assert_eq!(bytes.as_ref(), b"prefix");
}
