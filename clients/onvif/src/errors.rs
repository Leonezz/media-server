use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum OnvifClientError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("ONVIF format error: {0}")]
    Format(#[from] onvif_formats::OnvifFormatError),
    #[error("HTTP client error: {0}")]
    Http(#[from] client_utils::errors::ClientUtilsError),
    #[error("RTSP client error: {0}")]
    Rtsp(#[from] rtsp_client::errors::RtspClientError),
    #[error("LAN multicast WS-Discovery is disabled; set allow_lan_multicast = true to opt in")]
    MulticastDisabled,
    #[error("rejected cross-origin ONVIF URL ({detail})")]
    CrossOriginRejected { detail: &'static str },
    #[error("invalid ONVIF endpoint URL: {0}")]
    InvalidUrl(&'static str),
    #[error("unexpected ONVIF SOAP response type")]
    UnexpectedResponse,
    #[error("ONVIF device exposed no compatible media profile")]
    NoProfiles,
    #[error("HTTP {status} from ONVIF device")]
    HttpStatus { status: u16 },
    #[error("ONVIF operation timed out")]
    Timeout,
}

impl Diagnostic for OnvifClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Format(ref e) => return e.diagnostic(),
            Self::Http(_) => reason!("onvif.http"),
            Self::Rtsp(ref e) => return e.diagnostic(),
            Self::MulticastDisabled => reason!("onvif.multicast_disabled"),
            Self::CrossOriginRejected { detail } => reason!("onvif.ssrf_rejected", detail),
            Self::InvalidUrl(detail) => reason!("onvif.invalid_url", detail),
            Self::UnexpectedResponse => reason!("onvif.unexpected_response"),
            Self::NoProfiles => reason!("onvif.no_profiles"),
            Self::HttpStatus { status } => reason!("onvif.http_status", status),
            Self::Timeout => reason!("onvif.timeout"),
        })
    }
}

pub type OnvifClientResult<T> = Result<T, OnvifClientError>;
