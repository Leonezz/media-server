use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum OnvifFormatError {
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("XML error: {0}")]
    Xml(#[from] wire_codec::xml::XmlError),
    #[error("SOAP 1.2 fault ({code}): {reason}")]
    SoapFault {
        code: String,
        subcode: Option<String>,
        reason: String,
    },
    #[error("invalid ONVIF XML: {0}")]
    InvalidXml(&'static str),
    #[error("invalid WS-Security UsernameToken: {0}")]
    InvalidSecurity(&'static str),
}

impl Diagnostic for OnvifFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Xml(ref e) => return e.diagnostic(),
            Self::SoapFault { .. } => reason!("onvif.soap_fault"),
            Self::InvalidXml(detail) => reason!("onvif.xml", detail),
            Self::InvalidSecurity(detail) => reason!("onvif.ws_security", detail),
        })
    }
}

pub type OnvifFormatResult<T> = Result<T, OnvifFormatError>;
