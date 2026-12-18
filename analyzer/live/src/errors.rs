use thiserror::Error;

/// Safe capture hints shared by the headless and graphical clients.
pub const MISSING_INIT: &str = "No MP4 initialization (moov). Open the HLS/DASH manifest, or open the local fragment with its matching initialization file (--init).";
pub const MISSING_FRAGMENT: &str = "Media data (mdat) without a fragment header (moof). Open regular MP4 locally, or use a fragmented MP4 stream.";

#[derive(Debug, Error)]
pub enum LiveCaptureError {
    #[error("invalid stream URL: {0}")]
    InvalidUrl(String),

    #[error("Strip transport requires HTTP-FLV, HTTP-fMP4, HLS or DASH")]
    StripTransportUnsupported,

    #[error("timed out waiting for capture to stop")]
    StopTimeout,

    #[error("WHIP and WHEP capture is not supported")]
    UnsupportedWebRtc,

    #[error(
        "unsupported protocol scheme `{0}` (supported: HTTP-FLV, HTTP-fMP4, HLS, DASH, RTMP, RTSP, MoQ)"
    )]
    UnsupportedScheme(String),

    #[error("client session error: {0}")]
    ClientFailed(String),
}

pub type LiveCaptureResult<T> = Result<T, LiveCaptureError>;
