use std::io;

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

    #[error("vp8 codec error: {0}")]
    Vp8(#[from] codec_vp8::errors::Vp8CodecError),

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

    #[error("invalid fragmented MP4 stream: {0}")]
    InvalidFragment(String),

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

    #[error("requested track_id {0} was not found in MP4 moov")]
    TrackNotFound(u32),

    #[error("unsupported MP4 codec or track configuration: {0}")]
    UnsupportedCodec(String),

    #[error("invalid MP4 sample table: {0}")]
    InvalidSampleTable(String),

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
            Self::Vp8(ref error) => return error.diagnostic(),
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
            Self::InvalidFragment(_) => reason!("mp4.invalid_fragment"),
            Self::DecodeVideoSample(ref e) | Self::DecodeAudioSample(ref e) => {
                return e.diagnostic();
            }
            Self::DecodeTrack(_) => reason!("mp4.decode_track"),
            Self::DecodeDescription(_) => reason!("mp4.decode_description"),
            Self::TrackHandlerMismatch { track_id, expected } => {
                reason!("mp4.track_handler_mismatch", track_id, expected)
            }
            Self::NoSupportedTracks => reason!("mp4.no_supported_tracks"),
            Self::TrackNotFound(track_id) => reason!("mp4.track_not_found", track_id),
            Self::UnsupportedCodec(_) => reason!("mp4.unsupported_codec"),
            Self::InvalidSampleTable(_) => reason!("mp4.invalid_sample_table"),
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
