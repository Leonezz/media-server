use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, audio_object_type::AudioObjectType,
};
use codec_av1::av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleRate},
    video::{
        Av1VideoConfig, H264VideoConfig, InbandAvcParameterSets, VideoCodecCommon, VideoConfig,
        Vp8VideoConfig, Vp9VideoConfig,
    },
};
use codec_h264::{avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
};
use codec_opus::head::OpusHead;
use codec_vp8::vpcc::{VpCodec, VpCodecConfigurationRecord, VpLevel};
use codec_vp9::config::Vp09CodecStringParams;
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfPackaging, MsfStreamMapping, MsfTrack, MsfTrackRole},
    primitives::FullTrackName,
};
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::errors::{MoqAdapterError, MoqAdapterResult};

/// `(codec_id, avcc_raw_bytes, width, height)` extracted from [`H264VideoConfig`].
pub type EncodedH264CatalogConfig = (WebCodecsCodec, Vec<u8>, Option<u32>, Option<u32>);

/// A parsed object and any newly discovered in-band configuration.
type ParsedVideoPayload<N> = (Vec<N>, Option<(Vec<u8>, VideoConfig)>);

/// Serialize an [`AvcDecoderConfigurationRecord`] into raw bytes and compute its `avc1.PPCCLL` codec identifier.
pub fn encode_h264_config(cfg: &H264VideoConfig) -> MoqAdapterResult<EncodedH264CatalogConfig> {
    cfg.validate_parameter_sets()?;
    let mut record = if let Some(rec) = &cfg.avc_decoder_configuration_record {
        rec.clone()
    } else if let (Some(sps), Some(pps)) = (&cfg.sps, &cfg.pps) {
        AvcDecoderConfigurationRecord::try_from((sps, pps))?
    } else {
        return Err(MoqAdapterError::UnsupportedCodec("missing_avcc"));
    };

    if !matches!(record.length_size_minus_one, 0 | 1 | 3) {
        return Err(MoqAdapterError::UnsupportedCodec("avc_nal_width"));
    }
    record.length_size_minus_one = MOQ_NAL_WIDTH - 1;
    let raw = record.encode_to_vec()?;

    let codec = WebCodecsCodec::Avc1 {
        profile_idc: record.avc_profile_indication,
        constraint_flags: record.profile_compatibility,
        level_idc: record.avc_level_indication,
    };

    let (width, height) = cfg
        .sps
        .as_ref()
        .or_else(|| {
            record
                .sequence_parameter_sets
                .first()
                .map(|p| &p.parameter_set)
        })
        .map_or((None, None), |sps| {
            let w = sps.get_video_width() as u32;
            let h = sps.get_video_height() as u32;
            ((w > 0).then_some(w), (h > 0).then_some(h))
        });

    Ok((codec, raw, width, height))
}

/// Maximum payload bytes accepted in any one-second media-time window.
/// The publisher enforces these limits before assigning an object ID. The
/// corresponding MSF bitrate is an upper bound, not a nominal encoder rate.
pub(crate) const VIDEO_BYTES_PER_SECOND: usize = 32 * 1024 * 1024;
pub(crate) const AUDIO_BYTES_PER_SECOND: usize = 2 * 1024 * 1024;

fn live_media(name: &str, codec: WebCodecsCodec, bitrate: u64) -> MsfTrack {
    let mut track = MsfTrack::new(name, MsfPackaging::Loc, true);
    track.codec = Some(codec);
    track.bitrate = Some(bitrate);
    track.render_group = Some(1.into());
    track.timescale = Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE);
    track.packaging_metadata = Some(MsfStreamMapping::Group.metadata().into());
    track
}

