use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::audio::{
    AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
    SampleFormat, SampleRate,
};
use codec_opus::{head::OpusHead, toc::OpusToc};
use flv_formats::tag::{
    audio_tag_header::AudioTagHeader, audio_tag_header_info::AudioTagHeaderWithoutMultiTrack,
    enhanced::ex_audio::ex_audio_header::AudioPacketType,
};
use media_core::MediaFrame;
use smallvec::{SmallVec, smallvec};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, find_source, frame};

use super::{FlvDemuxState, timestamp_ns};
use crate::errors::{FlvAdapterError, FlvAdapterResult};

impl FlvDemuxState {
    pub(super) fn decode_audio(
        &mut self,
        dts_ms: u32,
        header: AudioTagHeader,
        body: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let (track_id, info, payload) = match header {
            AudioTagHeader::Legacy(legacy) => {
                // FFmpeg can emit AF 00 before the ADTS filter supplies the ASC.
                // Keep the raw tag on the tap without replacing the current config.
                if legacy.is_aac() && legacy.is_aac_sequence_header() && body.is_empty() {
                    return Ok(SmallVec::new());
                }
                (0, AudioTagHeaderWithoutMultiTrack::from(&legacy), body)
            }
            AudioTagHeader::Enhanced(ex) => {
                if ex.tracks.len() != 1 {
                    return Err(FlvAdapterError::MultipleTracks("audio"));
                }
                let info = AudioTagHeaderWithoutMultiTrack::try_from(&ex)?;
                let (id, track) = ex.tracks.into_iter().next().expect("one track");
                (id, info, track.payload.unwrap_or(body))
            }
        };
        if self.audio_track.is_some_and(|id| id != track_id) {
            return Err(FlvAdapterError::MultipleTracks("audio"));
        }
        if info.packet_type == AudioPacketType::MultichannelConfig
            || (info.packet_type == AudioPacketType::SequenceEnd && payload.is_empty())
        {
            return Ok(SmallVec::new());
        }

        let timestamp_nano = timestamp_ns(dts_ms, info.timestamp_nano);
        let frame = if info.is_sequence_header() {
            let (audio_format, config) = decode_config(info.codec_id, payload).ctx(
                FlvAdapterError::DecodeAudioConfig,
                |err| {
                    frame!(
                        "flv.decode_audio_config",
                        track_id,
                        dts_ms,
                        codec = info.codec_id.get_codec_name()
                    )
                    .with_reason(match err {
                        FlvAdapterError::AacCodec(error) => error.diagnostic(),
                        _ => find_source::<wire_codec::WireCodecError>(err)
                            .and_then(Diagnostic::diagnostic),
                    })
                },
            )?;
            self.audio_format = Some((info.codec_id, audio_format));
            MediaFrame::AudioConfig {
                timestamp_nano,
                audio_format,
                config: Box::new(config),
            }
        } else {
            let format = self.frame_format(&info, &payload);
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    info.codec_id,
                    info.packet_type.try_into()?,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    timestamp_nano,
                ),
                payload,
            }
        };
        self.audio_track = Some(track_id);
        Ok(smallvec![frame])
    }

    fn frame_format(&self, info: &AudioTagHeaderWithoutMultiTrack, payload: &[u8]) -> AudioFormat {
        // The sequence header overrides the placeholder flags in legacy AAC tags.
        let mut format = match (self.audio_format, info.legacy_info) {
            (Some((codec, format)), _) if codec == info.codec_id => format,
            (_, Some(legacy)) => AudioFormat {
                sample_rate: legacy.sound_rate.into(),
                sample_format: legacy.sound_size.into(),
                channels: legacy.sound_type.into(),
            },
            _ => AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
        };
        if info.codec_id == AudioCodecCommon::OPUS
            && let Some(&toc) = payload.first()
        {
            format.channels = ChannelLayout::from_count(OpusToc::from_byte(toc).channels().get());
        }
        format
    }
}

fn decode_config(
    codec_id: AudioCodecCommon,
    body: Bytes,
) -> FlvAdapterResult<(AudioFormat, AudioConfig)> {
    let (audio_format, audio_config) = match codec_id {
        AudioCodecCommon::AAC => {
            let asc = AudioSpecificConfig::parse(&body)?;
            let fmt = AudioFormat::try_from(&asc)?;
            (fmt, AudioConfig::from(asc))
        }
        AudioCodecCommon::OPUS => {
            let head = OpusHead::decode_exact(body)?;
            let cfg = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
            let fmt = cfg.audio_format()?;
            (fmt, cfg)
        }
        other => {
            return Err(FlvAdapterError::RemuxFailed(format!(
                "unsupported audio sequence start codec in flv: {:?}",
                other
            )));
        }
    };
    Ok((audio_format, audio_config))
}
