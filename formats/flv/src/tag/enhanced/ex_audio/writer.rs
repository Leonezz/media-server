use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::enhanced::{
        AvMultiTrackType,
        ex_audio::ex_audio_header::{AudioPacketModExType, AudioPacketType, ExAudioTagHeader},
    },
};

use super::ex_audio_body::{
    AUDIO_CHANNEL_INDEXES, AudioChannel, AudioChannelOrder, AudioMultichannelConfig,
    make_channel_masks,
};

impl WireEncode for ExAudioTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| self.write_header(writer))
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len().unwrap_or(5)
    }
}

impl ExAudioTagHeader {
    fn write_header(&self, writer: &mut ByteWriter<'_>) -> Result<(), FLVError> {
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
            Some(AvMultiTrackType::ManyTracks) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExAudioTagHeader ManyTracks mode requires at least 1 track".to_owned(),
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
                            "ExAudioTagHeader ManyTracks requires identical codec across tracks"
                                .to_owned(),
                        ));
                    }
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExAudioTagHeader ManyTracks requires per-track payload".to_owned(),
                        )
                    })?;
                    writer.write_u8(track_id);
                    writer.write_u24_be(payload.len() as u32)?;
                    writer.write_slice(payload);
                }
            }
            Some(AvMultiTrackType::ManyTracksManyCodecs) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExAudioTagHeader ManyTracksManyCodecs requires at least 1 track"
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
                            "ExAudioTagHeader ManyTracksManyCodecs requires per-track payload"
                                .to_owned(),
                        )
                    })?;
                    writer.write_u32_be(u32::from(track.codec));
                    writer.write_u8(track_id);
                    writer.write_u24_be(payload.len() as u32)?;
                    writer.write_slice(payload);
                }
            }
        }
        Ok(())
    }
}

impl WireEncode for AudioMultichannelConfig {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = self
            .channel_order
            .checked_count(self.channel_mapping.len())?;
        let order = self.channel_order.into();
        writer.transaction(|w| {
            w.write_u8(order);
            w.write_u8(count);
            for (index, &speaker) in self.channel_mapping.iter().enumerate() {
                let channel = u8::from(speaker);
                let invalid = || FLVError::InvalidChannelMapping {
                    order,
                    index,
                    channel,
                };
                match self.channel_order {
                    AudioChannelOrder::Unspecified if speaker != AudioChannel::Unknown => {
                        return Err(invalid());
                    }
                    AudioChannelOrder::Unspecified => {}
                    AudioChannelOrder::Custom => w.write_u8(channel),
                    AudioChannelOrder::Native => {
                        if channel as usize >= AUDIO_CHANNEL_INDEXES.len()
                            || (index > 0 && u8::from(self.channel_mapping[index - 1]) >= channel)
                        {
                            return Err(invalid());
                        }
                    }
                }
            }
            if self.channel_order == AudioChannelOrder::Native {
                w.write_u32_be(make_channel_masks(&self.channel_mapping));
            }
            Ok(())
        })
    }
}