/// Build the declaration and the exact initialization bytes for the same
/// packaging plan. The publisher chooses how to carry the bytes (§5.1.7).
pub fn build_video_msf_track(
    cfg: &VideoConfig,
    width_override: Option<u32>,
    height_override: Option<u32>,
    framerate: Option<f64>,
    bitrate: Option<u64>,
) -> MoqAdapterResult<(MsfTrack, Option<Bytes>)> {
    let (codec, extra, dimensions) = match cfg {
        VideoConfig::H264(h264) => {
            let (codec, raw, w, h) = encode_h264_config(h264)?;
            (codec, Some(Bytes::from(raw)), w.zip(h))
        }
        VideoConfig::Vvc(_) | VideoConfig::Av2(_) => {
            return Err(MoqAdapterError::UnsupportedVideoCodec);
        }
        VideoConfig::Hevc(hevc) => {
            let mut hvcc = hevc
                .to_or_get_hvcc()?
                .ok_or(MoqAdapterError::UnsupportedCodec("missing_hvcc"))?;
            hvcc.length_size = codec_hevc::hvcc::HevcNaluLengthSize::FourBytes;
            let raw = hvcc.encode_to_bytes()?;
            let dimensions = match &hevc.sps {
                Some(s) => Some((s.cropped_width(), s.cropped_height())),
                None => VideoConfig::try_from(hvcc.clone())?.dimensions(),
            };
            (
                WebCodecsCodec::Hvc1(hvcc.profile_tier_level),
                Some(raw),
                dimensions,
            )
        }
        VideoConfig::Av1(av1) => (
            WebCodecsCodec::Av01(Av01CodecStringParams::try_from(&av1.av1c)?),
            Some(av1.av1c.encode_to_bytes()?),
            cfg.dimensions(),
        ),
        VideoConfig::Vp8(vp8) => (
            WebCodecsCodec::Vp8,
            // Even the default-looking level can be explicit. Omitting it
            // lets a receiver derive a different one from the dimensions.
            Some(vp8.vpcc.encode_vpcc(VpCodec::Vp8)?),
            vp8.width.zip(vp8.height),
        ),
        VideoConfig::Vp9(vp9) => (
            WebCodecsCodec::Vp09(Vp09CodecStringParams::from(vp9.vpcc)),
            Some(vp9.vpcc.encode_vpcc(VpCodec::Vp9)?),
            vp9.width.zip(vp9.height),
        ),
    };
    let mut track = live_media(
        FullTrackName::VIDEO_TRACK_NAME,
        codec,
        bitrate.unwrap_or(VIDEO_BYTES_PER_SECOND as u64 * 8),
    );
    track.width = width_override.or_else(|| dimensions.map(|(w, _)| w));
    track.height = height_override.or_else(|| dimensions.map(|(_, h)| h));
    // A LOC "video" role requires a frame rate. The codec identifies the
    // media type while the publisher measures a stable frame interval.
    if let Some(fps) = framerate.filter(|fps| fps.is_finite() && *fps > 0.) {
        track.framerate = Some(fps);
        track.role = Some(MsfTrackRole::Video);
    }
    Ok((track, extra))
}

/// A signaling snapshot may announce the codec before its configuration arrives.
pub fn supports_video_codec(codec: VideoCodecCommon) -> bool {
    matches!(
        codec,
        VideoCodecCommon::AVC
            | VideoCodecCommon::HEVC
            | VideoCodecCommon::AV1
            | VideoCodecCommon::VP8
            | VideoCodecCommon::VP9
    )
}

/// A signaling snapshot may announce the codec before its configuration arrives.
pub fn supports_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(codec, AudioCodecCommon::AAC | AudioCodecCommon::OPUS)
}

