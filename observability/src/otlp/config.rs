use url::Url;
use yams_diagnostics::{Diagnostic, Reason, reason};

/// Keep endpoint query parameters private to the exporter.
#[derive(Clone)]
pub struct OtlpEndpoint(pub(super) Url);

#[derive(Debug, thiserror::Error)]
pub enum InvalidEndpoint {
    #[error("malformed collector URL")]
    Parse(#[from] url::ParseError),
    #[error("expected an HTTP(S) collector host")]
    Transport,
    #[error("collector URL contains userinfo")]
    Credentials,
    #[error("collector URL contains a fragment")]
    Fragment,
    #[error("collector port cannot be zero")]
    ZeroPort,
}

impl Diagnostic for InvalidEndpoint {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Parse(_) => reason!("otlp.endpoint_parse"),
            Self::Transport => reason!("otlp.endpoint_transport"),
            Self::Credentials => reason!("otlp.endpoint_credentials"),
            Self::Fragment => reason!("otlp.endpoint_fragment"),
            Self::ZeroPort => reason!("otlp.endpoint_port"),
        })
    }
}

impl OtlpEndpoint {
    pub fn from_base(raw: &str) -> Result<Self, InvalidEndpoint> {
        let mut endpoint = Self::parse(raw)?;
        let path = format!("{}/v1/traces", endpoint.0.path().trim_end_matches('/'));
        endpoint.0.set_path(&path);
        Ok(endpoint)
    }

    pub fn from_traces(raw: &str) -> Result<Self, InvalidEndpoint> {
        let mut endpoint = Self::parse(raw)?;
        if endpoint.0.path() == "/" {
            endpoint.0.set_path("/v1/traces");
        }
        Ok(endpoint)
    }

    fn parse(raw: &str) -> Result<Self, InvalidEndpoint> {
        let url = Url::parse(raw)?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err(InvalidEndpoint::Transport);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidEndpoint::Credentials);
        }
        if url.fragment().is_some() {
            return Err(InvalidEndpoint::Fragment);
        }
        if url.port() == Some(0) {
            return Err(InvalidEndpoint::ZeroPort);
        }
        Ok(Self(url))
    }

    pub fn public_url(&self) -> &str {
        &self.0[..url::Position::AfterPath]
    }
}

#[derive(Clone)]
pub struct OtlpConfig {
    pub enabled: bool,
    pub endpoint: OtlpEndpoint,
    pub service_name: String,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: OtlpEndpoint::from_traces("http://127.0.0.1:4318/v1/traces").unwrap(),
            service_name: "yam_server".to_owned(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_endpoint_preserves_the_url_parse_error() {
        let Err(error) = OtlpEndpoint::from_base("http://host:PRIVATE/") else {
            panic!("non-numeric port was accepted")
        };
        assert!(matches!(
            error,
            InvalidEndpoint::Parse(url::ParseError::InvalidPort)
        ));
        assert!(yams_diagnostics::find_source::<url::ParseError>(&error).is_some());
        assert!(!format!("{error} {error:?}").contains("PRIVATE"));
    }
}
