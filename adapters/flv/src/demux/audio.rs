use std::num::NonZeroU64;

use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::audio::{
    AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
    SampleFormat, SampleRate,
};
use codec_opus::{head::OpusHead, toc::OpusToc};
use flv_formats::tag::{
    audio_tag_header::AudioTagHeader,
    audio_tag_header_info::AudioTagHeaderWithoutMultiTrack,
    enhanced::ex_audio::{
        ex_audio_body::{
            AudioChannelOrder, AudioMultichannelConfig, audio_channel_mask as mask,
            make_channel_masks,
        },
        ex_audio_header::AudioPacketType,
    },
};
use media_core::MediaFrame;
use smallvec::{SmallVec, smallvec};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{FlvDemuxState, timestamp_ns};
use crate::errors::{FlvAdapterError, FlvAdapterResult};

impl FlvDemuxState {
    /// Bounds both demultiplexing and optional per-frame inspection of an audio tag.
    pub const MAX_AUDIO_FRAMES_PER_TAG: usize = 256;

    pub(super) fn decode_audio(
        &mut self,
        dts_ms: u64,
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
        let timestamp_nano = timestamp_ns(dts_ms, info.timestamp_nano)?;
        // FFmpeg announces a self-describing enhanced stream with an empty
        // SequenceStart. It contains no decoder configuration or media.
        if info.is_enhanced_rtmp
            && info.is_sequence_header()
            && payload.is_empty()
            && matches!(
                info.codec_id,
                AudioCodecCommon::MP3 | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
            )
        {
            self.audio_track = Some(track_id);
            self.inband_audio = None;
            self.channel_declaration = None;
            self.audio_format = None;
            return Ok(SmallVec::new());
        }
        if info.packet_type == AudioPacketType::SequenceEnd && payload.is_empty() {
            self.inband_audio = None;
            self.channel_declaration = None;
            self.audio_format = None;
            return Ok(SmallVec::new());
        }
        if info.packet_type == AudioPacketType::MultichannelConfig {
            if matches!(
                info.codec_id,
                AudioCodecCommon::AC3 | AudioCodecCommon::EAC3 | AudioCodecCommon::MP3
            ) {
                let parsed = AudioMultichannelConfig::decode_exact(payload)?;
                self.channel_declaration = Some(ChannelDeclaration {
                    codec: info.codec_id,
                    count: parsed.channel_mapping.len(),
                    mask: (parsed.channel_order != AudioChannelOrder::Unspecified)
                        .then(|| make_channel_masks(&parsed.channel_mapping)),
                });
                self.audio_track = Some(track_id);
            }
            return Ok(SmallVec::new());
        }
        if matches!(
            info.codec_id,
            AudioCodecCommon::AC3
                | AudioCodecCommon::EAC3
                | AudioCodecCommon::MP3
                | AudioCodecCommon::MP38KHZ
        ) {
            if info.packet_type != AudioPacketType::CodedFrames {
                return Err(FlvAdapterError::UnsupportedAudioConfig(info.codec_id));
            }
            let frames = self.decode_inband_audio(info.codec_id, timestamp_nano, payload)?;
            self.audio_track = Some(track_id);
            self.enhanced_audio_seen |= info.is_enhanced_rtmp;
            return Ok(frames);
        }
        if matches!(
            info.codec_id,
            AudioCodecCommon::G711ALawLogarithmicPCM | AudioCodecCommon::G711MULawLogarithmicPCM
        ) {
            if payload.is_empty() {
                return Ok(SmallVec::new());
            }
            let law = if info.codec_id == AudioCodecCommon::G711ALawLogarithmicPCM {
                codec_common::audio::G711Law::ALaw
            } else {
                codec_common::audio::G711Law::MuLaw
            };
            let cfg =
                codec_common::audio::G711Config::try_new(law, 8_000, 1).expect("8 kHz mono G.711");
            let mut out = SmallVec::new();
            let config = AudioConfig::G711(cfg);
            let format = config.audio_format()?;
            if self
                .inband_audio
                .as_ref()
                .is_none_or(|prev| !prev.same_stream_config(&config))
            {
                out.push(MediaFrame::audio_config(timestamp_nano, config.clone())?);
                self.inband_audio = Some(config);
                self.audio_format = Some((info.codec_id, format));
            }
            out.push(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    info.codec_id,
                    codec_common::FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    timestamp_nano,
                ),
                payload,
            });
            self.audio_track = Some(track_id);
            return Ok(out);
        }
        if !matches!(
            info.codec_id,
            AudioCodecCommon::AAC | AudioCodecCommon::OPUS
        ) && info.is_enhanced_rtmp
        {
            return Err(FlvAdapterError::UnsupportedAudioCodec(info.codec_id));
        }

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
                    .with_reason(err.diagnostic())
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
        self.enhanced_audio_seen |= info.is_enhanced_rtmp;
        self.inband_audio = None;
        self.channel_declaration = None;
        Ok(smallvec![frame])
    }

    /// Commit only after validating the entire tag. In particular, a truncated
    /// second frame must not consume the first configuration of a new epoch.
    fn decode_inband_audio(
        &mut self,
        declared: AudioCodecCommon,
        timestamp_nano: u64,
        mut payload: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let codec = if declared == AudioCodecCommon::MP38KHZ {
            AudioCodecCommon::MP3
        } else {
            declared
        };
        let mut out = SmallVec::new();
        let mut candidate: Option<AudioConfig> = None;
        let mut elapsed_samples = 0_u64;
        for index in 0..Self::MAX_AUDIO_FRAMES_PER_TAG {
            let (config, samples, rest) = AudioConfig::from_inband_prefix(codec, payload.clone())
                .ctx(FlvAdapterError::DecodeAudioConfig, |err| {
                frame!(
                    "flv.decode_audio_frame",
                    index,
                    timestamp_nano,
                    codec = codec.get_codec_name(),
                    remaining_bytes = payload.len()
                )
                .with_reason(err.diagnostic())
            })?;
            let format = config.audio_format()?;
            let rate = u64::from(format.sample_rate.as_hz());
            // Preserve AC-3 bit-rate changes signaled in dac3, while allowing
            // a variable E-AC-3 packet rate under the same decoder setup.
            let changed = |prev: &AudioConfig| {
                !prev.same_decoder_config(&config) || !prev.matches_inband(&config)
            };
            if (declared == AudioCodecCommon::MP38KHZ && rate != 8_000)
                || candidate.as_ref().is_some_and(changed)
                || self
                    .channel_declaration
                    .is_some_and(|c| !c.matches(&config, format))
            {
                return Err(FlvAdapterError::AudioConfigMismatch(declared));
            }
            // A tag holds at most 256 frames of 1536 samples at >= 8 kHz.
            let offset = elapsed_samples * 1_000_000_000 / rate;
            elapsed_samples += u64::from(samples);
            let mut info = AudioFrameInfo::new(
                codec,
                codec_common::FrameType::CodedFrames,
                format.sample_rate,
                format.sample_format,
                format.channels,
                timestamp_nano
                    .checked_add(offset)
                    .ok_or(FlvAdapterError::MediaTimeOverflow {
                        dts_ms: timestamp_nano / 1_000_000,
                        offset_ns: timestamp_nano % 1_000_000 + offset,
                    })?,
            );
            info.duration_nano = NonZeroU64::new(elapsed_samples * 1_000_000_000 / rate - offset);
            out.push(MediaFrame::Audio {
                frame_info: info,
                payload: payload.slice(..payload.len() - rest.len()),
            });
            // An E-AC-3 tag may carry several rates. Publish only after the
            // last packet has validated, using the peak for this entire tag.
            let publish_config = rest.is_empty() && self.inband_audio.as_ref().is_none_or(changed);
            let config = match (candidate, config) {
                (Some(AudioConfig::Eac3(peak)), AudioConfig::Eac3(current))
                    if peak.data_rate_kbps() > current.data_rate_kbps() =>
                {
                    AudioConfig::Eac3(peak)
                }
                (_, current) => current,
            };
            if rest.is_empty() {
                if publish_config {
                    out.insert(0, MediaFrame::audio_config(timestamp_nano, config.clone())?);
                }
                self.audio_format = Some((codec, format));
                self.inband_audio = Some(config);
                return Ok(out);
            }
            candidate = Some(config);
            payload = rest;
        }
        Err(FlvAdapterError::AudioFrameLimit {
            limit: Self::MAX_AUDIO_FRAMES_PER_TAG,
        })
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
            if !asc.audio_object_type.is_aac_core() {
                return Err(FlvAdapterError::UnsupportedAudioConfig(codec_id));
            }
            let fmt = AudioFormat::try_from(&asc)?;
            (fmt, AudioConfig::from(asc))
        }
        AudioCodecCommon::OPUS => {
            let head = OpusHead::decode_exact(body)?;
            let cfg = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
            let fmt = cfg.audio_format()?;
            (fmt, cfg)
        }
        other => return Err(FlvAdapterError::UnsupportedAudioConfig(other)),
    };
    Ok((audio_format, audio_config))
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ChannelDeclaration {
    codec: AudioCodecCommon,
    count: usize,
    mask: Option<u32>,
}

