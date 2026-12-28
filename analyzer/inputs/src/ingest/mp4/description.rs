//! Resolve a single stsd slot. File analysis can read self-contained
//! records without introducing a transport codec or synthetic config.
//! Locality and protection take precedence over every codec decision.
use std::{ops::Range, sync::Arc};

use codec_ac3::Eac3Config;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use codec_common::audio::AudioCodecCommon;
use codec_common::video::VideoCodecCommon;
use mp4_adapter::{errors::Mp4AdapterError, inventory::Mp4TrackCodec, track::DecodedTrackConfig};
use mp4_formats::{
    boxes::{ColourType, HandlerType, SampleEntry, moov::DescriptionExtent},
    descriptors::{ObjectTypeIndication, StreamType},
    fourcc::FourCC,
};

use crate::{CodecKind, VideoColor, codecs, video::Bindings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4DescriptionStatus {
    Supported,
    NonLocal,
    Unsupported,
    Encrypted,
    Invalid,
}

/// The two independent codes from this slot's DecoderConfigDescriptor.
/// The optional decoder-specific payload remains a range in the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4EsDeclaration {
    pub object_type: ObjectTypeIndication,
    pub stream_type: StreamType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Description {
    pub index: u32,
    pub format: [u8; 4],
    pub range: Range<usize>,
    pub record: Option<Range<usize>>,
    pub es: Option<Mp4EsDeclaration>,
    pub status: Mp4DescriptionStatus,
    pub color: Option<VideoColor>,
    pub codec: CodecKind,
    pub(super) local: Option<Local>,
}

/// File-only descriptions have already passed locality, protection and
/// handler checks. A parsed dec3 is shared across all uses of that slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Local {
    IntraVideo,
    MpegHeaders,
    Eac3(Arc<Eac3Config>),
    Av2(Arc<super::av2::Description>),
}

impl Mp4Description {
    /// File analysis without a transport or muxer configuration.
    pub(crate) fn file_only(&self) -> bool {
        self.local.is_some()
    }

    pub fn eac3_config(&self) -> Option<&Eac3Config> {
        match self.local.as_ref()? {
            Local::Eac3(config) => Some(config),
            Local::IntraVideo | Local::MpegHeaders | Local::Av2(_) => None,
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

/// A protected entry identifies the original format even when its bytes
/// cannot be interpreted. Never promote this hint to an admitted codec.
pub(super) fn is_avc_or_hevc(format: FourCC, entry: Option<&SampleEntry>) -> bool {
    let format = match entry {
        Some(SampleEntry::Encrypted {
            format: FourCC::ENCV,
            sinf,
            ..
        }) => sinf.frma.data_format,
        _ => format,
    };
    matches!(
        format,
        FourCC::AVC1 | FourCC::AVC3 | FourCC::HVC1 | FourCC::HEV1
    )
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
        Mp4TrackCodec::Opus => super::audio_codec(AudioCodecCommon::OPUS),
        Mp4TrackCodec::MpegAudio => CodecKind::Unknown("MPEG Audio".to_owned()),
        Mp4TrackCodec::Ac3 => super::audio_codec(AudioCodecCommon::AC3),
        Mp4TrackCodec::Eac3 => codecs::EAC3,
        Mp4TrackCodec::Mpeg2Video => codecs::MPEG2_VIDEO,
        Mp4TrackCodec::Mpeg4Visual => codecs::MPEG4_VISUAL,
        Mp4TrackCodec::Mjpeg => codecs::MJPEG,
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
    #[error("E-AC-3 sample rates disagree")]
    Rate { entry_hz: u32, dec3_hz: u32 },
    #[error("Invalid visual sample entry")]
    Visual {
        format: FourCC,
        width: u16,
        height: u16,
        frame_count: u16,
    },
}

impl Diagnostic for LocalDescriptionError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Dec3(source) => source.diagnostic_or("mp4.dec3"),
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
                format,
                width,
                height,
                frame_count,
            } => reason!(
                "mp4.visual_entry",
                format = u32::from_be_bytes(format.0),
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
    Ok(Local::Eac3(Arc::new(config)))
}

fn check_visual(
    handler: Option<HandlerType>,
    visual: &mp4_formats::boxes::VisualSampleEntryHeader,
    format: FourCC,
) -> Result<(), LocalDescriptionError> {
    check_handler(handler, HandlerType::Video)?;
    let (width, height, frame_count) = (visual.width, visual.height, visual.frame_count);
    if width == 0 || height == 0 || frame_count != 1 {
        return Err(LocalDescriptionError::Visual {
            format,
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
    failure: Option<&Mp4AdapterError>,
    video: Bindings,
) -> (CodecKind, Admission) {
    use Mp4DescriptionStatus as Status;
    let codec = match (entry, decoded) {
        (Some(SampleEntry::Eac3 { .. }), _) => codecs::EAC3,
        (Some(SampleEntry::Mp4v { esds, .. }), _) => {
            map_inventory_codec(&Mp4TrackCodec::declared_mp4v(handler, esds), video)
        }
        (Some(SampleEntry::QuickTimeVideo { kind, .. }), _) => {
            map_inventory_codec(&(*kind).into(), video)
        }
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
        Some(SampleEntry::Mp4v { visual, .. }) => {
            if crate::video::mpeg_headers(&codec) && video.get(&codec).is_some() {
                let result =
                    check_visual(handler, visual, extent.format).map(|()| Local::MpegHeaders);
                return (codec, Admission::File(result));
            }
            Status::Unsupported
        }
        Some(SampleEntry::Eac3 { audio, dec3, .. }) => {
            return (
                codec,
                Admission::File(eac3(handler, audio.sample_rate_hz, dec3.clone())),
            );
        }
        Some(SampleEntry::QuickTimeVideo { visual, .. }) => {
            let result = check_visual(handler, visual, extent.format).map(|()| Local::IntraVideo);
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
            let result = check_visual(handler, visual, extent.format).map(|()| {
                Local::Av2(Arc::new(super::av2::Description {
                    config: config.clone(),
                    pixi: pixi.clone(),
                }))
            });
            return (codec, Admission::File(result));
        }
        _ if decoded.is_some() => Status::Supported,
        _ if matches!(
            failure,
            Some(
                Mp4AdapterError::UnsupportedCodec(_)
                    | Mp4AdapterError::UnsupportedAudioObjectType { .. }
                    | Mp4AdapterError::UnsupportedEsdsObjectType { .. }
            )
        ) =>
        {
            Status::Unsupported
        }
        _ => Status::Invalid,
    };
    (codec, Admission::Standard(status))
}

pub(super) fn color(entry: &SampleEntry) -> Option<VideoColor> {
    let extensions = match entry {
        SampleEntry::QuickTimeVideo { visual_ext, .. }
        | SampleEntry::Mp4v { visual_ext, .. }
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
