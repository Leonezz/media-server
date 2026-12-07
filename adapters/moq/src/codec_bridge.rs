use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams};
use codec_common::{
    audio::{AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat, SampleRate},
    video::{Av1VideoConfig, H264VideoConfig, VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
    params::HevcSps,
};
use codec_opus::head::OpusHead;
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use codec_vp9::config::Vp09CodecStringParams;
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfPackaging, MsfStreamMapping, MsfTrack, MsfTrackRole},
    primitives::FullTrackName,
};
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireEncode};

use crate::errors::{MoqAdapterError, MoqAdapterResult};

/// `(codec_id, avcc_raw_bytes, width, height)` extracted from [`H264VideoConfig`].
pub type EncodedH264CatalogConfig = (WebCodecsCodec, Vec<u8>, Option<u32>, Option<u32>);

/// `(nal_units, optional_inband_sps_pps_and_video_config)` parsed from an H.264 object payload.
pub type ParsedH264ObjectPayload = (Vec<NalUnit>, Option<(Vec<u8>, Vec<u8>, VideoConfig)>);

/// `(nal_units, optional_inband_signature_and_video_config)` parsed from an HEVC object payload.
pub type ParsedHevcObjectPayload = (Vec<HevcNalUnit>, Option<(Vec<u8>, VideoConfig)>);

/// Serialize an [`AvcDecoderConfigurationRecord`] into raw bytes and compute its `avc1.PPCCLL` codec identifier.
pub fn encode_h264_config(cfg: &H264VideoConfig) -> MoqAdapterResult<EncodedH264CatalogConfig> {
    let record = if let Some(rec) = &cfg.avc_decoder_configuration_record {
        rec.clone()
    } else if let (Some(sps), Some(pps)) = (&cfg.sps, &cfg.pps) {
        AvcDecoderConfigurationRecord::from((sps, pps))
    } else {
        return Err(MoqAdapterError::UnsupportedCodec(
            "H264VideoConfig lacks both AvcDecoderConfigurationRecord and SPS/PPS".to_owned(),
        ));
    };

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
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw_avcc);
            Ok((track, Some(Bytes::from(raw_avcc))))
        }
        VideoConfig::Hevc(hevc) => {
            let hvcc = hevc.to_or_get_hvcc().ok_or_else(|| {
                MoqAdapterError::UnsupportedCodec(
                    "HevcVideoConfig lacks both HevcDecoderConfigurationRecord and SPS".to_owned(),
                )
            })?;
            let raw_hvcc = hvcc.encode_to_bytes()?;
            let sps_dims = hevc
                .sps
                .as_ref()
                .map(|s| (s.cropped_width(), s.cropped_height()));
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Hvc1(hvcc.rfc6381_codec_suffix())),
                width: width_override.or_else(|| sps_dims.map(|(w, _)| w)),
                height: height_override.or_else(|| sps_dims.map(|(_, h)| h)),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw_hvcc);
            Ok((track, Some(raw_hvcc)))
        }
        VideoConfig::Av1(av1) => {
            let codec_suffix = av1.av1c.rfc6381_codec_suffix();
            let raw_av1c = av1.av1c.encode_to_bytes()?;
            let dims = cfg.dimensions();
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Av01(codec_suffix)),
                width: width_override.or_else(|| dims.map(|(w, _)| w)),
                height: height_override.or_else(|| dims.map(|(_, h)| h)),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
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
            let codec_str = Vp09CodecStringParams::from(vp9.vpcc).to_string();
            let raw = vp9.vpcc.into_full_box().encode_to_bytes()?;
            let track = MsfTrack {
                namespace: None,
                name: FullTrackName::VIDEO_TRACK_NAME.to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Vp09(codec_str)),
                width: width_override.or(vp9.width),
                height: height_override.or(vp9.height),
                framerate,
                bitrate,
                timescale: Some(moq_formats::loc::LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw);
            Ok((track, Some(raw)))
        }
    }
}

