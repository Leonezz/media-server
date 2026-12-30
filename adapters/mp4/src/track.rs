use std::{
    borrow::Cow,
    fmt::Write as _,
    num::{NonZeroU8, NonZeroU32},
};

use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, audio_object_type::AudioObjectType,
    sampling_frequency_index::SamplingFrequency,
};
use codec_ac3::{Ac3Config, Eac3Config, Eac3Packet};
use codec_av1::av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams};
use codec_av2::assembly::{Av2Output, Av2TemporalUnit};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioPresentation},
    video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_hevc::hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize};
use codec_mp3::MpegVersion;
use codec_opus::{dops::OpusSpecificBox, head::OpusHead};
use codec_vp8::vpcc::{VpCodec, VpCodecConfigurationRecord};
use media_core::StreamMetadata;
use mp4_formats::{
    av2_codec::Av2CodecString,
    boxes::{
        AudioSampleEntryHeader, Av2CodecConfiguration, Av2PixelInformationBox, AvcSampleEntryKind,
        ColourType, HandlerType, HevcSampleEntryKind, SampleEntry, VisualSampleEntryHeader,
        VisualSampleExtensions,
    },
    descriptors::{EsdsBox, ObjectTypeIndication, StreamType},
};
use wire_codec::{
    WireDecode, WireEncode,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

mod manifest;
pub use crate::av2::{
    Av2EmbeddedAlpha, Av2EmbeddedAlphaPair, Av2EmbeddedLayer, Av2PairLayout, Av2PairTimeline,
    Av2PlaneMatch, Av2PlaneTime, av2_allows_colour_preview, av2_transport_config,
    av2_unmapped_channels, validate_av2_composition_offset, validate_av2_paired_plane,
    validate_av2_sample_clock, validate_av2_temporal_points,
};
pub use manifest::ManifestCodecs;

/// Strongly-typed decoded codec configuration for a single MP4 `stsd` entry.
#[derive(Debug, Clone)]
pub enum DecodedTrackConfig {
    /// The active sequence and any multi-frame header are resolved by the
    /// sample. Neither av2C candidates nor au2C limits select a configuration.
    Av2 {
        config: Av2CodecConfiguration,
        pixi: Option<Av2PixelInformationBox>,
        content: Option<codec_av2::content::Av2ContentInterpretation>,
        has_nclx: bool,
        /// Direct visual boxes can select an embedded layer even without pixi.
        has_direct_properties: bool,
        width: u16,
        height: u16,
        bitrate_bps: Option<u32>,
    },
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
    /// The object type identifies MPEG-1/2 Audio. Only a sample establishes
    /// the layer and channel count (the outer channel count can be a placeholder).
    MpegAudio {
        version: MpegVersion,
        sample_rate_hz: u32,
        bitrate_bps: Option<u32>,
    },
    /// WebVTT (`wvtt`) or IMSC1/TTML (`stpp`) subtitle track (opt-in via `Mp4DemuxConfig::include_subtitles`).
    Subtitle {
        format: media_core::SubtitleFormat,
        language: Option<String>,
    },
}

impl DecodedTrackConfig {
    pub(crate) fn matches_handler(&self, handler: HandlerType) -> bool {
        matches!(
            (handler, self),
            (HandlerType::Video, Self::Video { .. } | Self::Av2 { .. })
                | (
                    HandlerType::Audio,
                    Self::Audio { .. } | Self::MpegAudio { .. }
                )
                | (
                    HandlerType::Other(mp4_formats::fourcc::FourCC::SBTL),
                    Self::Subtitle { .. }
                )
        )
    }
}

/// Decode an opt-in ISO BMFF subtitle sample entry (`wvtt` or `stpp`).
pub(crate) fn decode_subtitle_entry(
    entry: &SampleEntry,
    language: Option<String>,
) -> Option<DecodedTrackConfig> {
    match entry {
        SampleEntry::Wvtt { .. } => Some(DecodedTrackConfig::Subtitle {
            format: media_core::SubtitleFormat::WebVtt,
            language,
        }),
        SampleEntry::Stpp { .. } => Some(DecodedTrackConfig::Subtitle {
            format: media_core::SubtitleFormat::TtmlImsc1,
            language,
        }),
        _ => None,
    }
}

/// VP8 cannot bundle an invisible picture with its display frame in a
/// superframe. This restriction belongs to MP4, not the raw VP8 grammar.
pub fn validate_vp8_sample(bytes: &Bytes) -> Mp4AdapterResult<()> {
    if !codec_vp8::frame::Vp8Frame::decode_exact(bytes.clone())?
        .header
        .show_frame
    {
        return Err(Mp4AdapterError::InvisibleVp8Sample);
    }
    Ok(())
}

/// ISO/IEC 14496-12 §§12.1.3.1 and 12.1.3.3. A visual entry bounds
/// the output pixel counts before pixel aspect ratio scaling. A sequence
/// can allow a larger coded buffer than any of its cropped pictures.
/// Check each known output even if the TU has no common display size.
pub fn validate_av2_sample_dimensions(
    unit: &Av2TemporalUnit,
    width: u16,
    height: u16,
) -> Mp4AdapterResult<()> {
    for frame in unit.frames() {
        if frame.output() != Av2Output::NotOutput
            && let Some((actual_width, actual_height)) = frame.display_size()
            && (actual_width > u32::from(width) || actual_height > u32::from(height))
        {
            return Err(Mp4AdapterError::Av2SampleDimensions {
                width,
                height,
                actual_width,
                actual_height,
            });
        }
    }
    Ok(())
}

fn decode_av2_entry(entry: &SampleEntry) -> Mp4AdapterResult<DecodedTrackConfig> {
    let properties = av2_entry_properties(entry)?;
    if let DecodedTrackConfig::Av2 { config, pixi, .. } = &properties {
        crate::av2::validate_transport_description(config)?;
        crate::av2::check_transport_channels(pixi.as_ref())?;
    }
    Ok(properties)
}

/// Direct sample-entry properties are common to transport and full-track
/// reconstruction. The latter can have distinct configurations per layer.
pub(crate) fn av2_entry_properties(entry: &SampleEntry) -> Mp4AdapterResult<DecodedTrackConfig> {
    let SampleEntry::Av2 {
        config,
        visual,
        pixi,
        pasp,
        btrt,
        visual_ext,
        ..
    } = entry
    else {
        return Err(Mp4AdapterError::Av2ConfigurationMismatch);
    };
    if visual.width == 0 || visual.height == 0 || visual.frame_count != 1 {
        return Err(Mp4AdapterError::InvalidSampleTable(
            "AV2 requires nonzero visual dimensions and frame_count equal to one".into(),
        ));
    }
    config.check_pixi(pixi.as_ref(), visual_ext)?;
    Ok(DecodedTrackConfig::Av2 {
        config: config.clone(),
        pixi: pixi.clone(),
        content: crate::av2::external_content(visual_ext, pixi.as_ref(), *pasp)?,
        has_nclx: visual_ext.colr.is_some(),
        has_direct_properties: crate::demux::Av2DirectBinding::required_by_entry(entry),
        width: visual.width,
        height: visual.height,
        bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
    })
}

/// Convert an ISO BMFF `SampleEntry` into YAMS strongly-typed `VideoConfig` / `AudioConfig`.
pub fn decode_sample_entry(entry: &SampleEntry) -> Mp4AdapterResult<DecodedTrackConfig> {
    match entry {
        SampleEntry::PreservedAv2(source) => decode_sample_entry(source.entry()),
        SampleEntry::Av2 { .. } => decode_av2_entry(entry),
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
            let config = VideoConfig::try_from(rec)?;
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
            let mut config = VideoConfig::try_from(rec)?;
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
            let parsed = VpCodecConfigurationRecord::decode_vpcc_flexible(vpcc, VpCodec::Vp8)?;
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
            let parsed = VpCodecConfigurationRecord::decode_vpcc_flexible(vpcc, VpCodec::Vp9)?;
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
        SampleEntry::Mp4a {
            audio, esds, btrt, ..
        } => {
            let dc = esds.es_descriptor.decoder_config.as_ref().ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "mp4a esds missing DecoderConfigDescriptor".to_owned(),
                )
            })?;
            if dc.stream_type != StreamType::AudioStream {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "non-audio streamType in mp4a".into(),
                ));
            }
            let bitrate_bps = btrt
                .map(|b| b.avg_bitrate)
                .filter(|&br| br > 0)
                .or_else(|| (dc.avg_bitrate > 0).then_some(dc.avg_bitrate));
            let version = match dc.object_type_indication {
                ObjectTypeIndication::Mpeg1Audio => Some(MpegVersion::Mpeg1),
                ObjectTypeIndication::Mpeg2Audio => Some(MpegVersion::Mpeg2),
                _ => None,
            };
            if let Some(version) = version {
                return Ok(DecodedTrackConfig::MpegAudio {
                    version,
                    sample_rate_hz: audio.sample_rate_hz,
                    bitrate_bps,
                });
            }
            if !dc.object_type_indication.may_contain_aac() {
                return Err(Mp4AdapterError::UnsupportedEsdsObjectType {
                    oti: dc.object_type_indication.into(),
                });
            }
            let dsi = dc.decoder_specific_info.clone().ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "mp4a esds missing DecoderSpecificInfo (AudioSpecificConfig)".to_owned(),
                )
            })?;
            let asc = match AudioSpecificConfig::decode_exact(dsi) {
                Err(codec_aac::errors::AACCodecError::UnsupportedAudioObjectType(aot)) => {
                    return Err(Mp4AdapterError::UnsupportedAudioObjectType { aot });
                }
                result => result?,
            };
            if !asc.audio_object_type.is_aac_core() {
                return Err(Mp4AdapterError::UnsupportedAudioObjectType {
                    aot: asc.audio_object_type.into(),
                });
            }
            let config = AudioConfig::from(asc);
            let format = config.audio_format()?;
            Ok(DecodedTrackConfig::Audio {
                codec: AudioCodecCommon::AAC,
                config,
                format,
                bitrate_bps,
            })
        }
        SampleEntry::Ac3 {
            audio, dac3, btrt, ..
        } => {
            let declared = Ac3Config::decode_exact(dac3.clone())?;
            if declared.sample_rate() != audio.sample_rate_hz {
                return Err(Mp4AdapterError::AudioRateMismatch {
                    declared: audio.sample_rate_hz,
                    actual: declared.sample_rate(),
                });
            }
            let config = AudioConfig::Ac3(declared);
            Ok(DecodedTrackConfig::Audio {
                codec: AudioCodecCommon::AC3,
                format: config.audio_format()?,
                config,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
            })
        }
        SampleEntry::Eac3 {
            audio, dec3, btrt, ..
        } => {
            let declared = Eac3Config::decode_exact(dec3.clone())?;
            let rate = declared.primary().sample_rate();
            if rate != audio.sample_rate_hz {
                return Err(Mp4AdapterError::AudioRateMismatch {
                    declared: audio.sample_rate_hz,
                    actual: rate,
                });
            }
            let config = AudioConfig::Eac3(declared);
            Ok(DecodedTrackConfig::Audio {
                codec: AudioCodecCommon::EAC3,
                format: config.audio_format()?,
                config,
                bitrate_bps: btrt.map(|b| b.avg_bitrate).filter(|&br| br > 0),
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
        SampleEntry::ProRes { .. }
        | SampleEntry::Vvc { .. }
        | SampleEntry::Wvtt { .. }
        | SampleEntry::Stpp { .. }
        | SampleEntry::Encrypted { .. }
        | SampleEntry::Unknown { .. } => Err(Mp4AdapterError::UnsupportedCodec(format!(
            "unsupported sample entry '{}'",
            entry.format()
        ))),
    }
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
    } else if let Some(DecodedTrackConfig::Av2 {
        width,
        height,
        bitrate_bps,
        ..
    }) = video
    {
        meta.video_codec = Some(VideoCodecCommon::AV2);
        meta.width = Some(u32::from(*width));
        meta.height = Some(u32::from(*height));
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
    } else if let Some(DecodedTrackConfig::MpegAudio {
        sample_rate_hz,
        bitrate_bps,
        ..
    }) = audio
    {
        // In a streaming moov the sound track is known before its first sample.
        // Preserve that evidence without guessing the MPEG layer or speaker count.
        meta.audio_sample_rate = Some(*sample_rate_hz);
        meta.audio_data_rate = bitrate_bps.map(|bps| f64::from(bps) / 1000.0);
    }
    meta
}

