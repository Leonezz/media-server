use std::{fmt, net::IpAddr};

use client_utils::http::{DefaultHttpBackend, HttpClient};
use rtmp_client::url::RtmpTargetUrl;
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::RtspTransportPreference,
    url::RtspTargetUrl,
};
use serde::Deserialize;
use stream_center::stream_center::StreamCenterHandle;
use stream_types::{PlaybackOptions, StreamIdentifier};
use url::Url;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WhepSignalingMode};

use crate::RelayError;

const MAX_URL_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Pull,
    Push,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Rtmp,
    Rtsp,
    HttpFlv,
    HttpFmp4,
    Hls,
    Dash,
    Cmaf,
    Whep,
    Whip,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CmafMethod {
    #[default]
    Post,
    Put,
}

impl Protocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rtmp => "rtmp",
            Self::Rtsp => "rtsp",
            Self::HttpFlv => "httpflv",
            Self::HttpFmp4 => "httpfmp4",
            Self::Hls => "hls",
            Self::Dash => "dash",
            Self::Cmaf => "cmaf",
            Self::Whep => "whep",
            Self::Whip => "whip",
        }
    }
}

/// The same checks apply to trusted server configuration and direct callers.
#[derive(Default, Clone)]
pub struct EndpointOptions {
    pub protocol: Option<Protocol>,
    pub rtsp_transport: Option<RtspTransportPreference>,
    pub cmaf_method: Option<CmafMethod>,
    pub whep_mode: Option<WhepSignalingMode>,
}

impl EndpointOptions {
    fn resolve(&self, url: &Url) -> Result<Protocol, RelayError> {
        let protocol = match url.scheme() {
            "rtmp" | "rtmps" => Protocol::Rtmp,
            "rtsp" | "rtsps" => Protocol::Rtsp,
            "http" | "https" => {
                let selected = self.protocol.unwrap_or(Protocol::HttpFlv);
                if matches!(selected, Protocol::Rtmp | Protocol::Rtsp) {
                    return Err(RelayError::InvalidOptions);
                }
                HttpClient::<DefaultHttpBackend>::new(Default::default(), url)?;
                selected
            }
            _ => return Err(RelayError::UnsupportedProtocol),
        };
        if self.protocol.is_some_and(|selected| selected != protocol)
            || (protocol != Protocol::Rtsp && self.rtsp_transport.is_some())
            || (protocol != Protocol::Cmaf && self.cmaf_method.is_some())
            || (protocol != Protocol::Whep && self.whep_mode.is_some())
        {
            return Err(RelayError::InvalidOptions);
        }
        Ok(protocol)
    }
}

#[derive(Clone)]
pub(crate) struct RtspEndpoint {
    pub target: RtspTargetUrl,
    transport: RtspTransportPreference,
}

impl RtspEndpoint {
    fn parse(raw: &str, options: &EndpointOptions) -> Result<Self, RelayError> {
        Ok(Self {
            target: RtspTargetUrl::parse(raw)?,
            transport: options.rtsp_transport.unwrap_or_default(),
        })
    }

    pub fn client(&self) -> RtspClient {
        let mut config = RtspClientConfig::default();
        config.engine.transport = self.transport;
        RtspClient::new(config)
    }
}

// Use the same address identity for ICE disclosure, listener checks and
// duplicate destinations. Never resolve DNS or change the wire URL here.
#[derive(PartialEq, Eq, Hash)]
pub(super) enum TargetHost {
    Localhost,
    Ip(IpAddr),
    Domain(String),
}

impl From<&str> for TargetHost {
    fn from(host: &str) -> Self {
        let host = host.trim_end_matches('.');
        if host.eq_ignore_ascii_case("localhost") {
            Self::Localhost
        } else if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Self::Ip(ip.to_canonical())
        } else {
            Self::Domain(host.to_ascii_lowercase())
        }
    }
}