/// Build an [`MsfTrack`] descriptor for an [`AudioConfig`].
pub fn build_audio_msf_track(
    cfg: &AudioConfig,
    bitrate: Option<u64>,
) -> MoqAdapterResult<(MsfTrack, Option<Bytes>)> {
    match cfg {
        AudioConfig::AAC(asc) => {
            let fmt = cfg.audio_format()?;
            let raw = asc.to_bytes()?;
            let aot: u8 = u8::from(asc.audio_object_type);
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
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&raw);
            Ok((track, Some(raw)))
        }
        AudioConfig::Opus(opus) => {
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
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            };
            if opus.requires_extradata() {
                let raw = opus.to_opus_head()?.encode_to_bytes()?;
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
            let hvcc = HevcDecoderConfigurationRecord::decode_from_slice(&raw)?;
            Ok(Some(VideoConfig::from(hvcc)))
        }
        Some(WebCodecsCodec::Av01(params_str)) => {
            let mut av1_cfg = match track.decoded_init_data()? {
                Some(raw) => {
                    let av1c = Av1CodecConfigurationRecord::decode_from_slice(&raw)?;
                    Av1VideoConfig::from_av1c(av1c)
                }
                None => {
                    let parsed: Av01CodecStringParams = params_str.parse()?;
                    Av1VideoConfig::from_av1c(Av1CodecConfigurationRecord::from(parsed))
                }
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
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(&raw)?,
                None => VpCodecConfigurationRecord::vp8_default(),
            };
            Ok(Some(VideoConfig::Vp8(Vp8VideoConfig {
                width: track.width,
                height: track.height,
                vpcc,
            })))
        }
        Some(WebCodecsCodec::Vp09(params_str)) => {
            let vpcc = match track.decoded_init_data()? {
                Some(raw) => VpCodecConfigurationRecord::decode_vpcc_flexible(&raw)?,
                None => {
                    let parsed: Vp09CodecStringParams = params_str.parse()?;
                    VpCodecConfigurationRecord::from(parsed)
                }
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
            let hvcc = HevcDecoderConfigurationRecord::decode_from_slice(raw)?;
            Ok(VideoConfig::from(hvcc))
        }
        WebCodecsCodec::Av01(_) => {
            let av1c = Av1CodecConfigurationRecord::decode_from_slice(raw)?;
            Ok(VideoConfig::from(av1c))
        }
        WebCodecsCodec::Vp8 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(raw)?;
            Ok(VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc)))
        }
        WebCodecsCodec::Vp09(_) => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(raw)?;
            Ok(VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc)))
        }
        _ => decode_avcc_video_config(raw),
    }
}

pub fn decode_avcc_video_config(raw: &[u8]) -> MoqAdapterResult<VideoConfig> {
    let record = AvcDecoderConfigurationRecord::decode_from_slice(raw)?;
    Ok(VideoConfig::from(record))
}

/// Decode an [`AudioConfig`] and [`AudioFormat`] from an [`MsfTrack`] descriptor.
pub fn decode_audio_config_from_track(
    track: &MsfTrack,
) -> MoqAdapterResult<Option<(AudioFormat, AudioConfig)>> {
    let Some(codec) = &track.codec else {
        return Ok(None);
    };
    match codec {
        WebCodecsCodec::Opus => {
            if let Some(raw) = track.decoded_init_data()? {
                let head = OpusHead::decode_from_slice(&raw)?;
                let cfg = AudioConfig::Opus(OpusConfig::from_opus_head(&head));
                let fmt = cfg.audio_format()?;
                return Ok(Some((fmt, cfg)));
            }
            let sample_rate = track
                .samplerate
                .map_or(SampleRate::Hz48000, SampleRate::from_hz);
            let channels = track
                .channel_config
                .as_deref()
                .and_then(|s| s.parse::<u8>().ok())
                .map_or(ChannelLayout::Stereo, ChannelLayout::from_count);
            let cfg = AudioConfig::Opus(OpusConfig {
                sample_rate,
                channels,
                ..Default::default()
            });
            let fmt = AudioFormat {
                sample_rate,
                sample_format: SampleFormat::S16,
                channels,
            };
            Ok(Some((fmt, cfg)))
        }
        WebCodecsCodec::Mp4a { .. } => {
            let Some(raw) = track.decoded_init_data()? else {
                return Err(MoqAdapterError::UnsupportedCodec(
                    "AAC (mp4a) MSF track requires Base64 initData (AudioSpecificConfig)"
                        .to_owned(),
                ));
            };
            let asc = AudioSpecificConfig::parse(&raw)?;
            let cfg = AudioConfig::from(asc);
            let fmt = cfg.audio_format()?;
            Ok(Some((fmt, cfg)))
        }
        other => Err(MoqAdapterError::UnsupportedCodec(format!(
            "unsupported audio codec '{other}' in MSF catalog"
        ))),
    }
}

/// Inspect whether `bytes` begins with an Annex-B start code (`00 00 01` or `00 00 00 01`).
#[inline]
pub fn looks_like_annexb(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0, 0, 0, 1]) || bytes.starts_with(&[0, 0, 1])
}

