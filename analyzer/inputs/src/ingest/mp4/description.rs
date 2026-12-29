//! Resolve a single stsd slot. File analysis can read self-contained
//! records without introducing a transport codec or synthetic config.
//! Locality and protection take precedence over every codec decision.
use std::{ops::Range, sync::Arc};

use super::{AlacConfig, FlacConfig, file_audio::FileAudio};
use codec_aac::mpeg4_configuration::usac_specific_config::UsacConfig;
use codec_ac3::Eac3Config;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, Reason, reason, typed_causes, with_context};

use codec_common::audio::AudioCodecCommon;
use codec_common::video::VideoCodecCommon;
use mp4_adapter::{
    demux::DescriptionAccess,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::Mp4TrackCodec,
    track::DecodedTrackConfig,
};
use mp4_formats::boxes::{ColourType, HandlerType, SampleEntry, moov::DescriptionExtent};

use crate::{CodecKind, VideoColor, codecs, video::Bindings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4DescriptionStatus {
    Supported,
    NonLocal,
    Unsupported,
    Encrypted,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Description {
    pub index: u32,
    pub format: [u8; 4],
    pub range: Range<usize>,
    pub record: Option<Range<usize>>,
    pub status: Mp4DescriptionStatus,
    pub color: Option<VideoColor>,
    pub codec: CodecKind,
    pub(super) local: Option<Local>,
}

/// File-only descriptions have already passed locality, protection and
/// handler checks. Audio configuration is shared across all uses of a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Local {
    ProRes,
    Audio(FileAudio),
    Av2(Arc<super::av2::Description>),
}

impl Mp4Description {
    /// Valid for file analysis without a transport or muxer configuration.
    pub(crate) fn file_only(&self) -> bool {
        self.local.is_some()
    }

    pub(super) fn file_audio(&self) -> Option<&FileAudio> {
        match self.local.as_ref()? {
            Local::Audio(config) => Some(config),
            _ => None,
        }
    }
    pub fn eac3_config(&self) -> Option<&Eac3Config> {
        match self.file_audio()? {
            FileAudio::Eac3(config) => Some(config),
            _ => None,
        }
    }
    pub fn flac_config(&self) -> Option<&FlacConfig> {
        match self.file_audio()? {
            FileAudio::Flac(config) => Some(config),
            _ => None,
        }
    }
    pub fn alac_config(&self) -> Option<&AlacConfig> {
        match self.file_audio()? {
            FileAudio::Alac(config) => Some(config),
            _ => None,
        }
    }
    pub fn usac_config(&self) -> Option<&UsacConfig> {
        match self.file_audio()? {
            FileAudio::Usac(config) => Some(config),
            _ => None,
        }
    }

    /// Bounded initialization data for this exact sample description.
    pub(crate) fn av2_config(&self) -> Option<&mp4_formats::boxes::Av2CodecConfiguration> {
        match self.local.as_ref()? {
            Local::Av2(desc) => Some(&desc.config),
            _ => None,
        }
    }
}

pub(super) fn map_inventory_codec(codec: &Mp4TrackCodec, video: Bindings) -> CodecKind {
    match codec {
        Mp4TrackCodec::H264 => video.identify(VideoCodecCommon::AVC),
        Mp4TrackCodec::Hevc => video.identify(VideoCodecCommon::HEVC),
        Mp4TrackCodec::Vvc => video.identify(VideoCodecCommon::VVC),
        Mp4TrackCodec::Av1 => video.identify(VideoCodecCommon::AV1),
        Mp4TrackCodec::Av2 => video.identify(VideoCodecCommon::AV2),
        Mp4TrackCodec::Vp8 => video.identify(VideoCodecCommon::VP8),
        Mp4TrackCodec::Vp9 => video.identify(VideoCodecCommon::VP9),
        Mp4TrackCodec::Aac => super::audio_codec(AudioCodecCommon::AAC),
        Mp4TrackCodec::Usac => codecs::USAC,
        Mp4TrackCodec::Opus => super::audio_codec(AudioCodecCommon::OPUS),
        Mp4TrackCodec::MpegAudio => CodecKind::Unknown("MPEG Audio".to_owned()),
        Mp4TrackCodec::Ac3 => super::audio_codec(AudioCodecCommon::AC3),
        Mp4TrackCodec::Eac3 => codecs::EAC3,
        Mp4TrackCodec::Flac => super::audio_codec(AudioCodecCommon::FLAC),
        Mp4TrackCodec::Alac => codecs::ALAC,
        Mp4TrackCodec::ProRes => codecs::PRORES,
        Mp4TrackCodec::Encrypted { original_format } => {
            CodecKind::Unknown(format!("Encrypted ({original_format})"))
        }
        Mp4TrackCodec::Unknown(name) => CodecKind::Unknown(name.clone()),
    }
}

/// A transport adapter cannot explain why a file-only decoder rejected
/// its own configuration. Keep that error until the inventory reports it.
pub(super) enum Admission {
    Standard(Mp4DescriptionStatus),
    File(Result<Local, LocalDescriptionError>),
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub(super) enum LocalDescriptionError {
    #[error("Sample entry and handler disagree")]
    Handler {
        expected: HandlerType,
        actual: Option<HandlerType>,
    },
    #[error("Invalid E-AC-3 configuration")]
    #[context(from = codec_ac3::Ac3Error, diagnostic)]
    Dec3,
    #[error("Invalid FLAC metadata")]
    #[context(from=codec_flac::FlacError,diagnostic)]
    Flac,
    #[error("Invalid Apple Lossless magic cookie")]
    #[context(from=codec_alac::AlacError,diagnostic)]
    Alac,
    #[error("Multiple Apple Lossless channel layouts")]
    DuplicateAlacLayout,
    #[error("Unsupported Apple Lossless channel layout")]
    AlacLayout {
        record: mp4_formats::fourcc::FourCC,
        value: u32,
    },
    #[error("Channel declaration disagrees with the Apple Lossless cookie")]
    AlacChannels { declared: u16, channels: u8 },
    #[error("Explicit sampling rate conflicts with the Apple Lossless cookie")]
    AlacRate { entry_hz: f64, hz: u32 },
    #[error("FLAC audio sample entry disagrees with STREAMINFO")]
    FlacEntry {
        entry_channels: u16,
        channels: u16,
        entry_bits: u16,
        bits: u16,
        entry_hz: u32,
        hz: u32,
    },
    #[error("E-AC-3 sample rates disagree")]
    Rate { entry_hz: u32, dec3_hz: u32 },
    #[error("Invalid visual sample entry")]
    Visual {
        codec: &'static str,
        width: u16,
        height: u16,
        frame_count: u16,
    },
}

impl LocalDescriptionError {
    pub(super) fn status(&self) -> Mp4DescriptionStatus {
        if matches!(self, Self::AlacLayout { .. })
            || typed_causes::<codec_alac::AlacError>(self)
                .any(codec_alac::AlacError::is_unsupported)
        {
            return Mp4DescriptionStatus::Unsupported;
        }
        if typed_causes::<codec_flac::FlacError>(self).any(|cause| {
            matches!(
                cause,
                codec_flac::FlacError::NonAudio
                    | codec_flac::FlacError::MaskUnknown(_)
                    | codec_flac::FlacError::MetadataCount(_)
                    | codec_flac::FlacError::MetadataBytes(_)
            )
        }) {
            return Mp4DescriptionStatus::Unsupported;
        }
        Mp4DescriptionStatus::Invalid
    }
}

impl Diagnostic for LocalDescriptionError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Dec3(source) => source.diagnostic_or("mp4.dec3"),
            Self::Flac(source) => source.diagnostic_or("mp4.flac_metadata"),
            Self::Alac(source) => source.diagnostic_or("mp4.alac_cookie"),
            Self::DuplicateAlacLayout => reason!("mp4.alac_multiple_layouts"),
            Self::AlacLayout { record, value } => reason!(
                "mp4.alac_layout",
                record = u32::from_be_bytes(record.0),
                value = *value
            ),
            Self::AlacChannels { declared, channels } => {
                reason!(
                    "mp4.alac_channels",
                    declared = *declared,
                    channels = *channels
                )
            }
            Self::AlacRate { entry_hz, hz } => {
                reason!(
                    "mp4.alac_rate",
                    entry_hz = *entry_hz as u32,
                    fractional = entry_hz.fract() != 0.0,
                    hz = *hz
                )
            }
            Self::FlacEntry {
                entry_channels,
                channels,
                entry_bits,
                bits,
                entry_hz,
                hz,
            } => reason!(
                "mp4.flac_entry",
                entry_channels = *entry_channels,
                channels = *channels,
                entry_bits = *entry_bits,
                bits = *bits,
                entry_hz = *entry_hz,
                hz = *hz
            ),
            Self::Rate { entry_hz, dec3_hz } => {
                reason!("mp4.eac3_rate", entry_hz = *entry_hz, dec3_hz = *dec3_hz)
            }
            Self::Handler { expected, actual } => {
                let code =
                    |handler| u32::from_be_bytes(mp4_formats::fourcc::FourCC::from(handler).0);
                let reason = reason!("mp4.sample_handler", expected = code(*expected));
                match actual {
                    Some(handler) => reason.field("actual", code(*handler)),
                    None => reason.field("missing", true),
                }
            }
            Self::Visual {
                codec,
                width,
                height,
                frame_count,
            } => reason!(
                "mp4.visual_entry",
                codec = *codec,
                width = *width,
                height = *height,
                frame_count = *frame_count
            ),
        })
    }
}