impl ChannelDeclaration {
    fn matches(self, config: &AudioConfig, format: AudioFormat) -> bool {
        if self.codec != AudioCodecCommon::from(config)
            || self.count != usize::from(format.channels.count())
        {
            return false;
        }
        let Some(mask) = self.mask else { return true };
        let stereo = mask::FRONT_LEFT | mask::FRONT_RIGHT;
        let center = mask::FRONT_CENTER;
        let sides = mask::SIDE_LEFT | mask::SIDE_RIGHT;
        let ac3_mask = |acmod, lfe| {
            let main = match acmod {
                0 | 2 => stereo,
                1 => center,
                3 => stereo | center,
                4 => stereo | mask::BACK_CENTER,
                5 => stereo | center | mask::BACK_CENTER,
                6 => stereo | sides,
                7 => stereo | center | sides,
                _ => unreachable!("validated acmod"),
            };
            main | if lfe { mask::LOW_FREQUENCY1 } else { 0 }
        };
        let expected = match config {
            AudioConfig::Mp3(mp3) => {
                if mp3.channels() == 1 {
                    center
                } else {
                    stereo
                }
            }
            AudioConfig::Ac3(ac3) => ac3_mask(ac3.acmod(), ac3.lfeon()),
            AudioConfig::Eac3(ec3) => ac3_mask(ec3.primary().acmod(), ec3.primary().lfeon),
            _ => return false,
        };
        // FFmpeg labels the same AC-3 surround pair as either back (5.1)
        // or side (5.1(side)). Both carry Ls/Rs in a 3/2 sync frame.
        mask == expected
            || (expected & sides == sides
                && mask == ((expected & !sides) | mask::BACK_LEFT | mask::BACK_RIGHT))
    }
}