/// Parse H.264 NAL units from either AVCC 4-byte length-prefixed or Annex-B start-code framing,
/// and extract any in-band `(sps_bytes, pps_bytes, VideoConfig)` if both SPS and PPS are present.
pub fn parse_h264_payload_auto(
    payload: &[u8],
    prefer_annexb: bool,
) -> MoqAdapterResult<ParsedH264ObjectPayload> {
    let payload_bytes = tokio_util::bytes::Bytes::copy_from_slice(payload);
    let split_avcc4 = || {
        let mut reader = wire_codec::ByteReader::from_bytes(payload_bytes.clone());
        wire_codec::nalu::split_length_prefixed_nalus(&mut reader, 4)
    };
    let use_annexb = if prefer_annexb {
        looks_like_annexb(payload)
    } else {
        looks_like_annexb(payload) && split_avcc4().is_err()
    };

    let raw_nalus = if use_annexb {
        wire_codec::nalu::split_annexb_nalus(payload_bytes)
    } else {
        match split_avcc4() {
            Ok(v) => v,
            Err(_) if looks_like_annexb(payload) => {
                wire_codec::nalu::split_annexb_nalus(payload_bytes)
            }
            Err(e) => return Err(MoqAdapterError::Wire(e)),
        }
    };

    let mut nal_units = Vec::with_capacity(raw_nalus.len());
    let mut found_sps: Option<(NalUnit, Vec<u8>)> = None;
    let mut found_pps: Option<(NalUnit, Vec<u8>)> = None;

    for raw in raw_nalus {
        if raw.is_empty() {
            continue;
        }
        let nalu = NalUnit::decode_from_bytes(raw.clone())?;
        match nalu.header.nal_unit_type {
            NALUType::SPS => found_sps = Some((nalu.clone(), raw.to_vec())),
            NALUType::PPS => found_pps = Some((nalu.clone(), raw.to_vec())),
            _ => {}
        }
        nal_units.push(nalu);
    }

    let extracted_cfg =
        if let (Some((sps_nalu, sps_raw)), Some((pps_nalu, pps_raw))) = (found_sps, found_pps) {
            if let Ok(sps) = Sps::try_from(&sps_nalu) {
                let chroma = sps
                    .get_chroma_format_idc()
                    .unwrap_or(ChromaFormatIdc::Chroma420);
                if let Ok(pps) = Pps::try_from((chroma, &pps_nalu)) {
                    let avcc = AvcDecoderConfigurationRecord::from((&sps, &pps));
                    Some((sps_raw, pps_raw, VideoConfig::from(avcc)))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

    Ok((nal_units, extracted_cfg))
}

/// Parse HEVC NAL units from either `hvc1` 4-byte length-prefixed or `hev1` Annex-B start-code framing,
/// and extract any in-band `(dedup_signature, VideoConfig)` when `SPS` and `PPS` are present.
pub fn parse_hevc_payload_auto(
    payload: &[u8],
    prefer_annexb: bool,
) -> MoqAdapterResult<ParsedHevcObjectPayload> {
    let payload_bytes = tokio_util::bytes::Bytes::copy_from_slice(payload);
    let split_hvcc4 = || {
        let mut reader = wire_codec::ByteReader::from_bytes(payload_bytes.clone());
        wire_codec::nalu::split_length_prefixed_nalus(&mut reader, 4)
    };
    let use_annexb = if prefer_annexb {
        looks_like_annexb(payload)
    } else {
        looks_like_annexb(payload) && split_hvcc4().is_err()
    };

    let raw_nalus = if use_annexb {
        wire_codec::nalu::split_annexb_nalus(payload_bytes)
    } else {
        match split_hvcc4() {
            Ok(v) => v,
            Err(_) if looks_like_annexb(payload) => {
                wire_codec::nalu::split_annexb_nalus(payload_bytes)
            }
            Err(e) => return Err(MoqAdapterError::Wire(e)),
        }
    };

    let mut nal_units = Vec::with_capacity(raw_nalus.len());
    let mut found_vps: Option<Bytes> = None;
    let mut found_sps: Option<(HevcNalUnit, Bytes)> = None;
    let mut found_pps: Option<Bytes> = None;

    for raw in raw_nalus {
        if raw.is_empty() {
            continue;
        }
        let nalu = HevcNalUnit::decode_from_bytes(raw.clone())?;
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => found_vps = Some(raw),
            HevcNaluType::SpsNut => found_sps = Some((nalu.clone(), raw)),
            HevcNaluType::PpsNut => found_pps = Some(raw),
            _ => {}
        }
        nal_units.push(nalu);
    }

    let extracted_cfg = if let (Some((sps_nalu, sps_raw)), Some(pps_raw)) = (found_sps, found_pps) {
        if let Ok(sps) = HevcSps::from_nalu(&sps_nalu) {
            let mut sig = Vec::with_capacity(12 + sps_raw.len() + pps_raw.len());
            if let Some(ref vps_raw) = found_vps {
                sig.extend_from_slice(&(vps_raw.len() as u32).to_be_bytes());
                sig.extend_from_slice(vps_raw);
            }
            sig.extend_from_slice(&(sps_raw.len() as u32).to_be_bytes());
            sig.extend_from_slice(&sps_raw);
            sig.extend_from_slice(&pps_raw);

            let hvcc = HevcDecoderConfigurationRecord::from_parameter_sets(
                found_vps.into_iter().collect(),
                vec![sps_raw],
                vec![pps_raw],
                &sps,
            );
            Some((sig, VideoConfig::from(hvcc)))
        } else {
            None
        }
    } else {
        None
    };

    Ok((nal_units, extracted_cfg))
}
