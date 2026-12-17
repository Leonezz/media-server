use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("recording publication failed: {source}. Rollback errors: {}", .failures.join(", "))]
    RecordingRollback {
        source: io::Error,
        failures: Vec<String>,
    },

    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),

    #[error("http-flv client error: {0}")]
    HttpFlv(#[from] httpflv_client::errors::HttpFlvClientError),

    #[error("http-fmp4 client error: {0}")]
    HttpFmp4(#[from] httpfmp4_client::errors::HttpFmp4ClientError),

    #[error("cmaf client error: {0}")]
    Cmaf(#[from] cmaf_client::errors::CmafClientError),

    #[error("hls client error: {0}")]
    Hls(#[from] hls_client::errors::HlsClientError),

    #[error("dash client error: {0}")]
    Dash(#[from] dash_client::errors::DashClientError),

    #[error("rtmp client error: {0}")]
    Rtmp(#[from] rtmp_client::errors::RtmpClientError),

    #[error("rtsp client error: {0}")]
    Rtsp(#[from] rtsp_client::errors::RtspClientError),

    #[error("webrtc client error: {0}")]
    WebRtc(#[from] webrtc_client::errors::WebRtcClientError),

    #[error("moq client error: {0}")]
    Moq(#[from] moq_client::errors::MoqClientError),

    #[error("turn client error: {0}")]
    Turn(#[from] turn_client::errors::TurnClientError),

    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),

    #[error("flv format error: {0}")]
    FlvFormat(#[from] flv_formats::errors::FLVError),

    #[error("flv adapter error: {0}")]
    FlvAdapter(#[from] flv_adapter::errors::FlvAdapterError),

    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),

    #[error("h264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),

    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),

    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),

    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),

    #[error("encoder error: {0}")]
    Encoder(String),

    #[error("server discovery error: {0}")]
    Discovery(String),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("pipeline timed out: {0}")]
    Timeout(&'static str),

    #[error("assertions failed: {}", .0.join("; "))]
    AssertionFailed(Vec<String>),

    #[error("matrix test had {0} failing case(s)")]
    MatrixFailed(usize),
}

pub type ClientResult<T> = Result<T, ClientError>;

impl ClientError {
    pub fn is_cancelled(&self) -> bool {
        let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(self);
        while let Some(err) = cur {
            if matches!(
                err.downcast_ref::<client_utils::errors::ClientUtilsError>(),
                Some(client_utils::errors::ClientUtilsError::Cancelled)
            ) {
                return true;
            }
            cur = err.source();
        }
        false
    }
}