/// Codecs whose sample entry and dimensions can be derived from a
/// VideoConfig alone. AV2 additionally needs an activated temporal unit.
#[inline]
pub const fn supports_video_codec(codec: VideoCodecCommon) -> bool {
    matches!(
        codec,
        VideoCodecCommon::AVC
            | VideoCodecCommon::HEVC
            | VideoCodecCommon::AV1
            | VideoCodecCommon::VP8
            | VideoCodecCommon::VP9
    )
}

/// Streaming fMP4 and the shared manifest segmenter wait for an AV2 access
/// point to select the active sequence and establish the display dimensions.
pub const fn supports_http_fmp4_video_codec(codec: VideoCodecCommon) -> bool {
    supports_video_codec(codec) || matches!(codec, VideoCodecCommon::AV2)
}

/// Returns whether `codec` is supported for ISO BMFF/fMP4 audio sample-entry encoding.
#[inline]
pub const fn supports_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(codec, AudioCodecCommon::EAC3) || supports_isoff_live_audio_codec(codec)
}

/// ISO BMFF live DASH uses complete media segments. Its additional MPEG
/// audio entries are validated as Layer III by the in-band frame reader.
pub const fn supports_isoff_live_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(codec, AudioCodecCommon::MP3) || supports_cmaf_audio_codec(codec)
}

