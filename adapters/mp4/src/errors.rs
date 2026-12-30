use std::io;

use mp4_formats::fourcc::FourCC;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum Mp4AdapterError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("mp4 format error: {0}")]
    Format(#[from] mp4_formats::errors::Mp4FormatError),

    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),

    #[error("h264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),

    #[error("hevc codec error: {0}")]
    Hevc(#[from] codec_hevc::errors::HevcCodecError),

    #[error("av1 codec error: {0}")]
    Av1(#[from] codec_av1::errors::Av1CodecError),

    #[context(from = codec_av2::errors::Av2CodecError, diagnostic)]
    #[error("AV2 temporal unit assembly failed")]
    Av2,

    #[error("invalid AV2 manifest codec at list index {index}")]
    InvalidAv2Codec {
        index: usize,
        #[source]
        source: wire_codec::TextFieldError,
    },

    #[error("AV2 manifest declaration does not match the selected video track {track_id:?}")]
    Av2ManifestMismatch { track_id: Option<u32> },

    #[error("AV2 file is missing the av02 brand in ftyp")]
    MissingAv2Brand,

    #[error("AV2 sample does not match its active decoder parameters or presentation properties")]
    Av2ConfigurationMismatch,

    #[error(
        "AV2 output {actual_width}x{actual_height} exceeds the sample entry's {width}x{height} maximum"
    )]
    Av2SampleDimensions {
        width: u16,
        height: u16,
        actual_width: u32,
        actual_height: u32,
    },

    #[error("AV2 sample sync declaration disagrees with its random access point")]
    Av2SyncMismatch,

    #[error("AV2 temporal points at the same presentation time disagree at offset {offset}")]
    Av2TemporalPointConflict { offset: usize },

    #[error("AV2 dependent sample does not follow the last committed temporal unit")]
    Av2Discontinuity,

    #[error("vp8 codec error: {0}")]
    Vp8(#[from] codec_vp8::errors::Vp8CodecError),

    #[error("a VP8 sample in MP4 must contain a displayed frame")]
    InvisibleVp8Sample,

    #[error("aac codec error: {0}")]
    Aac(#[from] codec_aac::errors::AACCodecError),

    #[error("opus codec error: {0}")]
    Opus(#[from] codec_opus::errors::OpusCodecError),

    #[error("invalid AC-3 configuration: {0}")]
    Ac3(#[from] codec_ac3::Ac3Error),

    #[error("audio sample rate mismatch: declared {declared} Hz, got {actual} Hz")]
    AudioRateMismatch { declared: u32, actual: u32 },

    #[error("audio sample contradicts its {codec} description")]
    AudioConfigMismatch { codec: &'static str },

    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),

    #[error("missing required moov box in MP4 file")]
    MissingMoov,

    #[error(
        "mdat without a preceding moof on a non-seekable input. Open a regular MP4 as a file or provide a fragmented stream"
    )]
    MissingMoof,

    #[error(
        "MP4 layout requires random access ({layout}). Use a file path or stream fragmented MP4"
    )]
    SeekRequired { layout: &'static str },

    #[error("invalid fragmented MP4 stream: {0}")]
    InvalidFragment(String),

    #[error("unexpected EOF in MP4 box at byte {offset} ({buffered} bytes buffered)")]
    TruncatedBox { offset: u64, buffered: usize },
    #[error("unexpected EOF at byte {offset} waiting for fragment mdat")]
    TruncatedFragment { offset: u64 },

    #[error("invalid fragment layout at {0}")]
    FragmentLayout(#[from] crate::fragment::FragmentIssue),

    #[context]
    #[error("could not decode MP4 track")]
    DecodeTrack,

    #[context]
    #[error("could not decode MP4 sample description")]
    DecodeDescription,

    #[context]
    #[error("could not decode MP4 video sample")]
    DecodeVideoSample,

    #[context]
    #[error("could not decode MP4 audio sample")]
    DecodeAudioSample,

    #[error("track {track_id} is not a {expected} track")]
    TrackHandlerMismatch {
        track_id: u32,
        expected: &'static str,
    },

    #[error("no supported video or audio tracks found in MP4 file")]
    NoSupportedTracks,

    #[error("MP4 {kind} sample has no track configuration")]
    MissingTrackConfiguration { kind: &'static str },

    #[error("requested track_id {0} was not found in MP4 moov")]
    TrackNotFound(u32),

    #[error("MP4 track {0} contains no samples")]
    EmptyTrack(u32),

    #[error("video sample entry changed after the track was committed")]
    VideoConfigurationChanged,

    #[error("audio sample entry changed after the track was committed")]
    AudioConfigurationChanged,

    #[error("unsupported MP4 codec or track configuration: {0}")]
    UnsupportedCodec(String),

    #[error("incompatible {box_type} brands for ISO BMFF live DASH MPEG audio")]
    DashAudioBrand {
        box_type: mp4_formats::fourcc::FourCC,
    },

    #[error(
        "track {track_id} description {description_index} conflicts with the DASH MPEG audio declaration"
    )]
    DashAudioDescription {
        track_id: u32,
        description_index: usize,
    },

    #[error("unsupported mp4a objectTypeIndication {oti:#04x}")]
    UnsupportedEsdsObjectType { oti: u8 },

    #[error("unsupported MPEG-4 audio object type {aot}")]
    UnsupportedAudioObjectType { aot: u8 },

    #[error("track {track_id} requires unsupported essential sample group {grouping_type}")]
    UnsupportedEssentialGroup {
        track_id: u32,
        grouping_type: FourCC,
    },

    #[error("track {track_id} data reference {index} does not identify local media")]
    NonLocalData { track_id: u32, index: u16 },

    #[error("invalid MP4 sample table: {0}")]
    InvalidSampleTable(String),

    #[error("track {track_id} is encrypted with scheme '{scheme}' (missing key)")]
    EncryptedTrack {
        track_id: u32,
        scheme: mp4_formats::fourcc::FourCC,
        kid: [u8; 16],
    },

    #[error("CENC protection error: {0}")]
    CencError(String),

    #[error(
        "MP4 sample out of bounds (track {track_id}, sample {sample_index}, offset {offset}, size {size}, file_len {file_len})"
    )]
    SampleOutOfBounds {
        track_id: u32,
        sample_index: usize,
        offset: u64,
        size: u32,
        file_len: u64,
    },
}

