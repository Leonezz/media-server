use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::enhanced::{
        AvMultiTrackType,
        ex_audio::ex_audio_header::{AudioPacketModExType, AudioPacketType, ExAudioTagHeader},
    },
};

use super::ex_audio_body::{
    AudioChannel, AudioChannelOrder, AudioMultichannelConfig, make_channel_masks,
};

impl WireEncode for ExAudioTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let base_packet_type = if self.track_type.is_some() {
            AudioPacketType::MultiTrack
        } else {
            self.packet_type
        };

        if let Some(ts_nano) = self.packet_mod_ex.timestamp_nano {
            let first_byte = (Self::SOUND_FORMAT_EX_HEADER << 4) | u8::from(AudioPacketType::ModEx);
            writer.write_u8(first_byte);
            // ModEx data size minus 1: 3-byte u24_be nanosecond offset => `2`
            writer.write_u8(2);
            writer.write_u24_be(ts_nano)?;
            let mod_ex_tail = (u8::from(AudioPacketModExType::TimestampOffsetNano) << 4)
                | (u8::from(base_packet_type) & 0x0F);
            writer.write_u8(mod_ex_tail);
        } else {
            let first_byte =
                (Self::SOUND_FORMAT_EX_HEADER << 4) | (u8::from(base_packet_type) & 0x0F);
            writer.write_u8(first_byte);
        }

        match self.track_type {
            None => {
                let track = self.tracks.get(&0).ok_or_else(|| {
                    FLVError::InconsistentHeader(
                        "ExAudioTagHeader single-track mode requires track_id 0".to_owned(),
                    )
                })?;
                writer.write_u32_be(u32::from(track.codec));
            }
            Some(AvMultiTrackType::OneTrack) => {
                if self.tracks.len() != 1 {
                    return Err(FLVError::InconsistentHeader(
                        "ExAudioTagHeader OneTrack mode requires exactly 1 track".to_owned(),
                    ));
                }
                let (&track_id, track) = self.tracks.iter().next().unwrap();
                let mt_byte = (u8::from(AvMultiTrackType::OneTrack) << 4)
                    | (u8::from(self.packet_type) & 0x0F);
                writer.write_u8(mt_byte);
                writer.write_u32_be(u32::from(track.codec));
                writer.write_u8(track_id);
            }
            Some(other) => {
                return Err(FLVError::InconsistentHeader(format!(
                    "ExAudioTagHeader multi-track mode {:?} requires per-track payload framing",
                    other
                )));
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len().unwrap_or(5)
    }
}

impl WireEncode for AudioMultichannelConfig {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.channel_order.into());
        writer.write_u8(self.channel_mapping.len() as u8);
        match self.channel_order {
            AudioChannelOrder::Unspecified => {}
            AudioChannelOrder::Custom => {
                for v in &self.channel_mapping {
                    writer.write_u8(<AudioChannel as Into<u8>>::into(*v));
                }
            }
            AudioChannelOrder::Native => {
                let mask = make_channel_masks(&self.channel_mapping);
                writer.write_u32_be(mask);
            }
        }
        Ok(())
    }
}