/// RFC 6381 MPEG audio declarations. OTI 0x69/0x6b identify a version,
/// not the Layer. FFmpeg also writes mp4a.40.34 (AOT Layer III) in the MPD
/// with a version-specific OTI in the initialization segment. Always verify
/// the sample entry and the actual frame headers independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioDeclaration {
    Mpeg1,
    Mpeg2,
    Layer3,
}

impl MpegAudioDeclaration {
    pub fn from_codec_string(token: &str) -> Option<Self> {
        let (entry, rest) = token.split_once('.')?;
        let (oti, aot) = rest
            .split_once('.')
            .map_or((rest, None), |(oti, aot)| (oti, Some(aot)));
        if !entry.eq_ignore_ascii_case("mp4a") || oti.len() != 2 {
            return None;
        }
        match (
            ObjectTypeIndication::from(u8::from_str_radix(oti, 16).ok()?),
            aot,
        ) {
            (ObjectTypeIndication::Mpeg1Audio, None) => Some(Self::Mpeg1),
            (ObjectTypeIndication::Mpeg2Audio, None) => Some(Self::Mpeg2),
            (ObjectTypeIndication::Mpeg4Audio, Some(aot))
                if aot.bytes().all(|c| c.is_ascii_digit())
                    && aot.parse::<u8>().ok() == Some(AudioObjectType::Layer3.into()) =>
            {
                Some(Self::Layer3)
            }
            _ => None,
        }
    }