pub type Mp4AdapterResult<T> = Result<T, Mp4AdapterError>;

impl Mp4AdapterError {
    /// The sample entry itself is valid but cannot apply to the committed track.
    pub fn requires_new_init(&self) -> bool {
        matches!(
            self,
            Self::VideoConfigurationChanged | Self::AudioConfigurationChanged
        )
    }

    /// The input ended in a partial top-level box or between moof and mdat.
    pub fn is_truncated_fragment(&self) -> bool {
        matches!(
            self,
            Self::TruncatedBox { .. } | Self::TruncatedFragment { .. }
        )
    }
}

impl Diagnostic for Mp4AdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Format(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::CodecCommon(ref error) => return error.diagnostic(),
            Self::H264(ref error) => return error.diagnostic(),
            Self::Hevc(ref error) => return error.diagnostic(),
            Self::Av1(ref error) => return error.diagnostic(),
            Self::Av2(ref error) => return error.diagnostic(),
            Self::InvalidAv2Codec { index, ref source } => {
                return source.diagnostic().map(|r| r.field("codec_index", index));
            }
            Self::Av2ManifestMismatch { track_id } => {
                let reason = reason!("mp4.av2_manifest_mismatch");
                match track_id {
                    Some(id) => reason.field("track_id", id),
                    None => reason,
                }
            }
            Self::MissingAv2Brand => reason!("mp4.missing_av2_brand"),
            Self::Av2ConfigurationMismatch => reason!("mp4.av2_config_mismatch"),
            Self::Av2SampleDimensions {
                width,
                height,
                actual_width,
                actual_height,
            } => reason!(
                "mp4.av2_sample_dimensions",
                width,
                height,
                actual_width,
                actual_height
            ),
            Self::Av2SyncMismatch => reason!("mp4.av2_sync_mismatch"),
            Self::Av2TemporalPointConflict { offset } => {
                reason!("mp4.av2_temporal_point_conflict", offset)
            }
            Self::Av2Discontinuity => reason!("mp4.av2_input_discontinuity"),
            Self::Vp8(ref error) => return error.diagnostic(),
            Self::InvisibleVp8Sample => reason!("mp4.invisible_vp8_sample"),
            Self::Aac(ref error) => return error.diagnostic(),
            Self::Opus(ref error) => return error.diagnostic(),
            Self::Ac3(ref error) => return error.diagnostic(),
            Self::AudioRateMismatch { declared, actual } => reason!(
                "mp4.audio_rate_mismatch",
                declared_hz = declared,
                actual_hz = actual
            ),
            Self::AudioConfigMismatch { codec } => reason!("mp4.audio_config_mismatch", codec),
            Self::MissingMoov => reason!("mp4.missing_moov"),
            Self::MissingMoof => reason!("mp4.missing_moof"),
            Self::SeekRequired { layout } => reason!("mp4.seek_required", layout),
            Self::InvalidFragment(_) => reason!("mp4.invalid_fragment"),
            Self::TruncatedBox { offset, buffered } => {
                reason!("mp4.truncated_box", offset, buffered)
            }
            Self::TruncatedFragment { offset } => reason!("mp4.missing_mdat", offset),
            Self::FragmentLayout(ref issue) => reason!(
                "mp4.fragment_layout",
                track_id = issue.track_id,
                traf = issue.traf,
                run = issue.run,
                sample = issue.sample
            ),
            Self::DecodeVideoSample(ref e) | Self::DecodeAudioSample(ref e) => {
                return e.diagnostic();
            }
            Self::DecodeTrack(_) => reason!("mp4.decode_track"),
            Self::DecodeDescription(_) => reason!("mp4.decode_description"),
            Self::TrackHandlerMismatch { track_id, expected } => {
                reason!("mp4.track_handler_mismatch", track_id, expected)
            }
            Self::NoSupportedTracks => reason!("mp4.no_supported_tracks"),
            Self::MissingTrackConfiguration { kind } => {
                reason!("mp4.missing_track_configuration", kind)
            }
            Self::TrackNotFound(track_id) => reason!("mp4.track_not_found", track_id),
            Self::EmptyTrack(track_id) => reason!("mp4.empty_track", track_id),
            Self::UnsupportedEsdsObjectType { oti } => {
                reason!("mp4.unsupported_esds_object_type", oti)
            }
            Self::UnsupportedAudioObjectType { aot } => {
                reason!("mp4.unsupported_audio_object_type", aot)
            }
            Self::UnsupportedEssentialGroup {
                track_id,
                grouping_type,
            } => reason!(
                "mp4.unsupported_essential_group",
                track_id,
                grouping_type = grouping_type.to_be_u32()
            ),
            Self::UnsupportedCodec(_) => reason!("mp4.unsupported_codec"),
            Self::DashAudioBrand { box_type } => {
                reason!("mp4.dash_audio_brand", box_type = box_type.to_be_u32())
            }
            Self::DashAudioDescription {
                track_id,
                description_index,
            } => {
                reason!("mp4.dash_audio_description", track_id, description_index)
            }
            Self::VideoConfigurationChanged => reason!("mp4.video_configuration_changed"),
            Self::AudioConfigurationChanged => reason!("mp4.audio_configuration_changed"),
            Self::NonLocalData { track_id, index } => {
                reason!("mp4.non_local_data", track_id, index)
            }
            Self::InvalidSampleTable(_) => reason!("mp4.invalid_sample_table"),
            Self::EncryptedTrack {
                track_id, scheme, ..
            } => {
                let scheme_name = if scheme == mp4_formats::fourcc::FourCC::CENC {
                    "cenc"
                } else if scheme == mp4_formats::fourcc::FourCC::CBCS {
                    "cbcs"
                } else {
                    "unknown"
                };
                reason!("mp4.encrypted_track", track_id, scheme = scheme_name)
            }
            Self::CencError(_) => reason!("mp4.cenc_error"),
            Self::SampleOutOfBounds {
                track_id,
                sample_index,
                offset,
                size,
                file_len,
            } => reason!(
                "mp4.sample_out_of_bounds",
                track_id,
                sample_index,
                offset,
                size,
                file_len
            ),
        })
    }
}
