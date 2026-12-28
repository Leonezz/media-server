//! SRT URL parser supporting Caller, Listener, and Rendezvous modes with redacted `Debug`.

use std::{collections::HashSet, fmt, time::Duration};

use srt_formats::KmKeyLen;
use url::Url;

use crate::{
    crypto::Passphrase,
    errors::{SrtProtoError, SrtProtoResult},
};

pub const DEFAULT_SRT_LATENCY_MS: u16 = 120;
pub const DEFAULT_SRT_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtMode {
    #[default]
    Caller,
    Listener,
    Rendezvous,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SrtTargetUrl {
    pub host: String,
    pub port: u16,
    pub mode: SrtMode,
    pub stream_id: Option<String>,
    pub passphrase: Option<Passphrase>,
    pub key_len: KmKeyLen,
    pub latency_ms: u16,
    pub timeout: Duration,
    pub tlpktdrop: bool,
}

impl fmt::Debug for SrtTargetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtTargetUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("mode", &self.mode)
            .field("has_stream_id", &self.stream_id.is_some())
            .field("has_passphrase", &self.passphrase.is_some())
            .field("key_len", &self.key_len)
            .field("latency_ms", &self.latency_ms)
            .field("timeout", &self.timeout)
            .field("tlpktdrop", &self.tlpktdrop)
            .finish()
    }
}

/// Normalize SRT listener shorthand (`srt://:port`) and percent-encode any literal `#`
/// inside the `streamid=` query value (including multiple `#` characters).
pub fn normalize_srt_url(raw: &str) -> String {
    let with_host = if let Some(rest) = raw.strip_prefix("srt://:") {
        format!("srt://0.0.0.0:{rest}")
    } else {
        raw.to_owned()
    };
    let Some(q_start) = with_host.find('?') else {
        return with_host;
    };
    let (prefix, query) = with_host.split_at(q_start + 1);
    let mut out = String::with_capacity(with_host.len() + 8);
    out.push_str(prefix);
    let mut first = true;
    for part in query.split('&') {
        if !first {
            out.push('&');
        }
        first = false;
        if let Some(val) = part.strip_prefix("streamid=") {
            out.push_str("streamid=");
            for ch in val.chars() {
                if ch == '#' {
                    out.push_str("%23");
                } else {
                    out.push(ch);
                }
            }
        } else {
            out.push_str(part);
        }
    }
    out
}

impl SrtTargetUrl {
    pub fn parse(raw: &str) -> SrtProtoResult<Self> {
        let normalized = normalize_srt_url(raw);
        let url =
            Url::parse(&normalized).map_err(|_| SrtProtoError::InvalidUrl("malformed URL"))?;
        if url.scheme() != "srt" {
            return Err(SrtProtoError::InvalidUrl("scheme must be srt://"));
        }
        let host = match url
            .host()
            .ok_or(SrtProtoError::InvalidUrl("missing host"))?
        {
            url::Host::Ipv6(address) => address.to_string(),
            other => other.to_string(),
        };
        let port = url
            .port()
            .ok_or(SrtProtoError::InvalidUrl("missing port"))?;

        let mut mode = SrtMode::Caller;
        let mut stream_id = None;
        let mut passphrase = None;
        let mut key_len = KmKeyLen::Aes128;
        let mut latency_ms = DEFAULT_SRT_LATENCY_MS;
        let mut seen_latency = false;
        let mut timeout = Duration::from_millis(DEFAULT_SRT_TIMEOUT_MS);
        let mut seen_timeout = false;
        let mut tlpktdrop = true;
        let mut seen = HashSet::new();

        for (k, v) in url.query_pairs() {
            if !seen.insert(k.clone()) {
                return Err(SrtProtoError::InvalidUrl("duplicate query parameter"));
            }
            match k.as_ref() {
                "mode" => {
                    mode = match v.as_ref() {
                        "caller" => SrtMode::Caller,
                        "listener" => SrtMode::Listener,
                        "rendezvous" => SrtMode::Rendezvous,
                        _ => return Err(SrtProtoError::InvalidUrl("invalid mode")),
                    };
                }
                "streamid" => {
                    if v.len() > srt_formats::MAX_STREAM_ID_BYTES {
                        return Err(SrtProtoError::InvalidUrl("streamid too long"));
                    }
                    if !v.is_empty() {
                        stream_id = Some(v.into_owned());
                    }
                }
                "passphrase" => {
                    passphrase = Some(Passphrase::try_new(v.into_owned())?);
                }
                "pbkeylen" => {
                    let bytes: usize = v
                        .parse()
                        .map_err(|_| SrtProtoError::InvalidUrl("invalid pbkeylen"))?;
                    key_len = KmKeyLen::from_bytes(bytes)?;
                }
                "latency" | "rcvlatency" | "peerlatency" => {
                    if seen_latency {
                        return Err(SrtProtoError::InvalidUrl("conflicting latency parameters"));
                    }
                    seen_latency = true;
                    latency_ms = v
                        .parse()
                        .map_err(|_| SrtProtoError::InvalidUrl("invalid latency"))?;
                }
                "timeout" | "connect_timeout" => {
                    if seen_timeout {
                        return Err(SrtProtoError::InvalidUrl("conflicting timeout parameters"));
                    }
                    seen_timeout = true;
                    let ms: u64 = v
                        .parse()
                        .map_err(|_| SrtProtoError::InvalidUrl("invalid timeout"))?;
                    if ms == 0 {
                        return Err(SrtProtoError::InvalidUrl("timeout must be > 0"));
                    }
                    timeout = Duration::from_millis(ms);
                }
                "tlpktdrop" => {
                    tlpktdrop = match v.as_ref() {
                        "1" | "true" => true,
                        "0" | "false" => false,
                        _ => return Err(SrtProtoError::InvalidUrl("invalid tlpktdrop")),
                    };
                }
                "transtype" => {
                    if v != "live" {
                        return Err(SrtProtoError::InvalidUrl(
                            "only transtype=live is supported",
                        ));
                    }
                }
                _ => {
                    return Err(SrtProtoError::InvalidUrl("unknown query parameter"));
                }
            }
        }
        Ok(Self {
            host,
            port,
            mode,
            stream_id,
            passphrase,
            key_len,
            latency_ms,
            timeout,
            tlpktdrop,
        })
    }
}