    pub(crate) fn accepts(self, version: MpegVersion) -> bool {
        matches!(
            (self, version),
            (Self::Mpeg1 | Self::Layer3, MpegVersion::Mpeg1)
                | (Self::Mpeg2 | Self::Layer3, MpegVersion::Mpeg2)
        )
    }

    /// A sample rate disambiguates the two MPEG versions for AOT Layer III.
    pub fn samples_per_frame(self, rate: u32) -> Option<u32> {
        [MpegVersion::Mpeg1, MpegVersion::Mpeg2]
            .into_iter()
            .find(|version| self.accepts(*version) && version.rates().contains(&rate))
            .map(MpegVersion::samples_per_frame)
    }
}

/// Annex F.2 requires six blocks from every service, even if this takes
/// multiple syncframes. Keep the original dec3, including its peak rate.
pub(crate) fn validate_eac3_sample(
    config: &Eac3Config,
    payload: &Bytes,
) -> Result<Eac3Packet, codec_ac3::Ac3Error> {
    let packet = Eac3Packet::decode_exact(payload.clone())?;
    packet.validate_crc()?;
    packet.validate_iso_sample(config)?;
    Ok(packet)
}

/// Audio profiles enabled on the CMAF delivery paths. Plain fMP4 has a
/// broader set of valid sample entries.
pub const fn supports_cmaf_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(
        codec,
        AudioCodecCommon::AAC | AudioCodecCommon::OPUS | AudioCodecCommon::AC3
    )
}

