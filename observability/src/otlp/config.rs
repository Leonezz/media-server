use url::Url;

/// The exporter uses a plain HTTP connection. Keep query parameters private to it.
#[derive(Clone)]
pub struct OtlpEndpoint(pub(super) Url);

#[derive(Debug, thiserror::Error)]
#[error("expected an HTTP collector URL without userinfo or fragment")]
pub struct InvalidEndpoint;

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
        let url = Url::parse(raw).map_err(|_| InvalidEndpoint)?;
        if url.scheme() != "http"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
        {
            return Err(InvalidEndpoint);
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
