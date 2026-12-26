use std::{fmt, net::IpAddr};

use client_utils::http::{DefaultHttpBackend, HttpClient};
use moq_client::{
    client::{MoqCertVerification, MoqClient, MoqClientConfig},
    engine::MoqPublishMode,
    errors::MoqClientError,
    url::MoqTargetUrl,
};
use moq_formats::transport::params::AuthToken;
use moq_proto::underlay_engine::MoqUnderlayKind;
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
    #[serde(rename = "moq-quic")]
    MoqQuic,
    #[serde(rename = "moq-wt")]
    MoqWt,
    Srt,
    Rist,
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
            Self::MoqQuic => "moq-quic",
            Self::MoqWt => "moq-wt",
            Self::Srt => "srt",
            Self::Rist => "rist",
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
    pub moq_cert_sha256_hashes: Option<Vec<String>>,
    pub moq_token: Option<String>,
    pub moq_publish_mode: Option<MoqPublishMode>,
}

impl EndpointOptions {
    fn resolve(&self, url: &Url) -> Result<Protocol, RelayError> {
        let protocol = match url.scheme() {
            "rtmp" | "rtmps" => Protocol::Rtmp,
            "rtsp" | "rtsps" => Protocol::Rtsp,
            "moq" | "moqt" | "quic" => Protocol::MoqQuic,
            "wt" => Protocol::MoqWt,
            "srt" => Protocol::Srt,
            "rist" => Protocol::Rist,
            "https" if self.protocol == Some(Protocol::MoqWt) => Protocol::MoqWt,
            "http" | "https" => {
                let selected = self.protocol.unwrap_or(Protocol::HttpFlv);
                if matches!(
                    selected,
                    Protocol::Rtmp | Protocol::Rtsp | Protocol::MoqQuic | Protocol::MoqWt
                ) {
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
            || (!matches!(protocol, Protocol::MoqQuic | Protocol::MoqWt)
                && (self.moq_cert_sha256_hashes.is_some()
                    || self.moq_token.is_some()
                    || self.moq_publish_mode.is_some()))
        {
            return Err(RelayError::InvalidOptions);
        }
        Ok(protocol)
    }
}

#[derive(Clone)]
pub(crate) struct MoqEndpoint {
    pub target: MoqTargetUrl,
    verification: MoqCertVerification,
    auth: Option<AuthToken>,
    publish_mode: MoqPublishMode,
}

impl MoqEndpoint {
    fn parse(raw: &str, options: EndpointOptions) -> Result<Self, RelayError> {
        // The client validates and decodes the original segments before URL
        // normalization could erase traversal or change the namespace.
        let target = MoqTargetUrl::parse(raw)?;
        let verification = match options.moq_cert_sha256_hashes {
            None => MoqCertVerification::SystemRoots,
            Some(pins) => {
                if !(1..=16).contains(&pins.len())
                    || pins
                        .iter()
                        .any(|pin| pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(RelayError::InvalidMoqPins);
                }
                MoqCertVerification::PinnedSha256Hex(pins)
            }
        };
        let auth = match options.moq_token {
            None => None,
            Some(token) => {
                if token.is_empty() || token.len() > 8192 || token.contains(char::is_control) {
                    return Err(MoqClientError::InvalidCredential.into());
                }
                Some(AuthToken::UseValue {
                    token_type: 0,
                    token_value: token.into(),
                })
            }
        };
        Ok(Self {
            target,
            verification,
            auth,
            publish_mode: options.moq_publish_mode.unwrap_or_default(),
        })
    }

    pub fn client(&self) -> MoqClient {
        MoqClient::new(MoqClientConfig {
            cert_verification: self.verification.clone(),
            auth: self.auth.clone(),
            publish_mode: self.publish_mode,
            ..Default::default()
        })
    }

    fn protocol(&self) -> Protocol {
        match self.target.default_underlay() {
            MoqUnderlayKind::RawQuic => Protocol::MoqQuic,
            MoqUnderlayKind::WebTransport => Protocol::MoqWt,
        }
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
    let normalized;
    let to_parse = if raw.starts_with("srt://") {
        normalized = srt_proto::normalize_srt_url(raw);
        normalized.as_str()
    } else if raw.starts_with("rist://") {
        normalized = rist_proto::normalize_rist_url(raw).1;
        normalized.as_str()
    } else {
        raw
    };
    let url = Url::parse(to_parse)?;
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
    Moq(MoqEndpoint),
    Srt(srt_proto::SrtTargetUrl),
    Rist(rist_proto::RistTargetUrl),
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
            Protocol::MoqQuic | Protocol::MoqWt => {
                if options.moq_publish_mode.is_some() {
                    return Err(RelayError::InvalidOptions);
                }
                Source::Moq(MoqEndpoint::parse(remote, options)?)
            }
            Protocol::Srt => {
                let target = srt_proto::SrtTargetUrl::parse(remote)?;
                if target.mode == srt_proto::SrtMode::Listener {
                    return Err(RelayError::InvalidOptions);
                }
                Source::Srt(target)
            }
            Protocol::Rist => {
                let target = rist_proto::RistTargetUrl::parse(remote)?;
                if target.role == rist_proto::RistRole::Listener {
                    return Err(RelayError::InvalidOptions);
                }
                Source::Rist(target)
            }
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
            Source::Moq(ref endpoint) => endpoint.protocol(),
            Source::Srt(_) => Protocol::Srt,
            Source::Rist(_) => Protocol::Rist,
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
    Moq(MoqEndpoint),
    Srt(srt_proto::SrtTargetUrl),
    Rist(rist_proto::RistTargetUrl),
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
            Protocol::MoqQuic | Protocol::MoqWt => {
                Destination::Moq(MoqEndpoint::parse(remote, options)?)
            }
            Protocol::Srt => {
                let target = srt_proto::SrtTargetUrl::parse(remote)?;
                if target.mode == srt_proto::SrtMode::Listener {
                    return Err(RelayError::InvalidOptions);
                }
                Destination::Srt(target)
            }
            Protocol::Rist => {
                let target = rist_proto::RistTargetUrl::parse(remote)?;
                if target.role == rist_proto::RistRole::Listener {
                    return Err(RelayError::InvalidOptions);
                }
                Destination::Rist(target)
            }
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
            Destination::Moq(ref endpoint) => endpoint.protocol(),
            Destination::Srt(_) => Protocol::Srt,
            Destination::Rist(_) => Protocol::Rist,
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
    fn moq_uses_raw_path_validation_and_never_falls_back_to_http() {
        let options = EndpointOptions {
            protocol: Some(Protocol::MoqWt),
            moq_cert_sha256_hashes: Some(vec!["ab".repeat(32)]),
            moq_token: Some("secret-token".into()),
            ..Default::default()
        };
        let url = "https://secret-host:4443/moq/live/secret-key";
        assert_eq!(
            Pull::try_new(url, id()).unwrap().protocol(),
            Protocol::HttpFlv
        );
        let pull = Pull::try_with_options(url, id(), options.clone()).unwrap();
        let push = Push::try_with_options(id(), url, options.clone()).unwrap();
        assert_eq!(
            (pull.protocol(), push.protocol()),
            (Protocol::MoqWt, Protocol::MoqWt)
        );
        assert!(!format!("{pull:?} {push:?}").contains("secret"));
        let Source::Moq(endpoint) = pull.remote else {
            unreachable!()
        };
        let client = endpoint.client();
        assert!(matches!(&client.config().auth,
            Some(AuthToken::UseValue { token_type: 0, token_value }) if token_value.as_ref() == b"secret-token"));
        assert!(!format!("{:?}", client.config()).contains("secret"));
        for url in [
            "https://host/moq/live/cam?token=secret",
            "https://host/moq/../moq/live/cam",
            "https://host/moq/live/%2e%2e",
            "https://user@host/moq/live/cam",
            "https://host/moq/live/cam/extra",
            "http://host/moq/live/cam",
            "moq://host/moq/live/cam",
        ] {
            assert!(Pull::try_with_options(url, id(), options.clone()).is_err());
        }
        for scheme in ["moqt", "moq", "quic"] {
            let url = format!("{scheme}://host/moq/live/cam");
            assert_eq!(
                Pull::try_new(&url, id()).unwrap().protocol(),
                Protocol::MoqQuic
            );
            assert_eq!(
                Push::try_new(id(), &url).unwrap().protocol(),
                Protocol::MoqQuic
            );
        }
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

    #[test]
    fn srt_streamid_syntax_and_rist_endpoints_are_accepted() {
        let srt_url = "srt://127.0.0.1:9000?streamid=#!::r=live/test,m=request";
        let pull = Pull::try_new(srt_url, id()).unwrap();
        let push = Push::try_new(id(), srt_url).unwrap();
        assert_eq!(
            (pull.protocol(), push.protocol()),
            (Protocol::Srt, Protocol::Srt)
        );
        assert!(!format!("{pull:?} {push:?}").contains("live/test"));

        let rist_url = "rist://127.0.0.1:9002?profile=main";
        let pull = Pull::try_new(rist_url, id()).unwrap();
        let push = Push::try_new(id(), rist_url).unwrap();
        assert_eq!(
            (pull.protocol(), push.protocol()),
            (Protocol::Rist, Protocol::Rist)
        );
    }

    #[test]
    fn srt_and_rist_listener_modes_are_rejected_in_relay() {
        for bad in [
            "srt://0.0.0.0:9000?mode=listener&streamid=#!::r=live/test,m=publish",
            "srt://127.0.0.1:9000?mode=listener",
            "rist://@0.0.0.0:9002?profile=main",
            "rist://127.0.0.1:9002?mode=listener&profile=simple",
        ] {
            assert!(
                matches!(Pull::try_new(bad, id()), Err(RelayError::InvalidOptions)),
                "Pull must reject listener URL: {bad}"
            );
            assert!(
                matches!(Push::try_new(id(), bad), Err(RelayError::InvalidOptions)),
                "Push must reject listener URL: {bad}"
            );
        }
    }
}
