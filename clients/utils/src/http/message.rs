use std::fmt;

use tokio_util::bytes::Bytes;
use url::Url;

use crate::errors::{ClientUtilsError, ClientUtilsResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Delete,
    Head,
    Options,
    Put,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Put => "PUT",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed HTTP/HTTPS connection target and origin-form request path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpEndpoint {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path_and_query: String,
}

impl HttpEndpoint {
    pub fn from_url(url: &Url) -> ClientUtilsResult<Self> {
        let is_tls = match url.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(ClientUtilsError::InvalidUrl(format!(
                    "unsupported HTTP scheme '{other}'"
                )));
            }
        };
        let (host, host_for_header) = match url.host() {
            Some(url::Host::Domain(d)) if !d.is_empty() => (d.to_owned(), d.to_owned()),
            Some(url::Host::Ipv4(ip4)) => {
                let s = ip4.to_string();
                (s.clone(), s)
            }
            Some(url::Host::Ipv6(ip6)) => (ip6.to_string(), format!("[{ip6}]")),
            _ => return Err(ClientUtilsError::InvalidUrl("URL missing host".into())),
        };
        let default_port = if is_tls { 443 } else { 80 };
        let port = url.port().unwrap_or(default_port);
        let host_header = if port == default_port {
            host_for_header
        } else {
            format!("{host_for_header}:{port}")
        };
        let mut path_and_query = if url.path().is_empty() {
            "/".to_owned()
        } else {
            url.path().to_owned()
        };
        if let Some(q) = url.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
        }
        Ok(Self {
            is_tls,
            host,
            port,
            host_header,
            path_and_query,
        })
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        self.is_tls == other.is_tls
            && self.port == other.port
            && self.host.eq_ignore_ascii_case(&other.host)
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl HttpRequest {
    pub fn new(method: HttpMethod, target: impl Into<String>) -> Self {
        Self {
            method,
            target: target.into(),
            headers: Vec::new(),
            body: Bytes::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn set_header(&mut self, name: &str, value: impl Into<String>) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.into()));
    }

    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponseHead {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl HttpResponseHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipv6_endpoint_strips_brackets_for_dial_and_tls_keeps_host_header() {
        let ep_http = HttpEndpoint::from_url(&Url::parse("http://[::1]:8080/live").unwrap())
            .expect("valid IPv6 HTTP URL");
        assert_eq!(ep_http.host, "::1");
        assert_eq!(ep_http.port, 8080);
        assert_eq!(ep_http.host_header, "[::1]:8080");
        assert_eq!(ep_http.path_and_query, "/live");

        let ep_https = HttpEndpoint::from_url(&Url::parse("https://[::1]/live?a=1").unwrap())
            .expect("valid IPv6 HTTPS URL");
        assert_eq!(ep_https.host, "::1");
        assert_eq!(ep_https.port, 443);
        assert_eq!(ep_https.host_header, "[::1]");
        assert_eq!(ep_https.path_and_query, "/live?a=1");
        assert!(rustls::pki_types::ServerName::try_from(ep_https.host).is_ok());
    }
}