/// Encode a `VideoConfig` into a strongly-typed MP4 `stsd` [`SampleEntry`] plus its resolved
/// `(width, height)` and normalized 4-byte length-prefixed NALU size width (if NALU-based).
pub fn encode_video_sample_entry(
    config: &VideoConfig,
) -> Mp4AdapterResult<(SampleEntry, u32, u32, Option<u8>)> {
    let codec = VideoCodecCommon::from(config);
    if !supports_video_codec(codec) {
        return Err(Mp4AdapterError::UnsupportedCodec(format!(
            "{} MP4 sample output",
            codec.get_codec_name()
        )));
    }
    config.validate_parameter_sets()?;

    let fallback_dims = match config {
        VideoConfig::H264(cfg) => cfg
            .avc_decoder_configuration_record
            .as_ref()
            .and_then(|rec| rec.sequence_parameter_sets.first())
            .map(|entry| {
                (
                    entry.parameter_set.get_video_width() as u32,
                    entry.parameter_set.get_video_height() as u32,
                )
            }),
        _ => None,
    };
    let (width, height) = config.dimensions().or(fallback_dims).ok_or_else(|| {
        Mp4AdapterError::UnsupportedCodec(
            "video configuration is missing frame dimensions for MP4 sample entry".to_owned(),
        )
    })?;
    let w16 = u16::try_from(width).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable(format!("video width {width} exceeds u16::MAX"))
    })?;
    let h16 = u16::try_from(height).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable(format!("video height {height} exceeds u16::MAX"))
    })?;
    let visual = VisualSampleEntryHeader::new(w16, h16);

    match config {
        VideoConfig::H264(cfg) => {
            let mut avcc = match cfg.avc_decoder_configuration_record.as_ref() {
                Some(rec) => rec.clone(),
                None => {
                    let sps = cfg.sps.as_ref().ok_or_else(|| {
                        Mp4AdapterError::UnsupportedCodec(
                            "H.264 VideoConfig missing both avcC and SPS".to_owned(),
                        )
                    })?;
                    let pps = cfg.pps.as_ref().ok_or_else(|| {
                        Mp4AdapterError::UnsupportedCodec(
                            "H.264 VideoConfig missing both avcC and PPS".to_owned(),
                        )
                    })?;
                    AvcDecoderConfigurationRecord::try_from((sps, pps))?
                }
            };
            // Always normalize emitted MP4/fMP4/CMAF `avcC` to 4-byte NALU length prefixes.
            avcc.length_size_minus_one = 3;
            let avcc_bytes = avcc.encode_to_bytes()?;
            Ok((
                SampleEntry::Avc {
                    kind: AvcSampleEntryKind::Avc1,
                    visual,
                    avcc: avcc_bytes,
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                },
                width,
                height,
                Some(4),
            ))
        }
        VideoConfig::Hevc(cfg) => {
            let mut hvcc = cfg.to_or_get_hvcc()?.ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "HEVC VideoConfig missing both hvcC and SPS".to_owned(),
                )
            })?;
            if cfg.hvcc.is_none() && cfg.pps.is_none() {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "HEVC VideoConfig missing both hvcC and PPS".to_owned(),
                ));
            }
            // Always normalize emitted MP4/fMP4/CMAF `hvcC` to 4-byte NALU length prefixes.
            hvcc.length_size = HevcNaluLengthSize::FourBytes;
            let hvcc_bytes = hvcc.encode_to_bytes()?;
            Ok((
                SampleEntry::Hevc {
                    kind: HevcSampleEntryKind::Hvc1,
                    visual,
                    hvcc: hvcc_bytes,
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                },
                width,
                height,
                Some(4),
            ))
        }
        VideoConfig::Av1(cfg) => {
            let av1c_bytes = cfg.av1c.encode_to_bytes()?;
            Ok((
                SampleEntry::Av1 {
                    visual,
                    av1c: av1c_bytes,
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                },
                width,
                height,
                None,
            ))
        }
        VideoConfig::Vvc(_) | VideoConfig::Av2(_) => {
            unreachable!("checked before building the entry")
        }
        VideoConfig::Vp8(cfg) => Ok((
            SampleEntry::Vp8 {
                visual,
                vpcc: cfg.vpcc.encode_vpcc(VpCodec::Vp8)?,
                pasp: None,
                btrt: None,
                visual_ext: VisualSampleExtensions::default(),
            },
            width,
            height,
            None,
        )),
        VideoConfig::Vp9(cfg) => Ok((
            SampleEntry::Vp9 {
                visual,
                vpcc: cfg.vpcc.encode_vpcc(VpCodec::Vp9)?,
                pasp: None,
                btrt: None,
                visual_ext: VisualSampleExtensions::default(),
            },
            width,
            height,
            None,
        )),
    }
}

