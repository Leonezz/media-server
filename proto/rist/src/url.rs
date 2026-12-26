//! RIST URL parser (`rist://[ @ ]host:port[/app/stream]?...`) matching `librist` parameters.
//!
//! Fails closed when `aes-type > 0` or a non-empty `secret` is supplied.

use std::{collections::HashSet, fmt};

use url::Url;

use crate::errors::{RistProtoError, RistProtoResult};

pub const DEFAULT_RIST_BUFFER_MS: u32 = 200;
pub const DEFAULT_RIST_VIRT_DST_PORT: u16 = 1968;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RistProfile {
    Simple,
    #[default]
    Main,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RistRole {
    #[default]
    Caller,
    Listener,
}

#[derive(Clone, PartialEq, Eq)]
pub struct RistTargetUrl {
    pub host: String,
    pub port: u16,
    pub profile: RistProfile,
    pub role: RistRole,
    pub buffer_ms: u32,
    pub reorder_buffer_ms: Option<u32>,
    pub rtt_min_ms: Option<u32>,
    pub rtt_max_ms: Option<u32>,
    pub cname: Option<String>,
    pub virt_dst_port: u16,
    pub weight: Option<u32>,
    pub stream_path: Option<String>,
}

impl fmt::Debug for RistTargetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RistTargetUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("profile", &self.profile)
            .field("role", &self.role)
            .field("buffer_ms", &self.buffer_ms)
            .field("virt_dst_port", &self.virt_dst_port)
            .field("has_cname", &self.cname.is_some())
            .field("has_stream_path", &self.stream_path.is_some())
            .finish()
    }
}

/// Normalize RIST listener shorthand (`rist://@:`, `rist://@`, `rist://:`) for `Url::parse`.
pub fn normalize_rist_url(raw: &str) -> (RistRole, String) {
    if let Some(rest) = raw.strip_prefix("rist://@:") {
        (RistRole::Listener, format!("rist://0.0.0.0:{rest}"))
    } else if let Some(rest) = raw.strip_prefix("rist://@") {
        (RistRole::Listener, format!("rist://{rest}"))
    } else if let Some(rest) = raw.strip_prefix("rist://:") {
        (RistRole::Listener, format!("rist://0.0.0.0:{rest}"))
    } else {
        (RistRole::Caller, raw.to_owned())
    }
}

impl RistTargetUrl {
    pub fn parse(raw: &str) -> RistProtoResult<Self> {
        let (mut role, normalized) = normalize_rist_url(raw);

        let url =
            Url::parse(&normalized).map_err(|_| RistProtoError::InvalidUrl("malformed URL"))?;
        if url.scheme() != "rist" {
            return Err(RistProtoError::InvalidUrl("scheme must be rist://"));
        }
        let host = match url
            .host()
            .ok_or(RistProtoError::InvalidUrl("missing host"))?
        {
            url::Host::Ipv6(address) => address.to_string(),
            other => other.to_string(),
        };
        let port = url
            .port()
            .ok_or(RistProtoError::InvalidUrl("missing port"))?;
        let stream_path = {
            let trimmed = url.path().trim_matches('/');
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };

        let mut profile = None;
        let mut buffer_ms = DEFAULT_RIST_BUFFER_MS;
        let mut reorder_buffer_ms = None;
        let mut rtt_min_ms = None;
        let mut rtt_max_ms = None;
        let mut cname = None;
        let mut virt_dst_port = DEFAULT_RIST_VIRT_DST_PORT;
        let weight = None;
        let mut seen_virt_port = false;
        let mut seen = HashSet::new();

        for (k, v) in url.query_pairs() {
            if !seen.insert(k.clone()) {
                return Err(RistProtoError::InvalidUrl("duplicate query parameter"));
            }
            match k.as_ref() {
                "profile" => {
                    profile = Some(match v.as_ref() {
                        "0" | "simple" => RistProfile::Simple,
                        "1" | "main" => RistProfile::Main,
                        _ => return Err(RistProtoError::InvalidUrl("invalid profile")),
                    });
                }
                "mode" => {
                    role = match v.as_ref() {
                        "caller" => RistRole::Caller,
                        "listener" => RistRole::Listener,
                        _ => return Err(RistProtoError::InvalidUrl("invalid mode")),
                    };
                }
                "buffer" => {
                    buffer_ms = v
                        .parse()
                        .map_err(|_| RistProtoError::InvalidUrl("invalid buffer"))?;
                    if buffer_ms == 0 {
                        return Err(RistProtoError::InvalidUrl("buffer must be > 0"));
                    }
                }
                "reorder-buffer" => {
                    reorder_buffer_ms = Some(
                        v.parse()
                            .map_err(|_| RistProtoError::InvalidUrl("invalid reorder-buffer"))?,
                    );
                }
                "rtt-min" => {
                    rtt_min_ms = Some(
                        v.parse()
                            .map_err(|_| RistProtoError::InvalidUrl("invalid rtt-min"))?,
                    );
                }
                "rtt-max" => {
                    rtt_max_ms = Some(
                        v.parse()
                            .map_err(|_| RistProtoError::InvalidUrl("invalid rtt-max"))?,
                    );
                }
                "cname" => {
                    if !v.is_empty() {
                        cname = Some(v.into_owned());
                    }
                }
                "virt-dst-port" => {
                    virt_dst_port = v
                        .parse()
                        .map_err(|_| RistProtoError::InvalidUrl("invalid virt-dst-port"))?;
                    seen_virt_port = true;
                }
                "weight" => {
                    return Err(RistProtoError::InvalidUrl(
                        "multi-link weight parameter is not supported",
                    ));
                }
                "aes-type" => {
                    let t: u32 = v
                        .parse()
                        .map_err(|_| RistProtoError::InvalidUrl("invalid aes-type"))?;
                    if t != 0 {
                        return Err(RistProtoError::UnsupportedEncryption);
                    }
                }
                "secret" => {
                    if !v.is_empty() {
                        return Err(RistProtoError::UnsupportedEncryption);
                    }
                }
                _ => return Err(RistProtoError::InvalidUrl("unknown query parameter")),
            }
        }

        let profile = profile.unwrap_or(if seen_virt_port {
            RistProfile::Main
        } else {
            RistProfile::Simple
        });
        Ok(Self {
            host,
            port,
            profile,
            role,
            buffer_ms,
            reorder_buffer_ms,
            rtt_min_ms,
            rtt_max_ms,
            cname,
            virt_dst_port,
            weight,
            stream_path,
        })
    }

    pub fn split_app_stream(&self) -> RistProtoResult<(&str, &str)> {
        let path = self
            .stream_path
            .as_deref()
            .ok_or(RistProtoError::InvalidUrl("missing /app/stream path"))?;
        let (app, stream) = path
            .split_once('/')
            .ok_or(RistProtoError::InvalidUrl("expected /app/stream path"))?;
        if app.is_empty() || stream.is_empty() || stream.contains('/') {
            return Err(RistProtoError::InvalidUrl("expected /app/stream path"));
        }
        Ok((app, stream))
    }
}
