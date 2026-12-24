//! Resolve a single stsd slot. File analysis can read self-contained
//! pictures without introducing a transport codec or synthetic config.
//! Locality and protection take precedence over every codec decision.
use std::ops::Range;

use codec_common::audio::AudioCodecCommon;
use codec_common::video::VideoCodecCommon;
use mp4_adapter::{errors::Mp4AdapterError, inventory::Mp4TrackCodec, track::DecodedTrackConfig};
use mp4_formats::boxes::{ColourType, HandlerType, SampleEntry, moov::DescriptionExtent};

use crate::{CodecKind, FrameKind, VideoColor, codecs, video::Bindings};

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
}

impl Mp4Description {
    /// Local records bypass the transport interpreter only after admission.
    pub(super) fn local_kind(&self) -> Option<FrameKind> {
        if self.status != Mp4DescriptionStatus::Supported {
            return None;
        }
        match self.codec.id()? {
            codecs::PRORES_ID => Some(FrameKind::VideoKey),
            _ => None,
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
        Mp4TrackCodec::Eac3 => CodecKind::Unknown("E-AC-3".to_owned()),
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
) -> (CodecKind, Mp4DescriptionStatus) {
    use Mp4DescriptionStatus as Status;
    let codec = match (entry, decoded) {
        (Some(SampleEntry::ProRes { .. }), _) => codecs::PRORES,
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
        Some(SampleEntry::Unknown { .. }) => Status::Unsupported,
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
    (codec, status)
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