fn check_handler(
    actual: Option<HandlerType>,
    expected: HandlerType,
) -> Result<(), LocalDescriptionError> {
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(LocalDescriptionError::Handler { actual, expected })
    }
}

fn eac3(
    handler: Option<HandlerType>,
    entry_hz: u32,
    dec3: tokio_util::bytes::Bytes,
) -> Result<Local, LocalDescriptionError> {
    check_handler(handler, HandlerType::Audio)?;
    let config = Eac3Config::decode_exact(dec3)?;
    let dec3_hz = config.streams()[0].sample_rate();
    if entry_hz != dec3_hz {
        return Err(LocalDescriptionError::Rate { entry_hz, dec3_hz });
    }
    Ok(Local::Audio(FileAudio::Eac3(Arc::new(config))))
}

fn check_visual(
    handler: Option<HandlerType>,
    visual: &mp4_formats::boxes::VisualSampleEntryHeader,
    codec: &'static str,
) -> Result<(), LocalDescriptionError> {
    check_handler(handler, HandlerType::Video)?;
    let (width, height, frame_count) = (visual.width, visual.height, visual.frame_count);
    if width == 0 || height == 0 || frame_count != 1 {
        return Err(LocalDescriptionError::Visual {
            codec,
            width,
            height,
            frame_count,
        });
    }
    Ok(())
}

