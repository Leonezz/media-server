use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, audio_object_type::AudioObjectType,
};
use codec_av1::av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleRate},
    video::{
        Av1VideoConfig, H264VideoConfig, InbandAvcParameterSets, VideoConfig, Vp8VideoConfig,
        Vp9VideoConfig,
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
use tokio_util::bytes::Bytes;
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

/// Build an [`MsfTrack`] descriptor for a [`VideoConfig`].
pub fn build_video_msf_track(
    cfg: &VideoConfig,
    width_override: Option<u32>,
    height_override: Option<u32>,
    framerate: Option<f64>,
    bitrate: Option<u64>,
) -> MoqAdapterResult<(MsfTrack, Option<Bytes>)> {
    match cfg {
        VideoConfig::H264(h264) => {
            let (codec, raw_avcc, sps_w, sps_h) = encode_h264_config(h264)?;
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(codec),
                width: width_override.or(sps_w),
                height: height_override.or(sps_h),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw_avcc);
            Ok((track, Some(Bytes::from(raw_avcc))))
        }
        VideoConfig::Vvc(_) => Err(MoqAdapterError::UnsupportedCodec("VVC")),
        VideoConfig::Av2(_) => Err(MoqAdapterError::UnsupportedCodec("AV2")),
        VideoConfig::Hevc(hevc) => {
            let mut hvcc = hevc
                .to_or_get_hvcc()?
                .ok_or(MoqAdapterError::UnsupportedCodec("missing_hvcc"))?;
            hvcc.length_size = codec_hevc::hvcc::HevcNaluLengthSize::FourBytes;
            let raw_hvcc = hvcc.encode_to_bytes()?;
            let sps_dims = match &hevc.sps {
                Some(s) => Some((s.cropped_width(), s.cropped_height())),
                None => VideoConfig::try_from(hvcc.clone())?.dimensions(),
            };
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Hvc1(hvcc.profile_tier_level)),
                width: width_override.or_else(|| sps_dims.map(|(w, _)| w)),
                height: height_override.or_else(|| sps_dims.map(|(_, h)| h)),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw_hvcc);
            Ok((track, Some(raw_hvcc)))
        }
        VideoConfig::Av1(av1) => {
            let codec_params = Av01CodecStringParams::try_from(&av1.av1c)?;
            let raw_av1c = av1.av1c.encode_to_bytes()?;
            let dims = cfg.dimensions();
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Av01(codec_params)),
                width: width_override.or_else(|| dims.map(|(w, _)| w)),
                height: height_override.or_else(|| dims.map(|(_, h)| h)),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw_av1c);
            Ok((track, Some(raw_av1c)))
        }
        VideoConfig::Vp8(vp8) => {
            let mut track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Vp8),
                width: width_override.or(vp8.width),
                height: height_override.or(vp8.height),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            };
            if vp8.vpcc != VpCodecConfigurationRecord::vp8_default() {
                let raw = vp8.vpcc.into_full_box().encode_to_bytes()?;
                track = track.with_init_data_bytes(&raw);
                Ok((track, Some(raw)))
            } else {
                Ok((track, None))
            }
        }
        VideoConfig::Vp9(vp9) => {
            let codec_params = Vp09CodecStringParams::from(vp9.vpcc);
            let raw = vp9.vpcc.into_full_box().encode_to_bytes()?;
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Vp09(codec_params)),
                width: width_override.or(vp9.width),
                height: height_override.or(vp9.height),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw);
            Ok((track, Some(raw)))
        }
    }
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
    match cfg {
        AudioConfig::Mp3(_) | AudioConfig::Ac3(_) | AudioConfig::G711(_) | AudioConfig::G722(_) => {
            Err(MoqAdapterError::UnsupportedAudioCodec)
        }
        AudioConfig::AAC(asc) => {
            let fmt = cfg.audio_format()?;
            let aot: u8 = u8::from(asc.audio_object_type);
            if !asc.audio_object_type.is_aac_core() {
                return Err(MoqAdapterError::UnsupportedAudioCodec);
            }
            let raw = asc.to_bytes()?;
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::AUDIO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Audio),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Mp4a {
                    object_type_indication: 0x40,
                    audio_object_type: Some(aot),
                }),
                width: None,
                height: None,
                framerate: None,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: Some(fmt.sample_rate.as_hz()),
                channel_config: Some(fmt.channels.count().to_string()),
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw);
            Ok((track, Some(raw)))
        }
        AudioConfig::Opus(opus) => {
            let head = opus.to_opus_head()?;
            let mut track = MsfTrack {
                namespace: None,
                name: FullTrackName::AUDIO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Audio),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Opus),
                width: None,
                height: None,
                framerate: None,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: Some(opus.sample_rate.as_hz()),
                channel_config: Some(opus.channels.count().to_string()),
                init_data: None,
                sframe: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            };
            if opus.requires_extradata() {
                let raw = head.encode_to_bytes()?;
                track = track.with_init_data_bytes(&raw);
                Ok((track, Some(raw)))
            } else {
                Ok((track, None))
            }
        }
    }
}

