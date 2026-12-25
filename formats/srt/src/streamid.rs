//! Standard SRT `#!::...` Access Control `streamid` parser and formatter.
//!
//! Secrets (`s=...` session token, `u=...` username) are redacted in `Debug`.

use std::{collections::HashSet, fmt};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    handshake::MAX_STREAM_ID_BYTES,
};

pub const STREAM_ID_PREFIX: &str = "#!::";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtStreamMode {
    Publish,
    #[default]
    Request,
    Bidirectional,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SrtStreamId {
    pub resource: String,
    pub mode: SrtStreamMode,
    pub username: Option<String>,
    pub session_id: Option<String>,
    pub host: Option<String>,
}

impl fmt::Debug for SrtStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtStreamId")
            .field("mode", &self.mode)
            .field("has_username", &self.username.is_some())
            .field("has_session_id", &self.session_id.is_some())
            .field("has_host", &self.host.is_some())
            .finish_non_exhaustive()
    }
}

impl SrtStreamId {
    pub fn parse(raw: &str) -> SrtFormatResult<Self> {
        if raw.len() > MAX_STREAM_ID_BYTES {
            return Err(SrtFormatError::StreamIdTooLong {
                len: raw.len(),
                limit: MAX_STREAM_ID_BYTES,
            });
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SrtFormatError::InvalidStreamId("empty streamid"));
        }
        if let Some(body) = trimmed.strip_prefix(STREAM_ID_PREFIX) {
            if body.is_empty() {
                return Err(SrtFormatError::InvalidStreamId("empty #!:: body"));
            }
            let mut seen = HashSet::new();
            let mut resource = None;
            let mut mode = SrtStreamMode::Request;
            let mut username = None;
            let mut session_id = None;
            let mut host = None;

            for pair in body.split(',') {
                let (k, v) = pair
                    .split_once('=')
                    .ok_or(SrtFormatError::InvalidStreamId("expected key=value pair"))?;
                if k.is_empty() {
                    return Err(SrtFormatError::InvalidStreamId("empty key"));
                }
                if !seen.insert(k) {
                    return Err(SrtFormatError::DuplicateStreamIdKey);
                }
                match k {
                    "r" => {
                        let cleaned = v.trim_start_matches('/');
                        if cleaned.is_empty() {
                            return Err(SrtFormatError::InvalidStreamId("empty resource"));
                        }
                        resource = Some(cleaned.to_owned());
                    }
                    "m" => {
                        mode = match v {
                            "publish" => SrtStreamMode::Publish,
                            "request" => SrtStreamMode::Request,
                            "bidirectional" => SrtStreamMode::Bidirectional,
                            _ => {
                                return Err(SrtFormatError::InvalidStreamId("unknown mode value"));
                            }
                        };
                    }
                    "u" => {
                        if v.is_empty() {
                            return Err(SrtFormatError::InvalidStreamId("empty username"));
                        }
                        username = Some(v.to_owned());
                    }
                    "s" => {
                        if v.is_empty() {
                            return Err(SrtFormatError::InvalidStreamId("empty session_id"));
                        }
                        session_id = Some(v.to_owned());
                    }
                    "h" => {
                        if v.is_empty() {
                            return Err(SrtFormatError::InvalidStreamId("empty host"));
                        }
                        host = Some(v.to_owned());
                    }
                    "t" if v != "stream" => {
                        return Err(SrtFormatError::UnsupportedStreamIdType);
                    }
                    _ => {}
                }
            }
            let resource =
                resource.ok_or(SrtFormatError::InvalidStreamId("missing r= resource key"))?;
            Ok(Self {
                resource,
                mode,
                username,
                session_id,
                host,
            })
        } else {
            let resource = trimmed.trim_start_matches('/').to_owned();
            if resource.is_empty() {
                return Err(SrtFormatError::InvalidStreamId("empty resource path"));
            }
            Ok(Self {
                resource,
                mode: SrtStreamMode::Request,
                username: None,
                session_id: None,
                host: None,
            })
        }
    }

    /// Split `resource` into `(app, stream)` segments (`"live/cam"` -> `("live", "cam")`).
    pub fn split_app_stream(&self) -> SrtFormatResult<(&str, &str)> {
        let (app, stream) = self
            .resource
            .split_once('/')
            .ok_or(SrtFormatError::InvalidStreamId("expected app/stream"))?;
        if app.is_empty() || stream.is_empty() || stream.contains('/') {
            return Err(SrtFormatError::InvalidStreamId("expected app/stream"));
        }
        Ok((app, stream))
    }

    /// Format into canonical `#!::r=...,m=...` syntax.
    pub fn format_access_control(&self) -> String {
        let mode = match self.mode {
            SrtStreamMode::Publish => "publish",
            SrtStreamMode::Request => "request",
            SrtStreamMode::Bidirectional => "bidirectional",
        };
        let mut out = format!("{STREAM_ID_PREFIX}r={},m={mode}", self.resource);
        if let Some(u) = &self.username {
            out.push_str(",u=");
            out.push_str(u);
        }
        if let Some(s) = &self.session_id {
            out.push_str(",s=");
            out.push_str(s);
        }
        if let Some(h) = &self.host {
            out.push_str(",h=");
            out.push_str(h);
        }
        out
    }
}
