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

impl SrtTargetUrl {
    pub fn parse(raw: &str) -> SrtProtoResult<Self> {
        // Support `srt://:9000?...` listener shorthand and preserve literal `#!::` inside `streamid=...`.
        let with_host = if let Some(rest) = raw.strip_prefix("srt://:") {
            format!("srt://0.0.0.0:{rest}")
        } else {
            raw.to_owned()
        };
        let normalized = with_host.replace("streamid=#!::", "streamid=%23!::");
        let url =
            Url::parse(&normalized).map_err(|_| SrtProtoError::InvalidUrl("malformed URL"))?;
        if url.scheme() != "srt" {
            return Err(SrtProtoError::InvalidUrl("scheme must be srt://"));
        }
        let host = url
            .host_str()
            .ok_or(SrtProtoError::InvalidUrl("missing host"))?
            .to_owned();
        let port = url
            .port()
            .ok_or(SrtProtoError::InvalidUrl("missing port"))?;

        let mut mode = SrtMode::Caller;
        let mut stream_id = None;
        let mut passphrase = None;
        let mut key_len = KmKeyLen::Aes128;
        let mut latency_ms = DEFAULT_SRT_LATENCY_MS;
        let mut timeout = Duration::from_millis(DEFAULT_SRT_TIMEOUT_MS);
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
                    latency_ms = v
                        .parse()
                        .map_err(|_| SrtProtoError::InvalidUrl("invalid latency"))?;
                }
                "timeout" | "connect_timeout" => {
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