pub(crate) fn webrtc_client(url: &Url, whep_mode: WhepSignalingMode) -> WebRtcClient {
    let mut config = WebRtcClientConfig {
        whep_mode,
        follow_whep_tracks: true,
        ..Default::default()
    };
    // Keep local-only signaling local. Other trusted peers need reachable
    // host candidates instead of the client's loopback-only default.
    match TargetHost::from(url.host_str().expect("checked WebRTC origin")) {
        TargetHost::Localhost => {}
        TargetHost::Ip(ip) if ip.is_loopback() => {
            if ip.is_ipv6() {
                config.bind_address = ip;
                config.candidate_ips = vec![ip];
            }
        }
        _ => config = config.with_auto_host_interfaces(),
    }
    WebRtcClient::new(config)
}

fn validate(local: &StreamIdentifier, raw: &str) -> Result<Url, RelayError> {
    if !StreamCenterHandle::accepts_identifier(local) {
        return Err(RelayError::LocalNameTooLong);
    }
    if raw.len() > MAX_URL_BYTES
        || raw.contains(char::is_whitespace)
        || raw.contains(char::is_control)
    {
        return Err(RelayError::InvalidEndpoint);
    }
    let url = Url::parse(raw)?;
    if url.host().is_none() || url.port() == Some(0) || url.fragment().is_some() {
        return Err(RelayError::InvalidEndpoint);
    }
    Ok(url)
}

/// Only playback protocols supported by the ingress bridge can be constructed.
#[derive(Clone)]
pub struct Pull {
    pub(crate) remote: Source,
    pub(crate) local: StreamIdentifier,
}

#[derive(Clone)]
pub(crate) enum Source {
    Rtmp(RtmpTargetUrl),
    Rtsp(RtspEndpoint),
    HttpFlv(Url),
    HttpFmp4(Url),
    Hls(Url),
    Dash(Url),
    Whep(Url, WhepSignalingMode),
}

impl Pull {
    /// HTTP(S) denotes a streaming FLV response. No extension is required.
    pub fn try_new(remote: &str, local: StreamIdentifier) -> Result<Self, RelayError> {
        Self::try_with_options(remote, local, EndpointOptions::default())
    }

    pub fn try_with_options(
        remote: &str,
        local: StreamIdentifier,
        options: EndpointOptions,
    ) -> Result<Self, RelayError> {
        let url = validate(&local, remote)?;
        let remote = match options.resolve(&url)? {
            Protocol::Rtmp => Source::Rtmp(RtmpTargetUrl::from_url(&url)?),
            Protocol::Rtsp => Source::Rtsp(RtspEndpoint::parse(remote, &options)?),
            Protocol::HttpFlv => Source::HttpFlv(url),
            Protocol::HttpFmp4 => Source::HttpFmp4(url),
            Protocol::Hls => Source::Hls(url),
            Protocol::Dash => Source::Dash(url),
            Protocol::Whep => Source::Whep(url, options.whep_mode.unwrap_or_default()),
            Protocol::Cmaf | Protocol::Whip => return Err(RelayError::UnsupportedProtocol),
        };
        Ok(Self { remote, local })
    }

    pub fn local(&self) -> &StreamIdentifier {
        &self.local
    }

    pub fn protocol(&self) -> Protocol {
        match self.remote {
            Source::Rtmp(_) => Protocol::Rtmp,
            Source::Rtsp(_) => Protocol::Rtsp,
            Source::HttpFlv(_) => Protocol::HttpFlv,
            Source::HttpFmp4(_) => Protocol::HttpFmp4,
            Source::Hls(_) => Protocol::Hls,
            Source::Dash(_) => Protocol::Dash,
            Source::Whep(..) => Protocol::Whep,
        }
    }
}

impl fmt::Debug for Pull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pull")
            .field("protocol", &self.protocol())
            .finish_non_exhaustive()
    }
}

/// A single destination with its own subscription and transport lifetime.
#[derive(Clone)]
pub struct Push {
    pub(crate) local: StreamIdentifier,
    pub(crate) playback: PlaybackOptions,
    pub(crate) remote: Destination,
}

#[derive(Clone)]
pub(crate) enum Destination {
    Rtmp(RtmpTargetUrl),
    Rtsp(RtspEndpoint),
    Cmaf(Url, CmafMethod),
    Whip(Url),
}

impl Push {
    pub fn try_new(local: StreamIdentifier, remote: &str) -> Result<Self, RelayError> {
        Self::try_with_options(local, remote, EndpointOptions::default())
    }

