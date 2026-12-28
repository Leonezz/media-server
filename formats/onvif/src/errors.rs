use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Error)]
pub enum OnvifFormatError {
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("XML error: {0}")]
    Xml(#[from] wire_codec::xml::XmlError),
    #[error("SOAP 1.2 fault")]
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

// Remote fault text and identifiers are available to the caller for
// protocol handling, but must not enter a log, diagnostic or inspection tree.
impl std::fmt::Debug for OnvifFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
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
