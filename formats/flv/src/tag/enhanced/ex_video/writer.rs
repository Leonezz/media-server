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

        let track = match self.track_type {
            None => {
                let track = self.tracks.get(&0).ok_or_else(|| {
                    FLVError::InconsistentHeader(
                        "ExVideoTagHeader single-track mode requires track_id 0".to_owned(),
                    )
                })?;
                writer.write_u32_be(u32::from(track.codec));
                track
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
                track
            }
            Some(other) => {
                return Err(FLVError::InconsistentHeader(format!(
                    "ExVideoTagHeader multi-track mode {:?} requires per-track payload framing",
                    other
                )));
            }
        };

        if self.packet_type == VideoPacketType::CodedFrames
            && matches!(track.codec, VideoFourCC::AVC | VideoFourCC::HEVC)
        {
            writer.write_u24_be(track.composition_time.unwrap_or(0))?;
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len().unwrap_or(8)
    }
}