pub(super) fn classify(
    extent: &DescriptionExtent,
    entry: Option<&SampleEntry>,
    handler: Option<HandlerType>,
    decoded: Option<&DecodedTrackConfig>,
    access: Option<&Mp4AdapterResult<DescriptionAccess>>,
    video: Bindings,
) -> (CodecKind, Admission) {
    use Mp4DescriptionStatus as Status;
    let failure = access.and_then(|result| result.as_ref().err());
    let codec = match (entry, decoded) {
        _ if matches!(access, Some(Ok(DescriptionAccess::Usac(_)))) => codecs::USAC,
        (Some(SampleEntry::Eac3 { .. }), _) => codecs::EAC3,
        (Some(SampleEntry::Flac { .. }), _) => super::audio_codec(AudioCodecCommon::FLAC),
        _ if extent.format == mp4_formats::fourcc::FourCC::ALAC => codecs::ALAC,
        (Some(SampleEntry::ProRes { .. }), _) => codecs::PRORES,
        (Some(SampleEntry::Vvc { .. }), _) => codecs::VVC,
        (Some(SampleEntry::Av2 { .. }), _) => codecs::AV2,
        (_, Some(DecodedTrackConfig::Video { codec, .. })) => video.identify(*codec),
        (_, Some(DecodedTrackConfig::Audio { codec, .. })) => super::audio_codec(*codec),
        (_, Some(DecodedTrackConfig::MpegAudio { .. })) => {
            map_inventory_codec(&Mp4TrackCodec::MpegAudio, video)
        }
        _ => CodecKind::Unknown(extent.format.to_string()),
    };
    let status = match entry {
        _ if matches!(failure, Some(Mp4AdapterError::NonLocalData { .. })) => Status::NonLocal,
        _ if extent.error.as_ref().is_some_and(|e| {
            typed_causes::<mp4_formats::errors::Mp4FormatError>(e).any(|cause| {
                matches!(
                    cause,
                    mp4_formats::errors::Mp4FormatError::UnsupportedVersion {
                        box_type: mp4_formats::fourcc::FourCC::DFLA
                            | mp4_formats::fourcc::FourCC::ALAC
                            | mp4_formats::fourcc::FourCC::CHAN,
                        ..
                    }
                )
            })
        }) =>
        {
            Status::Unsupported
        }
        _ if extent.error.is_some() => Status::Invalid,
        Some(SampleEntry::Encrypted { .. }) => Status::Encrypted,
        Some(SampleEntry::Unknown { .. } | SampleEntry::Vvc { .. }) => Status::Unsupported,
        // File-only decoders also need every essential transformation.
        _ if matches!(
            failure,
            Some(Mp4AdapterError::UnsupportedEssentialGroup { .. })
        ) =>
        {
            Status::Unsupported
        }
        Some(SampleEntry::Mp4a { .. })
            if let Some(Ok(DescriptionAccess::Usac(config))) = access =>
        {
            return (
                codec,
                Admission::File(Ok(Local::Audio(FileAudio::Usac(config.clone())))),
            );
        }
        Some(SampleEntry::Alac {
            audio,
            alac,
            chan,
            chnl,
            ..
        }) => {
            let config = check_handler(handler, HandlerType::Audio)
                .and_then(|()| AlacConfig::parse(audio, alac, chan.as_ref(), chnl.as_ref()))
                .map(|v| Local::Audio(FileAudio::Alac(Arc::new(v))));
            return (codec, Admission::File(config));
        }
        Some(SampleEntry::Flac { audio, dfla, .. }) => {
            let config = check_handler(handler, HandlerType::Audio)
                .and_then(|()| FlacConfig::parse(audio, dfla.metadata().clone()))
                .map(|v| Local::Audio(FileAudio::Flac(Arc::new(v))));
            return (codec, Admission::File(config));
        }
        Some(SampleEntry::Eac3 { audio, dec3, .. }) => {
            return (
                codec,
                Admission::File(eac3(handler, audio.sample_rate_hz, dec3.clone())),
            );
        }
        Some(SampleEntry::ProRes { visual, .. }) => {
            let result = check_visual(handler, visual, "ProRes").map(|()| Local::ProRes);
            if result.is_ok() && video.get(&codec).is_none() {
                Status::Unsupported
            } else {
                return (codec, Admission::File(result));
            }
        }
        Some(SampleEntry::Av2 {
            visual,
            config,
            pixi,
            ..
        }) if video.get(&codec).is_some() => {
            let result = check_visual(handler, visual, "AV2").map(|()| {
                Local::Av2(Arc::new(super::av2::Description {
                    config: config.clone(),
                    pixi: pixi.clone(),
                }))
            });
            return (codec, Admission::File(result));
        }
        _ if decoded.is_some() => Status::Supported,
        _ if failure.is_some_and(|e| {
            typed_causes::<Mp4AdapterError>(e).any(|cause| {
                matches!(
                    cause,
                    Mp4AdapterError::UnsupportedCodec(_)
                        | Mp4AdapterError::UnsupportedAudioObjectType { .. }
                        | Mp4AdapterError::UnsupportedEsdsObjectType { .. }
                )
            })
        }) =>
        {
            Status::Unsupported
        }
        _ => Status::Invalid,
    };
    (codec, Admission::Standard(status))
}

pub(super) fn color(entry: &SampleEntry) -> Option<VideoColor> {
    let extensions = match entry {
        SampleEntry::ProRes { visual_ext, .. }
        | SampleEntry::Avc { visual_ext, .. }
        | SampleEntry::Hevc { visual_ext, .. }
        | SampleEntry::Vvc { visual_ext, .. }
        | SampleEntry::Av2 { visual_ext, .. }
        | SampleEntry::Vp8 { visual_ext, .. }
        | SampleEntry::Vp9 { visual_ext, .. }
        | SampleEntry::Av1 { visual_ext, .. } => visual_ext,
        _ => return None,
    };
    match extensions.colr.as_ref()?.colour_type {
        ColourType::Nclx {
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range_flag,
        } => Some(VideoColor::new(
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range_flag,
        )),
        ColourType::Nclc {
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
        } => Some(VideoColor {
            primaries: Some(colour_primaries),
            transfer: Some(transfer_characteristics),
            matrix: Some(matrix_coefficients),
            full_range: None,
        }),
        _ => None,
    }
}