/// Build an [`MsfTrack`] descriptor for an [`AudioConfig`].
pub fn build_audio_msf_track(
    cfg: &AudioConfig,
    bitrate: Option<u64>,
) -> MoqAdapterResult<(MsfTrack, Option<Bytes>)> {
    let (codec, extra) = match cfg {
        AudioConfig::Mp3(_)
        | AudioConfig::Ac3(_)
        | AudioConfig::Eac3(_)
        | AudioConfig::G711(_)
        | AudioConfig::G722(_) => {
            return Err(MoqAdapterError::UnsupportedAudioCodec);
        }
        AudioConfig::AAC(asc) => {
            if !asc.audio_object_type.is_aac_core() {
                return Err(MoqAdapterError::UnsupportedAudioCodec);
            }
            (
                WebCodecsCodec::Mp4a {
                    object_type_indication: 0x40,
                    audio_object_type: Some(u8::from(asc.audio_object_type)),
                },
                Some(asc.to_bytes()?),
            )
        }
        AudioConfig::Opus(opus) => {
            let head = opus.to_opus_head()?;
            (
                WebCodecsCodec::Opus,
                opus.requires_extradata()
                    .then(|| head.encode_to_bytes())
                    .transpose()?,
            )
        }
    };
    let mut track = live_media(
        FullTrackName::AUDIO_TRACK_NAME,
        codec,
        bitrate.unwrap_or(AUDIO_BYTES_PER_SECOND as u64 * 8),
    );
    let fmt = cfg.audio_format()?;
    track.role = Some(MsfTrackRole::Audio);
    track.samplerate = Some(fmt.sample_rate.as_hz());
    track.channel_config = Some(fmt.channels.count().to_string());
    Ok((track, extra))
}

/// Decode the declaration together with initialization resolved at its declared scope.
pub fn decode_video_config_from_track(
    track: &MsfTrack,
    init_data: Option<&[u8]>,
) -> MoqAdapterResult<Option<VideoConfig>> {
    match &track.codec {
        Some(WebCodecsCodec::Hvc1(_) | WebCodecsCodec::Hev1(_)) => {
            let Some(raw) = init_data else {
                return Ok(None);
            };
            let hvcc = HevcDecoderConfigurationRecord::decode_exact(raw)?;
            Ok(Some(VideoConfig::try_from(hvcc)?))
        }
        Some(WebCodecsCodec::Av01(params)) => {
            let mut av1_cfg = match init_data {
                Some(raw) => {
                    let av1c = Av1CodecConfigurationRecord::decode_exact(raw)?;
                    Av1VideoConfig::from_av1c(av1c)?
                }
                None => Av1VideoConfig::from_av1c(Av1CodecConfigurationRecord::from(*params))?,
            };
            if av1_cfg.width.is_none() {
                av1_cfg.width = track.width;
            }
            if av1_cfg.height.is_none() {
                av1_cfg.height = track.height;
            }
            Ok(Some(VideoConfig::from(av1_cfg)))
        }
        Some(WebCodecsCodec::Vp8) => {
            let vpcc = match init_data {
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(raw, VpCodec::Vp8)?,
                None => {
                    let mut record = VpCodecConfigurationRecord::vp8_default();
                    if let (Some(width), Some(height)) = (track.width, track.height) {
                        record.level = VpLevel::estimate_for_picture(width, height);
                    }
                    record
                }
            };
            Ok(Some(VideoConfig::Vp8(Vp8VideoConfig {
                width: track.width,
                height: track.height,
                vpcc,
            })))
        }
        Some(WebCodecsCodec::Vp09(params)) => {
            let vpcc = match init_data {
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(raw, VpCodec::Vp9)?,
                None => VpCodecConfigurationRecord::from(*params),
            };
            Ok(Some(VideoConfig::Vp9(Vp9VideoConfig {
                width: track.width,
                height: track.height,
                vpcc,
            })))
        }
        _ => {
            let Some(raw) = init_data else {
                return Ok(None);
            };
            decode_avcc_video_config(raw).map(Some)
        }
    }
}

pub fn decode_inline_loc_video_config(
    codec: &WebCodecsCodec,
    raw: &[u8],
) -> MoqAdapterResult<VideoConfig> {
    match codec {
        WebCodecsCodec::Hvc1(_) | WebCodecsCodec::Hev1(_) => {
            let hvcc = HevcDecoderConfigurationRecord::decode_exact(raw)?;
            Ok(VideoConfig::try_from(hvcc)?)
        }
        WebCodecsCodec::Av01(_) => {
            let av1c = Av1CodecConfigurationRecord::decode_exact(raw)?;
            Ok(VideoConfig::try_from(av1c)?)
        }
        WebCodecsCodec::Vp8 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(raw, VpCodec::Vp8)?;
            Ok(VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc)))
        }
        WebCodecsCodec::Vp09(_) => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(raw, VpCodec::Vp9)?;
            Ok(VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc)))
        }
        _ => decode_avcc_video_config(raw),
    }
}