/// Trim carried by the sample description itself. Apply it only at the
/// original track origin. Other entries carry edits on the first packet.
pub fn audio_config_presentation(config: &AudioConfig) -> Option<AudioPresentation> {
    match config {
        AudioConfig::Opus(opus) if opus.pre_skip != 0 => Some(AudioPresentation {
            skip_samples: u64::from(opus.pre_skip),
            play_samples: None,
        }),
        _ => None,
    }
}

/// Place a rebased clip's priming in the output description or return the
/// edit for its first sample. A midstream Opus clip must clear the old dOps
/// pre-skip. The muxer cannot express an additional finite Opus edit.
pub fn apply_audio_presentation(
    config: &mut AudioConfig,
    window: Option<AudioPresentation>,
) -> Mp4AdapterResult<Option<AudioPresentation>> {
    let AudioConfig::Opus(opus) = config else {
        return Ok(window);
    };
    if window.is_some_and(|w| w.play_samples.is_some()) {
        return Err(Mp4AdapterError::InvalidSampleTable(
            "dOps cannot encode a finite presentation duration".into(),
        ));
    }
    opus.pre_skip = u16::try_from(window.map_or(0, |w| w.skip_samples))
        .map_err(|_| Mp4AdapterError::InvalidSampleTable("Opus pre-skip exceeds 16 bits".into()))?;
    Ok(None)
}

/// Default sample duration for the track description, in media clock ticks.
pub(crate) fn audio_default_sample_ticks(config: &AudioConfig) -> u32 {
    match config {
        AudioConfig::AAC(asc) => asc.output_samples_per_frame().unwrap_or(1_024),
        AudioConfig::Opus(_) => 960,
        AudioConfig::Mp3(mp3) => mp3.samples_per_frame(),
        AudioConfig::Ac3(ac3) => ac3.samples_per_frame(),
        AudioConfig::Eac3(_) => Eac3Packet::ISO_SAMPLE_TICKS,
        AudioConfig::G711(_) => 160,
        AudioConfig::G722(_) => 320,
    }
}

/// Some decoders reject an explicit AAC-LC core rate even when it has an
/// exact index in ISO/IEC 14496-3:2019 Table 1.22. Leave other rates and the
/// independent extension clock untouched. Never change the source ASC.
pub(crate) fn mp4_audio_config(config: &AudioConfig) -> Cow<'_, AudioConfig> {
    if let AudioConfig::AAC(asc) = config
        && asc.audio_object_type == AudioObjectType::AACLC
        && matches!(asc.sampling_frequency, SamplingFrequency::Explicit(_))
        && let Some(index) = asc.sampling_frequency.as_indexed()
    {
        let mut indexed = asc.clone();
        indexed.sampling_frequency = SamplingFrequency::Indexed(index);
        return Cow::Owned(AudioConfig::AAC(indexed));
    }
    Cow::Borrowed(config)
}

/// Encode an `AudioConfig` into a strongly-typed MP4 `stsd` [`SampleEntry`] plus its sample rate
/// in Hz (which serves as the audio track timescale).
pub fn encode_audio_sample_entry(
    _track_id: u32,
    config: &AudioConfig,
) -> Mp4AdapterResult<(SampleEntry, NonZeroU32)> {
    let (entry, timescale, _) = encode_audio_entry_with_layout(&mp4_audio_config(config))?;
    Ok((entry, timescale))
}

