use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::{
            AvMultiTrackType,
            ex_video::ex_video_header::{ExVideoTagHeader, VideoPacketModExType, VideoPacketType},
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
        let base_packet_type = self.outer_packet_type()?;
        let frame_bits = (u8::from(self.frame_type) & 0b111) << 4;

        // Each following discriminator shares its byte with the preceding modifier type.
        let mut high = Self::IS_EX_HEADER_BIT | frame_bits;
        for (modifier, extra) in self.packet_mod_ex.iter() {
            writer.write_u8(high | u8::from(VideoPacketType::ModEx));
            // Only the decoder can supply extra data and its matching size form.
            let size_minus_one = modifier.data_len() - 1;
            if modifier.extended_size {
                writer.write_u8(u8::MAX);
                writer.write_u16_be(size_minus_one as u16);
            } else {
                writer.write_u8(size_minus_one as u8);
            }
            writer.write_u24_be(modifier.timestamp_nano())?;
            writer.write_slice(extra);
            high = u8::from(VideoPacketModExType::TimestampOffsetNano) << 4;
        }
        writer.write_u8(high | u8::from(base_packet_type));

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
                if self.packet_type.has_composition_time(track.codec) {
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
                if self.packet_type.has_composition_time(track.codec) {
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
                    let has_cts = self.packet_type.has_composition_time(track.codec);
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
                    let has_cts = self.packet_type.has_composition_time(track.codec);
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
    use super::ex_video_header::VideoFourCC;
    use bytes::BytesMut;
    let mut bytes = BytesMut::from(&b"prefix"[..]);
    let mut header = ExVideoTagHeader::try_single_track(
        FrameTypeFLV::KeyFrame,
        VideoPacketType::CodedFrames,
        VideoFourCC::HEVC,
        Some(1 << 23),
        Some(1),
    )
    .unwrap();
    assert!(header.encode(&mut ByteWriter::new(&mut bytes)).is_err());
    assert_eq!(bytes.as_ref(), b"prefix");
    header.packet_type = VideoPacketType::CodedFramesX;
    assert!(header.encode(&mut ByteWriter::new(&mut bytes)).is_err());
    assert_eq!(bytes.as_ref(), b"prefix");
}