pub fn decode_avcc_video_config(raw: &[u8]) -> MoqAdapterResult<VideoConfig> {
    let record = AvcDecoderConfigurationRecord::decode_exact(raw)?;
    validated_config(VideoConfig::from(record))
}

fn validated_config(config: VideoConfig) -> MoqAdapterResult<VideoConfig> {
    config.validate_parameter_sets()?;
    Ok(config)
}

/// Validate the codec declaration even when its initialization bytes
/// will only be available after subscribing to the track.
pub(crate) enum AnnouncedAudio {
    Opus,
    Aac(Option<u8>),
}

impl TryFrom<&WebCodecsCodec> for AnnouncedAudio {
    type Error = MoqAdapterError;

    fn try_from(codec: &WebCodecsCodec) -> MoqAdapterResult<Self> {
        match codec {
            WebCodecsCodec::Opus => Ok(Self::Opus),
            WebCodecsCodec::Mp4a {
                object_type_indication: 0x40,
                audio_object_type,
            } if audio_object_type.is_none_or(|aot| {
                matches!(aot, 5 | 29)
                    || AudioObjectType::try_from(aot).is_ok_and(AudioObjectType::is_aac_core)
            }) =>
            {
                Ok(Self::Aac(*audio_object_type))
            }
            _ => Err(MoqAdapterError::UnsupportedAudioCodec),
        }
    }
}

/// Decode an [`AudioConfig`] and [`AudioFormat`] from an [`MsfTrack`] descriptor.
pub fn decode_audio_config_from_track(
    track: &MsfTrack,
    init_data: Option<&[u8]>,
) -> MoqAdapterResult<Option<(AudioFormat, AudioConfig)>> {
    let Some(codec) = &track.codec else {
        return Ok(None);
    };
    let config = match AnnouncedAudio::try_from(codec)? {
        AnnouncedAudio::Opus => {
            let declared = channel_count(track)?;
            if let Some(raw) = init_data {
                let head = OpusHead::decode_exact(raw)?;
                let actual = head.output_channel_count.get();
                if let Some(declared) = declared
                    && declared != actual
                {
                    return Err(MoqAdapterError::ChannelMismatch { declared, actual });
                }
                AudioConfig::Opus(OpusConfig::from_opus_head(&head))
            } else {
                // A channel count alone cannot describe Appendix B framing.
                if declared.is_some_and(|channels| channels > 2) {
                    return Err(MoqAdapterError::UnsupportedCodec("missing_opus_head"));
                }
                AudioConfig::Opus(OpusConfig {
                    sample_rate: track
                        .samplerate
                        .map_or(SampleRate::Hz48000, SampleRate::from_hz),
                    channels: declared.map_or(ChannelLayout::Stereo, ChannelLayout::from_count),
                    ..Default::default()
                })
            }
        }
        AnnouncedAudio::Aac(audio_object_type) => {
            let raw = init_data.ok_or(MoqAdapterError::UnsupportedCodec("missing_asc"))?;
            let asc = AudioSpecificConfig::parse(raw)?;
            let actual = u8::from(asc.audio_object_type);
            let matches_asc = |aot| {
                aot == actual
                    || asc.hierarchical_extension.is_some_and(|ext| {
                        aot == u8::from(AudioObjectType::SBR) || aot == u8::from(ext.object_type())
                    })
            };
            if !asc.audio_object_type.is_aac_core() {
                return Err(MoqAdapterError::UnsupportedAudioCodec);
            }
            if !audio_object_type.is_none_or(matches_asc) {
                return Err(MoqAdapterError::UnsupportedCodec("audio_object_type"));
            }
            AudioConfig::from(asc)
        }
    };
    let format = config.audio_format()?;
    Ok(Some((format, config)))
}