/// Retain the stream count from the exact mapping written to dOps.
pub(crate) fn encode_audio_entry_with_layout(
    config: &AudioConfig,
) -> Mp4AdapterResult<(SampleEntry, NonZeroU32, Option<NonZeroU8>)> {
    let fmt = config.audio_format()?;
    let channels = u16::from(fmt.channels.count());
    let sample_rate_hz = fmt.sample_rate.as_hz();

    match config {
        AudioConfig::AAC(asc) => {
            if !asc.audio_object_type.is_aac_core() {
                return Err(Mp4AdapterError::UnsupportedAudioObjectType {
                    aot: asc.audio_object_type.into(),
                });
            }
            let timescale = NonZeroU32::new(sample_rate_hz).ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec("AAC sample rate must be non-zero".into())
            })?;
            let asc_bytes = asc.to_bytes()?;
            // Part 14 §6.7.2 uses stsd v0. ISO/IEC 14496-12:2026 §12.2.3
            // permits v0 + srat when the codec also signals the exact clock.
            let audio = if sample_rate_hz > u32::from(u16::MAX) {
                AudioSampleEntryHeader::with_sampling_rate_box(channels, sample_rate_hz)?
            } else {
                AudioSampleEntryHeader::new(channels, sample_rate_hz)
            };
            // ISO/IEC 14496-14 §3.1.2 mandates `ES_ID = 0` inside `esds` stored in MP4 sample entries.
            let esds = EsdsBox::from_aac_audio_specific_config(0, asc_bytes, 0);
            Ok((
                SampleEntry::Mp4a {
                    audio,
                    esds,
                    btrt: None,
                    chnl: None,
                },
                timescale,
                None,
            ))
        }
        AudioConfig::Opus(opus) => {
            let head = opus.to_opus_head()?;
            let streams = head.channel_mapping.stream_count();
            let dops = OpusSpecificBox::from(head).encode_to_bytes()?;
            // ISO BMFF Opus tracks always use 48 kHz media clock timescale per §4.1.
            Ok((
                SampleEntry::Opus {
                    audio: AudioSampleEntryHeader::new(channels, 48_000),
                    dops,
                    btrt: None,
                    chnl: None,
                },
                NonZeroU32::new(48_000).expect("Opus media clock"),
                Some(streams),
            ))
        }
        AudioConfig::Mp3(mp3) => {
            let oti = match mp3.version() {
                MpegVersion::Mpeg1 => ObjectTypeIndication::Mpeg1Audio,
                MpegVersion::Mpeg2 => ObjectTypeIndication::Mpeg2Audio,
                MpegVersion::Mpeg25 => {
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "MPEG-2.5 has no supported MP4 object type".into(),
                    ));
                }
            };
            Ok((
                SampleEntry::Mp4a {
                    audio: AudioSampleEntryHeader::new(channels, sample_rate_hz),
                    esds: EsdsBox::from_mpeg_audio(oti, 0)?,
                    btrt: None,
                    chnl: None,
                },
                NonZeroU32::new(sample_rate_hz).expect("checked MPEG Audio sample rate"),
                None,
            ))
        }
        AudioConfig::Ac3(ac3) => Ok((
            SampleEntry::Ac3 {
                // ETSI TS 102 366 F.3.1. The actual layout is encoded in dac3.
                audio: AudioSampleEntryHeader::new(2, sample_rate_hz),
                dac3: ac3.encode_to_bytes()?,
                btrt: None,
                chnl: None,
            },
            NonZeroU32::new(sample_rate_hz).expect("checked AC-3 sample rate"),
            None,
        )),
        AudioConfig::Eac3(cfg) => Ok((
            SampleEntry::Eac3 {
                // ETSI TS 102 366 F.5: the actual service layout is in dec3.
                audio: AudioSampleEntryHeader::new(2, sample_rate_hz),
                dec3: cfg.encode_to_bytes()?,
                btrt: None,
                chnl: None,
            },
            NonZeroU32::new(sample_rate_hz).expect("checked E-AC-3 sample rate"),
            None,
        )),
        AudioConfig::G711(_) | AudioConfig::G722(_) => Err(Mp4AdapterError::UnsupportedCodec(
            "G.711 and G.722 are not supported in MP4/CMAF tracks".into(),
        )),
    }
}

