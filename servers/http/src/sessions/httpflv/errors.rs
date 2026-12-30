use std::io;

use codec_common::audio::AudioCodecCommon;
use flv_adapter::errors::FlvAdapterError;
use flv_formats::errors::FLVError;
use stream_center::errors::StreamCenterError;
use thiserror::Error;
use yams_diagnostics::with_context;

use crate::sessions::lookahead::LookaheadLimit;

#[with_context]
#[derive(Debug, Error)]
pub enum HttpFlvSessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("no compatible tracks for this FLV mode")]
    NoCompatibleTracks,
    #[error("standard FLV cannot carry {0:?} audio, use flv=enhanced or tracks=video for AVC only")]
    UnsupportedStandardAudio(AudioCodecCommon),
    #[error(
        "{0:?} audio arrived after the video-only FLV header, reconnect or select tracks=video"
    )]
    LateAudioTrack(AudioCodecCommon),
    #[context]
    #[error("timed out waiting for stream center response")]
    ControlTimeout,
    #[context(from = LookaheadLimit, diagnostic)]
    #[error("initial codec lookahead buffer exceeded budget")]
    LookaheadOverflow,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center process event failed: {0:?}")]
    StreamCenterError(#[from] StreamCenterError),
    #[context(from = FLVError, diagnostic)]
    #[error("HTTP-FLV tag encoding failed")]
    FlvError,
    #[context(from = FlvAdapterError, diagnostic)]
    #[error("HTTP-FLV media conversion failed")]
    FlvAdapterError,
}

pub type HttpFlvSessionResult<T> = Result<T, HttpFlvSessionError>;