/// Decode a [`VideoConfig`] from an [`MsfTrack`] descriptor if sufficient codec / `initData` metadata is present.
pub fn decode_video_config_from_track(track: &MsfTrack) -> MoqAdapterResult<Option<VideoConfig>> {
    match &track.codec {
        Some(WebCodecsCodec::Hvc1(_) | WebCodecsCodec::Hev1(_)) => {
            let Some(raw) = track.decoded_init_data()? else {
                return Ok(None);
            };
            let hvcc = HevcDecoderConfigurationRecord::decode_exact(&raw[..])?;
            Ok(Some(VideoConfig::try_from(hvcc)?))
        }
        Some(WebCodecsCodec::Av01(params)) => {
            let mut av1_cfg = match track.decoded_init_data()? {
                Some(raw) => {
                    let av1c = Av1CodecConfigurationRecord::decode_exact(&raw[..])?;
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
            let vpcc = match track.decoded_init_data()? {
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(&raw, VpCodec::Vp8)?,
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
            let vpcc = match track.decoded_init_data()? {
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(&raw, VpCodec::Vp9)?,
                None => VpCodecConfigurationRecord::from(*params),
            };
            Ok(Some(VideoConfig::Vp9(Vp9VideoConfig {
                width: track.width,
                height: track.height,
                vpcc,
            })))
        }
        _ => {
            let Some(raw) = track.decoded_init_data()? else {
                return Ok(None);
            };
            decode_avcc_video_config(&raw).map(Some)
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

/// Decode an [`AudioConfig`] and [`AudioFormat`] from an [`MsfTrack`] descriptor.
pub fn decode_audio_config_from_track(
    track: &MsfTrack,
) -> MoqAdapterResult<Option<(AudioFormat, AudioConfig)>> {
    let Some(codec) = &track.codec else {
        return Ok(None);
    };
    let config = match codec {
        WebCodecsCodec::Opus => {
            let declared = channel_count(track)?;
            if let Some(raw) = track.decoded_init_data()? {
                let head = OpusHead::decode_exact(&raw[..])?;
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
        WebCodecsCodec::Mp4a {
            object_type_indication: 0x40,
            audio_object_type,
        } => {
            if audio_object_type.is_some_and(|aot| {
                !matches!(aot, 5 | 29)
                    && !AudioObjectType::try_from(aot).is_ok_and(AudioObjectType::is_aac_core)
            }) {
                return Err(MoqAdapterError::UnsupportedAudioCodec);
            }
            let raw = track
                .decoded_init_data()?
                .ok_or(MoqAdapterError::UnsupportedCodec("missing_asc"))?;
            let asc = AudioSpecificConfig::parse(&raw)?;
            let actual = u8::from(asc.audio_object_type);
            let matches_asc = |aot| {
                aot == actual
                    || (aot == 5 && asc.sbr_present_flag == 1)
                    || (aot == 29 && asc.ps_present_flag == 1)
            };
            if !asc.audio_object_type.is_aac_core() {
                return Err(MoqAdapterError::UnsupportedAudioCodec);
            }
            if !audio_object_type.is_none_or(matches_asc) {
                return Err(MoqAdapterError::UnsupportedCodec("audio_object_type"));
            }
            AudioConfig::from(asc)
        }
        _ => return Err(MoqAdapterError::UnsupportedAudioCodec),
    };
    let format = config.audio_format()?;
    Ok(Some((format, config)))
}

fn channel_count(track: &MsfTrack) -> MoqAdapterResult<Option<u8>> {
    track
        .channel_config
        .as_deref()
        .map(|value| {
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