/// Format an RFC 6381 / MP4RA `CODECS` attribute token for a [`SampleEntry`] (e.g., `avc1.64001f`,
/// `hvc1.1.6.L93.B0`, `av01.0.08M.08`, `av02.0000M`, `vp09.00.31.08`, `mp4a.40.2`, `Opus`).
pub fn rfc6381_codec_string(entry: &SampleEntry) -> Option<String> {
    match entry {
        SampleEntry::PreservedAv2(source) => rfc6381_codec_string(source.entry()),
        SampleEntry::Avc { kind, avcc, .. } => {
            if avcc.len() < 4 {
                return None;
            }
            let prefix = match kind {
                AvcSampleEntryKind::Avc1 => "avc1",
                AvcSampleEntryKind::Avc3 => "avc3",
            };
            Some(format!(
                "{prefix}.{:02x}{:02x}{:02x}",
                avcc[1], avcc[2], avcc[3]
            ))
        }
        SampleEntry::Hevc { kind, hvcc, .. } => {
            if hvcc.len() < 13 {
                return None;
            }
            let prefix = match kind {
                HevcSampleEntryKind::Hvc1 => "hvc1",
                HevcSampleEntryKind::Hev1 => "hev1",
            };
            let b1 = hvcc[1];
            let space = match b1 >> 6 {
                1 => "A",
                2 => "B",
                3 => "C",
                _ => "",
            };
            let tier = if (b1 & 0x20) != 0 { 'H' } else { 'L' };
            let profile_idc = b1 & 0x1F;
            let compat = u32::from_be_bytes([hvcc[2], hvcc[3], hvcc[4], hvcc[5]]).reverse_bits();
            let level_idc = hvcc[12];
            let mut constraints = &hvcc[6..12];
            while constraints.last() == Some(&0) {
                constraints = &constraints[..constraints.len() - 1];
            }
            let mut out = format!("{prefix}.{space}{profile_idc}.{compat:X}.{tier}{level_idc}");
            for &byte in constraints {
                let _ = write!(out, ".{:02X}", byte);
            }
            Some(out)
        }
        SampleEntry::Av2 { config, .. } => {
            crate::av2::validate_transport_description(config).ok()?;
            let declared = Av2CodecString::from_configuration(config)?;
            declared.has_defined_limits().then(|| declared.to_string())
        }
        SampleEntry::Av1 {
            av1c, visual_ext, ..
        } => {
            let record = Av1CodecConfigurationRecord::decode_exact(av1c.clone()).ok()?;
            // AV1-ISOBMFF §5 gives only nclx precedence over the sequence header.
            let params = match visual_ext.colr.as_ref().map(|colr| &colr.colour_type) {
                Some(ColourType::Nclx {
                    colour_primaries,
                    transfer_characteristics,
                    matrix_coefficients,
                    full_range_flag,
                }) => Av01CodecStringParams::from_record_with_color(
                    &record,
                    CicpColorPrimaries::from_u8_opt(u8::try_from(*colour_primaries).ok()?)?,
                    CicpTransferCharacteristics::from_u8_opt(
                        u8::try_from(*transfer_characteristics).ok()?,
                    )?,
                    CicpMatrixCoefficients::from_u8_opt(u8::try_from(*matrix_coefficients).ok()?)?,
                    *full_range_flag,
                ),
                _ => Av01CodecStringParams::try_from(&record),
            }
            .ok()?;
            Some(format!("av01.{params}"))
        }
        SampleEntry::Vp9 { vpcc, .. } | SampleEntry::Vp8 { vpcc, .. } => {
            let (prefix, codec) = match entry {
                SampleEntry::Vp8 { .. } => ("vp08", VpCodec::Vp8),
                _ => ("vp09", VpCodec::Vp9),
            };
            // A malformed description has no truthful decoder declaration.
            let record = VpCodecConfigurationRecord::decode_vpcc_flexible(vpcc, codec).ok()?;
            // A short codec string implicitly declares all five default color fields.
            let defaults = VpCodecConfigurationRecord::from_codec_fields(
                record.profile,
                record.level,
                record.bit_depth,
            );
            if record == defaults {
                Some(format!(
                    "{prefix}.{:02}.{:02}.{:02}",
                    record.profile.as_u8(),
                    record.level.as_u8(),
                    record.bit_depth.as_u8()
                ))
            } else {
                Some(format!("{prefix}.{record}"))
            }
        }
        SampleEntry::Mp4a { esds, .. } => {
            let dc = esds.es_descriptor.decoder_config.as_ref()?;
            let oti = u8::from(dc.object_type_indication);
            if oti == 0x40 {
                let aot = dc
                    .decoder_specific_info
                    .as_ref()
                    .and_then(|dsi| match dsi.first().copied() {
                        Some(b) if (b >> 3) == 31 && dsi.len() >= 2 => {
                            Some(32 + (((b & 0x07) << 3) | (dsi[1] >> 5)))
                        }
                        Some(b) => Some(b >> 3),
                        None => None,
                    })
                    .filter(|&v| v > 0)
                    .unwrap_or(2);
                Some(format!("mp4a.40.{aot}"))
            } else {
                Some(format!("mp4a.{oti:02x}"))
            }
        }
        SampleEntry::Opus { .. } => Some("Opus".to_owned()),
        SampleEntry::Ac3 { .. } | SampleEntry::Eac3 { .. } => Some(entry.format().to_string()),
        _ => None,
    }
}