    pub fn try_with_options(
        local: StreamIdentifier,
        remote: &str,
        options: EndpointOptions,
    ) -> Result<Self, RelayError> {
        let url = validate(&local, remote)?;
        let remote = match options.resolve(&url)? {
            Protocol::Rtmp => Destination::Rtmp(RtmpTargetUrl::from_url(&url)?),
            Protocol::Rtsp => Destination::Rtsp(RtspEndpoint::parse(remote, &options)?),
            Protocol::Cmaf => Destination::Cmaf(url, options.cmaf_method.unwrap_or_default()),
            Protocol::Whip => Destination::Whip(url),
            Protocol::HttpFlv
            | Protocol::HttpFmp4
            | Protocol::Hls
            | Protocol::Dash
            | Protocol::Whep => {
                return Err(RelayError::UnsupportedProtocol);
            }
        };
        Ok(Self {
            local,
            playback: PlaybackOptions::default(),
            remote,
        })
    }

    pub fn protocol(&self) -> Protocol {
        match self.remote {
            Destination::Rtmp(_) => Protocol::Rtmp,
            Destination::Rtsp(_) => Protocol::Rtsp,
            Destination::Cmaf(..) => Protocol::Cmaf,
            Destination::Whip(_) => Protocol::Whip,
        }
    }

    pub fn local(&self) -> &StreamIdentifier {
        &self.local
    }

    pub fn with_playback(mut self, playback: PlaybackOptions) -> Self {
        self.playback = playback;
        self
    }
}

impl fmt::Debug for Push {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Push")
            .field("protocol", &self.protocol())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> StreamIdentifier {
        StreamIdentifier::new("live".into(), "secret-name".into()).unwrap()
    }

    #[test]
    fn webrtc_keeps_loopback_signaling_on_loopback_interfaces() {
        for host in [
            "localhost",
            "LocalHost.",
            "127.0.0.2",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            let url = Url::parse(&format!("http://{host}/live")).unwrap();
            let client = webrtc_client(&url, Default::default());
            let config = client.config();
            assert!(config.bind_address.is_loopback(), "{host}");
            assert_eq!(config.candidate_ips, [config.bind_address]);
            assert_eq!(config.bind_address.is_ipv6(), host == "[::1]");
        }
    }

    #[test]
    fn reject_unsupported_directions_and_unsafe_targets_before_dialing() {
        for raw in [
            "rtmp://host/live",
            "rtmp://host:0/app/key",
            "http://host/live#fragment",
            "http://user:pass@host/stream",
            "rtsp://host/live\n",
            "rtsp://host/live#other",
            "file:///tmp/live",
            &format!("http://host/{}", "q".repeat(MAX_URL_BYTES)),
        ] {
            assert!(Pull::try_new(raw, id()).is_err());
        }
        for raw in ["file://host/a/b", "https://host/live.flv"] {
            assert!(matches!(
                Push::try_new(id(), raw),
                Err(RelayError::UnsupportedProtocol)
            ));
        }
        let long = StreamIdentifier::new("app".into(), "x".repeat(1025)).unwrap();
        assert!(matches!(
            Push::try_new(long, "rtmp://host/live/k"),
            Err(RelayError::LocalNameTooLong)
        ));
    }

    #[test]
    fn endpoint_debug_does_not_contain_location_or_credentials() {
        for raw in [
            "rtmps://secret-host/live/secret-key?token=secret",
            "rtsps://user:secret@secret-host/input",
            "https://secret-host/live?sig=secret",
        ] {
            let pull = Pull::try_new(raw, id()).unwrap();
            assert!(!format!("{pull:?}").contains("secret"));
        }
        let push = Push::try_new(id(), "rtmp://secret-host/app/secret-key?token=secret").unwrap();
        assert!(!format!("{push:?}").contains("secret"));
        let push = Push::try_new(id(), "rtsp://user:secret@secret-host/live/cam").unwrap();
        assert_eq!(push.protocol(), Protocol::Rtsp);
        assert!(!format!("{push:?}").contains("secret"));
        assert!(matches!(
            Pull::try_with_options(
                "rtmp://host/app/stream",
                id(),
                EndpointOptions {
                    rtsp_transport: Some(RtspTransportPreference::UdpUnicast),
                    ..Default::default()
                }
            ),
            Err(RelayError::InvalidOptions)
        ));
    }
}
