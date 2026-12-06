use std::io;

use bitstream_io::{BitRead, BitWrite};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat, SampleRate},
    video::{H264VideoConfig, VideoConfig},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfPackaging, MsfStreamMapping, MsfTrack, MsfTrackRole},
    primitives::FullTrackName,
};
use tokio_util::bytes::{Buf, Bytes};
use utils::traits::{
    dynamic_sized_packet::{DynamicSizedBitsPacket, DynamicSizedPacket},
    reader::{BitwiseReadFrom, ReadFrom},
    writer::{BitwiseWriteTo, WriteTo},
};

use crate::errors::{MoqAdapterError, MoqAdapterResult};

/// `(codec_id, avcc_raw_bytes, width, height)` extracted from [`H264VideoConfig`].
pub type EncodedH264CatalogConfig = (WebCodecsCodec, Vec<u8>, Option<u32>, Option<u32>);

/// `(nal_units, optional_inband_sps_pps_and_video_config)` parsed from an H.264 object payload.
pub type ParsedH264ObjectPayload = (Vec<NalUnit>, Option<(Vec<u8>, Vec<u8>, VideoConfig)>);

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

    let mut raw = Vec::with_capacity(record.get_packet_bytes_count());
    let mut cursor = io::Cursor::new(&mut raw);
    record.write_to(&mut cursor)?;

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
) -> MoqAdapterResult<(MsfTrack, Bytes)> {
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
            Ok((track, Bytes::from(raw_avcc)))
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
            let mut raw = Vec::with_capacity(asc.get_packet_bits_count().div_ceil(8) + 1);
            let mut writer = bitstream_io::BitWriter::endian(&mut raw, bitstream_io::BigEndian);
            asc.write_to(&mut writer)?;
            writer.byte_align()?;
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
            Ok((track, Some(Bytes::from(raw))))
        }
        AudioConfig::Opus(opus) => {
            let track = MsfTrack {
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
            Ok((track, None))
        }
    }
}

/// Decode a [`VideoConfig`] from an [`MsfTrack`] descriptor's `initData` if present.
pub fn decode_video_config_from_track(track: &MsfTrack) -> MoqAdapterResult<Option<VideoConfig>> {
    let Some(raw) = track.decoded_init_data()? else {
        return Ok(None);
    };
    decode_avcc_video_config(&raw).map(Some)
}

pub fn decode_avcc_video_config(raw: &[u8]) -> MoqAdapterResult<VideoConfig> {
    let record = AvcDecoderConfigurationRecord::read_from(&mut io::Cursor::new(raw))?;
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
            let mut reader = codec_bitstream::reader::BitstreamReader::new(&raw);
            let asc = AudioSpecificConfig::read_from(reader.by_ref())?;
            let cfg = AudioConfig::AAC(asc);
            let fmt = cfg.audio_format()?;
            Ok(Some((fmt, cfg)))
        }
        other => Err(MoqAdapterError::UnsupportedCodec(format!(
            "unsupported audio codec '{other}' in MSF catalog"
        ))),
    }
}

/// Split an Annex-B H.264 bitstream (`00 00 01` or `00 00 00 01` start codes) into raw NALU slices,
/// accurately preserving the final trailing NALU.
pub fn split_annexb_nalus(bytes: &[u8]) -> Vec<Bytes> {
    let mut out = Vec::new();
    let len = bytes.len();
    let mut nalu_start: Option<usize> = None;
    let mut i = 0;

    while i + 3 <= len {
        if i + 4 <= len && bytes[i..i + 4] == [0, 0, 0, 1] {
            if let Some(start) = nalu_start
                && start < i
            {
                out.push(Bytes::copy_from_slice(&bytes[start..i]));
            }
            i += 4;
            nalu_start = Some(i);
            continue;
        }
        if bytes[i..i + 3] == [0, 0, 1] {
            if let Some(start) = nalu_start
                && start < i
            {
                out.push(Bytes::copy_from_slice(&bytes[start..i]));
            }
            i += 3;
            nalu_start = Some(i);
            continue;
        }
        i += 1;
    }

    if let Some(start) = nalu_start
        && start < len
    {
        out.push(Bytes::copy_from_slice(&bytes[start..len]));
    }
    out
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
    let use_annexb = if prefer_annexb {
        looks_like_annexb(payload)
    } else {
        looks_like_annexb(payload)
            && codec_common::video::reader::split_nalu_by_nalu_size_length(payload, 4).is_err()
    };

    let raw_nalus = if use_annexb {
        split_annexb_nalus(payload)
    } else {
        match codec_common::video::reader::split_nalu_by_nalu_size_length(payload, 4) {
            Ok(v) => v,
            Err(_) if looks_like_annexb(payload) => split_annexb_nalus(payload),
            Err(e) => return Err(MoqAdapterError::CodecCommon(e)),
        }
    };

    let mut nal_units = Vec::with_capacity(raw_nalus.len());
    let mut found_sps: Option<(NalUnit, Vec<u8>)> = None;
    let mut found_pps: Option<(NalUnit, Vec<u8>)> = None;

    for raw in raw_nalus {
        if raw.is_empty() {
            continue;
        }
        let nalu = NalUnit::read_from(&mut raw.clone().reader())?;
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
