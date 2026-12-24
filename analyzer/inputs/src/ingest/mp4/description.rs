//! Resolve a single stsd slot. File analysis can read self-contained
//! records without introducing a transport codec or synthetic config.
//! Locality and protection take precedence over every codec decision.
use std::{ops::Range, sync::Arc};

use codec_ac3::Eac3Config;
use wire_codec::WireDecode;

use codec_common::audio::AudioCodecCommon;
use codec_common::video::VideoCodecCommon;
use mp4_adapter::{errors::Mp4AdapterError, inventory::Mp4TrackCodec, track::DecodedTrackConfig};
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
/// handler checks. A parsed dec3 is shared across all uses of that slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Local {
    ProRes,
    Eac3(Arc<Eac3Config>),
}

impl Mp4Description {
    /// Valid for local playback without a transport or muxer configuration.
    pub(crate) fn file_only(&self) -> bool {
        self.local.is_some()
    }

    pub fn eac3_config(&self) -> Option<&Eac3Config> {
        match self.local.as_ref()? {
            Local::Eac3(config) => Some(config),
            Local::ProRes => None,
        }
    }
}

pub(super) fn map_inventory_codec(codec: &Mp4TrackCodec, video: Bindings) -> CodecKind {
    match codec {
        Mp4TrackCodec::H264 => video.identify(VideoCodecCommon::AVC),
        Mp4TrackCodec::Hevc => video.identify(VideoCodecCommon::HEVC),
        Mp4TrackCodec::Av1 => video.identify(VideoCodecCommon::AV1),
        Mp4TrackCodec::Vp8 => video.identify(VideoCodecCommon::VP8),
        Mp4TrackCodec::Vp9 => video.identify(VideoCodecCommon::VP9),
        Mp4TrackCodec::Aac => super::audio_codec(AudioCodecCommon::AAC),
        Mp4TrackCodec::Opus => super::audio_codec(AudioCodecCommon::OPUS),
        Mp4TrackCodec::MpegAudio => CodecKind::Unknown("MPEG Audio".to_owned()),
        Mp4TrackCodec::Ac3 => super::audio_codec(AudioCodecCommon::AC3),
        Mp4TrackCodec::Eac3 => codecs::EAC3,
        Mp4TrackCodec::ProRes => codecs::PRORES,
        Mp4TrackCodec::Encrypted { original_format } => {
            CodecKind::Unknown(format!("Encrypted ({original_format})"))
        }
        Mp4TrackCodec::Unknown(name) => CodecKind::Unknown(name.clone()),
    }
}

pub(super) fn classify(
    extent: &DescriptionExtent,
    entry: Option<&SampleEntry>,
    handler: Option<HandlerType>,
    decoded: Option<&DecodedTrackConfig>,
    failure: Option<&Mp4AdapterError>,
    video: Bindings,
) -> (CodecKind, Mp4DescriptionStatus, Option<Local>) {
    use Mp4DescriptionStatus as Status;
    let codec = match (entry, decoded) {
        (Some(SampleEntry::Eac3 { .. }), _) => codecs::EAC3,
        (Some(SampleEntry::ProRes { .. }), _) => codecs::PRORES,
        (_, Some(DecodedTrackConfig::Video { codec, .. })) => video.identify(*codec),
        (_, Some(DecodedTrackConfig::Audio { codec, .. })) => super::audio_codec(*codec),
        (_, Some(DecodedTrackConfig::MpegAudio { .. })) => {
            map_inventory_codec(&Mp4TrackCodec::MpegAudio, video)
        }
        _ => CodecKind::Unknown(extent.format.to_string()),
    };
    let mut local = None;
    let status = match entry {
        _ if matches!(failure, Some(Mp4AdapterError::NonLocalData { .. })) => Status::NonLocal,
        _ if extent.error.is_some() => Status::Invalid,
        Some(SampleEntry::Encrypted { .. }) => Status::Encrypted,
        Some(SampleEntry::Unknown { .. }) => Status::Unsupported,
        Some(SampleEntry::Eac3 { audio, dec3, .. }) => {
            match Eac3Config::decode_exact(dec3.clone()) {
                Ok(cfg)
                    if handler == Some(HandlerType::Audio)
                        && cfg.streams()[0].sample_rate() == audio.sample_rate_hz =>
                {
                    local = Some(Local::Eac3(Arc::new(cfg)));
                    Status::Supported
                }
                _ => Status::Invalid,
            }
        }
        Some(SampleEntry::ProRes { visual, .. }) => {
            if handler != Some(HandlerType::Video)
                || visual.width == 0
                || visual.height == 0
                || visual.frame_count != 1
            {
                Status::Invalid
            } else if video.get(&codec).is_none() {
                Status::Unsupported
            } else {
                local = Some(Local::ProRes);
                Status::Supported
            }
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
    (codec, status, local)
}

pub(super) fn color(entry: &SampleEntry) -> Option<VideoColor> {
    let extensions = match entry {
        SampleEntry::ProRes { visual_ext, .. }
        | SampleEntry::Avc { visual_ext, .. }
        | SampleEntry::Hevc { visual_ext, .. }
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