fn channel_count(track: &MsfTrack) -> MoqAdapterResult<Option<u8>> {
    track
        .channel_config
        .as_deref()
        .map(|value| {
            // The MSF examples use decimal counts. LOC §4.1 also shows
            // a named mono layout; preserve it rather than assuming stereo.
            match value {
                "mono" => return Ok(1),
                "stereo" => return Ok(2),
                _ => {}
            }
            value
                .parse::<std::num::NonZeroU8>()
                .map(std::num::NonZeroU8::get)
                .ctx(MoqAdapterError::ParseChannelCount, |_| {
                    frame!("moq.channel_config", bytes = value.len())
                        .with_reason(reason!("moq.channel_count"))
                })
        })
        .transpose()
}

pub(crate) const MOQ_NAL_WIDTH: u8 = 4;

/// A decoder record declares a length field. Absent a record, WebCodecs
/// carries Annex B. The two framings can share exactly the same prefix.
fn split_nalus(payload: Bytes, length: Option<u8>) -> MoqAdapterResult<Vec<Bytes>> {
    let nalus = match length {
        Some(len @ (1 | 2 | 4)) => {
            let mut reader = wire_codec::ByteReader::from_bytes(payload);
            wire_codec::nalu::split_length_prefixed_nalus(&mut reader, len)?
        }
        Some(_) => {
            return Err(MoqAdapterError::UnsupportedCodec("nal_width"));
        }
        None if payload.starts_with(&[0, 0, 1]) || payload.starts_with(&[0, 0, 0, 1]) => {
            wire_codec::nalu::split_annexb_nalus(payload)
        }
        None => {
            return Err(MoqAdapterError::UnsupportedCodec("expected_annex_b"));
        }
    };
    if nalus.is_empty() || nalus.iter().any(Bytes::is_empty) {
        return Err(MoqAdapterError::UnsupportedCodec("empty_nalu"));
    }
    Ok(nalus)
}

pub(crate) fn parse_h264_payload(
    payload: Bytes,
    length: Option<u8>,
    sets: &mut InbandAvcParameterSets,
) -> MoqAdapterResult<ParsedVideoPayload<NalUnit>> {
    let raw_nalus = split_nalus(payload, length)?;
    let mut nal_units = Vec::with_capacity(raw_nalus.len());
    for (index, raw) in raw_nalus.into_iter().enumerate() {
        let bytes = raw.len();
        let nalu = NalUnit::decode_exact(raw).ctx(MoqAdapterError::DecodeNalu, |e| {
            frame!("moq.decode_nalu", index, bytes).with_reason(e.diagnostic())
        })?;
        nal_units.push(nalu);
    }
    let config = if let Some(record) = sets.observe(None, &nal_units)? {
        Some((
            record.encode_to_vec()?,
            validated_config(VideoConfig::from(record))?,
        ))
    } else {
        None
    };
    Ok((nal_units, config))
}

pub(crate) fn parse_hevc_payload(
    payload: Bytes,
    length: Option<u8>,
) -> MoqAdapterResult<ParsedVideoPayload<HevcNalUnit>> {
    let raw_nalus = split_nalus(payload, length)?;
    let mut nal_units = Vec::with_capacity(raw_nalus.len());
    let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
    for (index, raw) in raw_nalus.into_iter().enumerate() {
        let nalu = HevcNalUnit::decode_exact(raw.clone())
            .ctx(MoqAdapterError::DecodeNalu, |e| {
                frame!("moq.decode_nalu", index, bytes = raw.len()).with_reason(e.diagnostic())
            })?;
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => vps.push(raw),
            HevcNaluType::SpsNut => sps.push(raw),
            HevcNaluType::PpsNut => pps.push(raw),
            _ => {}
        }
        nal_units.push(nalu);
    }
    Ok((nal_units, VideoConfig::from_inband_hevc(&vps, &sps, &pps)?))
}
