use std::io;

use thiserror::Error;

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
