use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::av1c::Av1CodecConfigurationRecord;
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioFormat},
    video::{
        H264VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, Vp8VideoConfig,
        Vp9VideoConfig,
    },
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
    params::{HevcPps, HevcSps, HevcVps},
};
use codec_opus::{dops::OpusSpecificBox, head::OpusHead};
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use media_core::StreamMetadata;
use mp4_formats::boxes::{AvcSampleEntryKind, HevcSampleEntryKind, SampleEntry};
use wire_codec::WireDecode;

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

/// Strongly-typed decoded codec configuration for a single MP4 `stsd` entry.
#[derive(Debug, Clone)]
pub enum DecodedTrackConfig {
    Video {
        codec: VideoCodecCommon,
        config: VideoConfig,
        nalu_len_size: Option<u8>,
        width: Option<u32>,
        height: Option<u32>,
        inband_parameter_sets: bool,
        bitrate_bps: Option<u32>,
    },
    Audio {
        codec: AudioCodecCommon,
        config: AudioConfig,
        format: AudioFormat,
        bitrate_bps: Option<u32>,
    },
}

/// Convert an ISO BMFF `SampleEntry` into YAMS strongly-typed `VideoConfig` / `AudioConfig`.
pub fn decode_sample_entry(entry: &SampleEntry) -> Mp4AdapterResult<DecodedTrackConfig> {
    match entry {
        SampleEntry::Avc {
            kind,
            visual,
            avcc,
            btrt,
            ..
        } => {
            let rec = AvcDecoderConfigurationRecord::decode_exact(avcc.clone())?;
            let config = VideoConfig::from(rec);
            config.validate_parameter_sets()?;
            let nalu_len_size = config.nalu_length_size();
            let dims = config
                .dimensions()
                .or_else(|| Some((u32::from(visual.width), u32::from(visual.height))));
            Ok(DecodedTrackConfig::Video {
                codec: VideoCodecCommon::AVC,
                config,
                nalu_len_size,
                width: dims.map(|d| d.0).filter(|&w| w > 0),
                height: dims.map(|d| d.1).filter(|&h| h > 0),
                inband_parameter_sets: *kind == AvcSampleEntryKind::Avc3,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Hevc {
            kind,
            visual,
            hvcc,
            btrt,
            ..
        } => {
            let rec = HevcDecoderConfigurationRecord::decode_exact(hvcc.clone())?;
            let config = VideoConfig::from(rec);
            config.validate_parameter_sets()?;
            let nalu_len_size = config.nalu_length_size();
            let dims = config
                .dimensions()
                .or_else(|| Some((u32::from(visual.width), u32::from(visual.height))));
            Ok(DecodedTrackConfig::Video {
                codec: VideoCodecCommon::HEVC,
                config,
                nalu_len_size,
                width: dims.map(|d| d.0).filter(|&w| w > 0),
                height: dims.map(|d| d.1).filter(|&h| h > 0),
                inband_parameter_sets: *kind == HevcSampleEntryKind::Hev1,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Av1 {
            visual, av1c, btrt, ..
        } => {
            let rec = Av1CodecConfigurationRecord::decode_exact(av1c.clone())?;
            let mut config = VideoConfig::from(rec);
            let w = (visual.width > 0).then(|| u32::from(visual.width));
            let h = (visual.height > 0).then(|| u32::from(visual.height));
            if let VideoConfig::Av1(ref mut av1_cfg) = config {
                if av1_cfg.width.is_none() {
                    av1_cfg.width = w;
                }
                if av1_cfg.height.is_none() {
                    av1_cfg.height = h;
                }
            }
            Ok(DecodedTrackConfig::Video {
                codec: VideoCodecCommon::AV1,
                config,
                nalu_len_size: None,
                width: w,
                height: h,
                inband_parameter_sets: false,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Vp8 {
            visual, vpcc, btrt, ..
        } => {
            let parsed = VpCodecConfigurationRecord::decode_vpcc_flexible(vpcc)?;
            let w = (visual.width > 0).then(|| u32::from(visual.width));
            let h = (visual.height > 0).then(|| u32::from(visual.height));
            let config = VideoConfig::Vp8(Vp8VideoConfig {
                width: w,
                height: h,
                vpcc: parsed,
            });
            Ok(DecodedTrackConfig::Video {
                codec: VideoCodecCommon::VP8,
                config,
                nalu_len_size: None,
                width: w,
                height: h,
                inband_parameter_sets: false,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Vp9 {
            visual, vpcc, btrt, ..
        } => {
            let parsed = VpCodecConfigurationRecord::decode_vpcc_flexible(vpcc)?;
            let w = (visual.width > 0).then(|| u32::from(visual.width));
            let h = (visual.height > 0).then(|| u32::from(visual.height));
            let config = VideoConfig::Vp9(Vp9VideoConfig {
                width: w,
                height: h,
                vpcc: parsed,
            });
            Ok(DecodedTrackConfig::Video {
                codec: VideoCodecCommon::VP9,
                config,
                nalu_len_size: None,
                width: w,
                height: h,
                inband_parameter_sets: false,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Mp4a { esds, btrt, .. } => {
            let dc = esds.es_descriptor.decoder_config.as_ref().ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "mp4a esds missing DecoderConfigDescriptor".to_owned(),
                )
            })?;
            if !dc.object_type_indication.is_aac() {
                return Err(Mp4AdapterError::UnsupportedCodec(format!(
                    "unsupported mp4a objectTypeIndication {:#04x}",
                    u8::from(dc.object_type_indication)
                )));
            }
            let dsi = dc.decoder_specific_info.clone().ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "mp4a esds missing DecoderSpecificInfo (AudioSpecificConfig)".to_owned(),
                )
            })?;
            let asc = AudioSpecificConfig::decode_exact(dsi)?;
            let config = AudioConfig::from(asc);
            let format = config.audio_format()?;
            let bitrate_bps = btrt
                .map(|b| b.avg_bitrate)
                .filter(|&br| br > 0)
                .or_else(|| (dc.avg_bitrate > 0).then_some(dc.avg_bitrate));
            Ok(DecodedTrackConfig::Audio {
                codec: AudioCodecCommon::AAC,
                config,
                format,
                bitrate_bps,
            })
        }
        SampleEntry::Opus { dops, btrt, .. } => {
            let dops_box = OpusSpecificBox::decode_exact(dops.clone())?;
            let head = OpusHead::from(dops_box);
            let config = AudioConfig::from(head);
            let format = config.audio_format()?;
            Ok(DecodedTrackConfig::Audio {
                codec: AudioCodecCommon::OPUS,
                config,
                format,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Unknown { format, .. } => Err(Mp4AdapterError::UnsupportedCodec(format!(
            "unsupported sample entry '{format}'"
        ))),
    }
}

/// Extract an updated H.264 [`VideoConfig`] from in-band SPS/PPS NAL units (`avc3`).
pub fn extract_inband_h264_config(nal_units: &[NalUnit]) -> Option<VideoConfig> {
    let mut found_sps: Option<&NalUnit> = None;
    let mut found_pps: Option<&NalUnit> = None;
    for nalu in nal_units {
        match nalu.header.nal_unit_type {
            NALUType::SPS => found_sps = Some(nalu),
            NALUType::PPS => found_pps = Some(nalu),
            _ => {}
        }
    }
    let (sps_nalu, pps_nalu) = (found_sps?, found_pps?);
    let sps = Sps::try_from(sps_nalu).ok()?;
    let chroma = sps
        .get_chroma_format_idc()
        .unwrap_or(ChromaFormatIdc::Chroma420);
    let pps = Pps::try_from((chroma, pps_nalu)).ok()?;
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).ok()?;
    Some(VideoConfig::from(H264VideoConfig {
        sps: Some(sps),
        pps: Some(pps),
        sps_ext: None,
        avc_decoder_configuration_record: Some(avcc),
    }))
}

/// Extract an updated HEVC [`VideoConfig`] from in-band VPS/SPS/PPS NAL units (`hev1`).
pub fn extract_inband_hevc_config(nal_units: &[HevcNalUnit]) -> Option<VideoConfig> {
    let mut found_vps: Option<&HevcNalUnit> = None;
    let mut found_sps: Option<&HevcNalUnit> = None;
    let mut found_pps: Option<&HevcNalUnit> = None;
    for nalu in nal_units {
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => found_vps = Some(nalu),
            HevcNaluType::SpsNut => found_sps = Some(nalu),
            HevcNaluType::PpsNut => found_pps = Some(nalu),
            _ => {}
        }
    }
    let (sps_nalu, pps_nalu) = (found_sps?, found_pps?);
    let sps = HevcSps::try_from(sps_nalu).ok()?;
    let pps = HevcPps::try_from(pps_nalu).ok()?;
    let vps = found_vps.and_then(|v| HevcVps::try_from(v).ok());
    let vps_bytes: Vec<Bytes> = found_vps
        .and_then(|v| wire_codec::WireEncode::encode_to_bytes(v).ok())
        .into_iter()
        .collect();
    let sps_bytes = wire_codec::WireEncode::encode_to_bytes(sps_nalu).ok()?;
    let pps_bytes = wire_codec::WireEncode::encode_to_bytes(pps_nalu).ok()?;
    let hvcc = HevcDecoderConfigurationRecord::from_parameter_sets(
        vps_bytes,
        vec![sps_bytes],
        vec![pps_bytes],
        &sps,
    );
    Some(VideoConfig::from(HevcVideoConfig {
        vps,
        sps: Some(sps),
        pps: Some(pps),
        hvcc: Some(hvcc),
    }))
}

/// Synthesize a [`StreamMetadata`] summary for the selected tracks.
pub fn build_stream_metadata(
    video: Option<&DecodedTrackConfig>,
    audio: Option<&DecodedTrackConfig>,
    frame_rate: Option<f64>,
    duration_secs: Option<f64>,
) -> StreamMetadata {
    let mut meta = StreamMetadata {
        duration: duration_secs,
        frame_rate,
        ..Default::default()
    };
    if let Some(DecodedTrackConfig::Video {
        codec,
        width,
        height,
        bitrate_bps,
        ..
    }) = video
    {
        meta.video_codec = Some(*codec);
        meta.width = *width;
        meta.height = *height;
        meta.video_data_rate = bitrate_bps.map(|bps| f64::from(bps) / 1000.0);
    }
    if let Some(DecodedTrackConfig::Audio {
        codec,
        format,
        bitrate_bps,
        ..
    }) = audio
    {
        meta.audio_codec = Some(*codec);
        meta.audio_sample_rate = Some(format.sample_rate.as_hz());
        meta.audio_sample_size = Some(format.sample_format.bit_depth());
        meta.audio_channels = Some(format.channels.count());
        meta.audio_data_rate = bitrate_bps.map(|bps| f64::from(bps) / 1000.0);
    }
    meta
}
