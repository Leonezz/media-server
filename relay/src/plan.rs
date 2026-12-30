use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::Duration,
};

use moq_client::url::MoqTargetUrl;
use moq_formats::primitives::TrackNamespace;
use percent_encoding::percent_decode_str;
use rtmp_client::url::RtmpTargetUrl;
use stream_types::StreamIdentifier;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    Pull, Push,
    endpoint::{Destination, RtspEndpoint, Source, TargetHost},
};

pub const MAX_JOBS: usize = 64;

/// A TCP service and a MoQ UDP socket can legitimately share a port.
#[derive(Clone, Copy, Debug)]
pub enum RelayListener {
    Tcp(SocketAddr),
    Moq(SocketAddr),
    Srt(SocketAddr),
    Rist(SocketAddr),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("too many relay jobs")]
    Capacity,
    #[error("on-demand activation requires a Pull route")]
    DemandDirection,
    #[error("relay idle timeout must be between 1 millisecond and 1 hour")]
    IdleTimeout,
    #[error("invalid relay job ID")]
    InvalidId,
    #[error("duplicate relay job ID")]
    DuplicateId,
    #[error("multiple pulls would publish the same local stream")]
    DuplicateSource,
    #[error("multiple pushes would publish the same remote stream")]
    DuplicateTarget,
    #[error("relay route contains a cycle")]
    Cycle,
    #[error("relay points at a listener on this node")]
    LocalListener { index: usize },
}

impl Diagnostic for PlanError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Capacity => reason!("relay.capacity", limit = MAX_JOBS),
            Self::DemandDirection => reason!("relay.demand_direction"),
            Self::IdleTimeout => reason!("relay.idle_timeout"),
            Self::InvalidId => reason!("relay.invalid_id"),
            Self::DuplicateId => reason!("relay.duplicate_id"),
            Self::DuplicateSource => reason!("relay.duplicate_source"),
            Self::DuplicateTarget => reason!("relay.duplicate_target"),
            Self::Cycle => reason!("relay.cycle"),
            Self::LocalListener { index } => reason!("relay.local_listener", index = *index),
        })
    }
}

#[derive(Debug, Clone)]
pub enum Transfer {
    Pull(Pull),
    Push(Push),
}

impl Transfer {
    pub fn local(&self) -> &StreamIdentifier {
        match self {
            Self::Pull(pull) => pull.local(),
            Self::Push(push) => push.local(),
        }
    }

    fn remote(&self) -> Remote<'_> {
        match self {
            Self::Pull(pull) => match &pull.remote {
                Source::Moq(endpoint) => Remote::moq(&endpoint.target),
                Source::Rtmp(target) => Remote::rtmp(target),
                Source::Rtsp(target) => Remote::rtsp(target),
                Source::Srt(target) => Remote::srt(target),
                Source::Rist(target) => Remote::rist(target),
                Source::HttpFlv(url)
                | Source::HttpFmp4(url)
                | Source::Hls(url)
                | Source::Dash(url)
                | Source::Whep(url, _) => Remote::http(url),
            },
            Self::Push(push) => match &push.remote {
                Destination::Moq(endpoint) => Remote::moq(&endpoint.target),
                Destination::Rtmp(target) => Remote::rtmp(target),
                Destination::Rtsp(target) => Remote::rtsp(target),
                Destination::Srt(target) => Remote::srt(target),
                Destination::Rist(target) => Remote::rist(target),
                Destination::Cmaf(url, _) | Destination::Whip(url) => Remote::http(url),
            },
        }
    }
}

// A query string, credential or RTP transport does not create a new writer.
#[derive(PartialEq, Eq, Hash)]
enum Resource<'a> {
    Rtmp(Cow<'a, [u8]>, Cow<'a, [u8]>),
    Rtsp(Vec<Cow<'a, [u8]>>),
    Http(Vec<Cow<'a, [u8]>>),
    Moq(&'a TrackNamespace),
    Srt(Option<Cow<'a, str>>),
    Rist(Option<&'a str>),
}

#[derive(PartialEq, Eq, Hash)]
struct Remote<'a> {
    host: TargetHost,
    port: u16,
    resource: Resource<'a>,
}

// Match the receiver's segment decoding without treating an escaped slash
// as a separator. Never rewrite the URL sent to the remote.
fn path_identity(path: &str) -> Vec<Cow<'_, [u8]>> {
    path.split('/')
        .map(|segment| percent_decode_str(segment).into())
        .collect()
}

impl<'a> Remote<'a> {
    fn new(host: impl Into<TargetHost>, port: u16, resource: Resource<'a>) -> Self {
        Self {
            host: host.into(),
            port,
            resource,
        }
    }

    fn rtmp(target: &'a RtmpTargetUrl) -> Self {
        let stream = target
            .stream_target
            .split('?')
            .next()
            .expect("split returns a prefix");
        Self::new(
            target.host.as_str(),
            target.port,
            Resource::Rtmp(
                percent_decode_str(&target.app).into(),
                percent_decode_str(stream).into(),
            ),
        )
    }

    fn rtsp(endpoint: &'a RtspEndpoint) -> Self {
        let target = &endpoint.target;
        let path = target.request_uri().path();
        Self::new(
            target.host(),
            target.port(),
            Resource::Rtsp(path_identity(path.strip_suffix('/').unwrap_or(path))),
        )
    }

    fn moq(target: &'a MoqTargetUrl) -> Self {
        // Both underlays publish to the same decoded namespace.
        let (host, port) = target.socket_lookup_target();
        Self::new(host, port, Resource::Moq(target.namespace()))
    }

    fn srt(target: &'a srt_proto::SrtTargetUrl) -> Self {
        let resource =
            target
                .stream_id
                .as_deref()
                .map(|raw| match srt_formats::SrtStreamId::parse(raw) {
                    Ok(sid) => Cow::Owned(sid.resource),
                    Err(_) => Cow::Borrowed(raw.trim().trim_start_matches('/')),
                });
        Self::new(&target.host, target.port, Resource::Srt(resource))
    }

    fn rist(target: &'a rist_proto::RistTargetUrl) -> Self {
        Self::new(
            &target.host,
            target.port,
            Resource::Rist(target.stream_path.as_deref()),
        )
    }

    fn http(url: &'a url::Url) -> Self {
        Self::new(
            url.host_str().expect("checked HTTP origin"),
            url.port_or_known_default().expect("HTTP or HTTPS"),
            Resource::Http(path_identity(url.path())),
        )
    }
}

/// Only the operator supplies endpoints. Runtime commands carry bounded IDs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Activation {
    #[default]
    Always,
    Manual,
    OnDemand,
}

pub(crate) fn validate_id(id: &str) -> Result<(), PlanError> {
    if matches!(id, "" | "." | "..")
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(PlanError::InvalidId);
    }
    Ok(())
}

#[derive(Debug)]
pub struct RelayPlan {
    pub(crate) idle: Duration,
    pub(crate) routes: Vec<(String, Transfer, Activation)>,
}

impl Default for RelayPlan {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            idle: Duration::from_millis(Self::DEFAULT_IDLE_TIMEOUT_MS),
        }
    }
}

impl RelayPlan {
    pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 15_000;

    pub fn try_with_idle_timeout(mut self, idle: Duration) -> Result<Self, PlanError> {
        if !(Duration::from_millis(1)..=Duration::from_secs(3600)).contains(&idle) {
            return Err(PlanError::IdleTimeout);
        }
        self.idle = idle;
        Ok(self)
    }

    pub fn try_new(jobs: Vec<(String, Transfer)>) -> Result<Self, PlanError> {
        Self::try_with_activation(
            jobs.into_iter()
                .map(|(id, t)| (id, t, Activation::Always))
                .collect(),
        )
    }

    pub fn try_with_activation(
        routes: Vec<(String, Transfer, Activation)>,
    ) -> Result<Self, PlanError> {
        if routes.len() > MAX_JOBS {
            return Err(PlanError::Capacity);
        }
        let mut ids = HashSet::new();
        for (id, transfer, activation) in &routes {
            validate_id(id)?;
            if *activation == Activation::OnDemand && !matches!(transfer, Transfer::Pull(_)) {
                return Err(PlanError::DemandDirection);
            }
            if !ids.insert(id) {
                return Err(PlanError::DuplicateId);
            }
        }
        // Manual routes may be mutually exclusive. Check their actual
        // combination atomically with existing reservations on activation.
        Self::check_routes(
            routes
                .iter()
                .filter(|(_, _, a)| *a != Activation::Manual)
                .map(|(_, t, _)| t),
        )?;
        Ok(Self {
            routes,
            ..Self::default()
        })
    }

    pub(crate) fn check_routes<'a>(
        routes: impl Iterator<Item = &'a Transfer>,
    ) -> Result<(), PlanError> {
        let mut sources = HashMap::new();
        let mut targets = HashMap::new();
        for (index, transfer) in routes.enumerate() {
            if index >= MAX_JOBS {
                return Err(PlanError::Capacity);
            }
            match transfer {
                Transfer::Pull(pull) => {
                    if sources.insert(pull.local(), transfer.remote()).is_some() {
                        return Err(PlanError::DuplicateSource);
                    }
                }
                Transfer::Push(push) => {
                    if targets.insert(transfer.remote(), push.local()).is_some() {
                        return Err(PlanError::DuplicateTarget);
                    }
                }
            }
        }
        // Walk known edges backwards. Each local stream has at most
        // one configured producer. Other nodes' hidden routes are unknowable.
        for &start in sources.keys() {
            let mut visited = HashSet::new();
            let mut current = start;
            while let Some(remote) = sources.get(current) {
                if !visited.insert(current) {
                    return Err(PlanError::Cycle);
                }
                let Some(&upstream) = targets.get(remote) else {
                    break;
                };
                current = upstream;
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Reject literal self-dials without performing DNS during validation.
    /// Recheck ephemeral and adopted ports once the host has bound them.
    pub fn check_listener(&self, listener: RelayListener) -> Result<(), PlanError> {
        let (addr, kind) = match listener {
            RelayListener::Tcp(addr) => (addr, 0u8),
            RelayListener::Moq(addr) => (addr, 1u8),
            RelayListener::Srt(addr) => (addr, 2u8),
            RelayListener::Rist(addr) => (addr, 3u8),
        };
        for (index, (_, route, _)) in self.routes.iter().enumerate() {
            let Remote {
                host,
                port,
                resource,
            } = route.remote();
            let res_kind = match resource {
                Resource::Moq(_) => 1u8,
                Resource::Srt(_) => 2u8,
                Resource::Rist(_) => 3u8,
                Resource::Rtmp(..) | Resource::Rtsp(_) | Resource::Http(_) => 0u8,
            };
            if port != addr.port() || res_kind != kind {
                continue;
            }
            let listener = addr.ip().to_canonical();
            let local = match host {
                TargetHost::Localhost => listener.is_unspecified() || listener.is_loopback(),
                TargetHost::Ip(ip) => {
                    ip == listener || (listener.is_unspecified() && ip.is_loopback())
                }
                TargetHost::Domain(_) => false,
            };
            if local {
                return Err(PlanError::LocalListener { index });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(pull: bool, local: &str, remote: &str) -> Transfer {
        let local = StreamIdentifier::new("live".into(), local.into()).unwrap();
        if pull {
            Transfer::Pull(Pull::try_new(remote, local).unwrap())
        } else {
            Transfer::Push(Push::try_new(local, remote).unwrap())
        }
    }

    #[test]
    fn reject_collisions_and_cycles_across_renamed_streams_and_signed_urls() {
        let a = transfer(true, "a", "rtmp://example.org/live/x?key=secret");
        let b = transfer(true, "b", "rtmp://example.org/live/y");
        let to_x = transfer(false, "b", "rtmp://EXAMPLE.org:1935/live/x?key=other");
        let to_y = transfer(false, "a", "rtmp://example.org/live/%79");
        let plan = |routes: Vec<Transfer>| {
            RelayPlan::try_new(
                routes
                    .into_iter()
                    .enumerate()
                    .map(|(i, t)| (i.to_string(), t))
                    .collect(),
            )
        };
        assert!(matches!(
            plan(vec![a.clone(), a.clone()]),
            Err(PlanError::DuplicateSource)
        ));
        assert!(matches!(
            plan(vec![
                to_x.clone(),
                transfer(false, "c", "rtmp://example.org/l%69ve/%78")
            ]),
            Err(PlanError::DuplicateTarget)
        ));
        assert!(plan(vec![a.clone(), b.clone(), to_x.clone()]).is_ok());
        assert!(matches!(
            plan(vec![a, b, to_x, to_y]),
            Err(PlanError::Cycle)
        ));
    }

    #[test]
    fn moq_underlays_share_decoded_stream_identity_but_not_tcp_listener_ports() {
        let raw = "moqt://127.0.0.1:4443/moq/live/camera";
        let wt = "wt://127.0.0.1:4443/moq/live/%63amera";
        let push = transfer(false, "origin", raw);
        let plan = RelayPlan::try_new(vec![("one".into(), push.clone())]).unwrap();
        let addr = "127.0.0.1:4443".parse().unwrap();
        plan.check_listener(RelayListener::Tcp(addr)).unwrap();
        assert_eq!(
            plan.check_listener(RelayListener::Moq(addr)),
            Err(PlanError::LocalListener { index: 0 })
        );
        for (pull, expected) in [
            (true, PlanError::Cycle),
            (false, PlanError::DuplicateTarget),
        ] {
            let other = transfer(pull, "origin", wt);
            assert_eq!(
                RelayPlan::try_new(vec![("one".into(), push.clone()), ("two".into(), other)])
                    .unwrap_err(),
                expected
            );
        }
        let tcp = transfer(true, "other", "rtsp://127.0.0.1:4443/live/camera");
        RelayPlan::try_new(vec![("tcp".into(), tcp)])
            .unwrap()
            .check_listener(RelayListener::Moq(addr))
            .unwrap();
    }

    #[test]
    fn reject_self_dials_but_allow_other_nodes_on_the_same_host() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "127.0.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            let route = transfer(true, "a", &format!("rtsp://{host}:8554/live/camera"));
            let plan = RelayPlan::try_new(vec![("camera".into(), route)]).unwrap();
            assert!(matches!(
                plan.check_listener(RelayListener::Tcp("0.0.0.0:8554".parse().unwrap())),
                Err(PlanError::LocalListener { index: 0 })
            ));
            plan.check_listener(RelayListener::Tcp("127.0.0.1:8555".parse().unwrap()))
                .unwrap();
        }
    }

    #[test]
    fn http_writers_compare_decoded_segments_but_preserve_escaped_separators() {
        let push = |key: &str, url: &str| {
            Transfer::Push(
                Push::try_with_options(
                    StreamIdentifier::new("live".into(), key.into()).unwrap(),
                    url,
                    crate::EndpointOptions {
                        protocol: Some(crate::Protocol::Cmaf),
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        };
        let plan = |other| {
            RelayPlan::try_new(vec![
                ("one".into(), push("one", "https://host/live/camera?sig=a")),
                ("two".into(), push("two", other)),
            ])
        };
        assert!(matches!(
            plan("https://HOST:443/live/%63amera?sig=b"),
            Err(PlanError::DuplicateTarget)
        ));
        assert!(plan("https://host/live%2Fcamera").is_ok());
        assert!(plan("https://host/live/%2563amera").is_ok());
    }

    #[test]
    fn rtsp_credentials_and_queries_do_not_hide_a_cycle_or_duplicate_writer() {
        let writer = transfer(false, "a", "rtsp://user:key@HOST/live/out?token=foo");
        let same = "rtsp://host:554/l%69ve/%6Fut/?token=bar";
        for (pull, expected) in [
            (true, PlanError::Cycle),
            (false, PlanError::DuplicateTarget),
        ] {
            let plan = RelayPlan::try_new(vec![
                ("first".into(), writer.clone()),
                ("other".into(), transfer(pull, "a", same)),
            ]);
            assert_eq!(plan.unwrap_err(), expected);
        }
    }

    #[test]
    fn srt_streamid_credentials_and_key_order_do_not_hide_duplicate_or_cycle() {
        let writer = transfer(
            false,
            "a",
            "srt://example.org:9000?streamid=#!::r=live/cam,m=publish,u=alice,s=tok1",
        );
        let reordered = "srt://EXAMPLE.org:9000?streamid=#!::s=tok2,m=publish,u=bob,r=/live/cam";
        let pull_same = "srt://example.org:9000?streamid=#!::m=request,r=live/cam,u=viewer,s=tok3";
        let plain_same = "srt://example.org:9000?streamid=/live/cam";

        assert_eq!(
            RelayPlan::try_new(vec![
                ("one".into(), writer.clone()),
                ("two".into(), transfer(false, "b", reordered)),
            ])
            .unwrap_err(),
            PlanError::DuplicateTarget
        );
        assert_eq!(
            RelayPlan::try_new(vec![
                ("one".into(), writer.clone()),
                ("two".into(), transfer(false, "b", plain_same)),
            ])
            .unwrap_err(),
            PlanError::DuplicateTarget
        );
        assert_eq!(
            RelayPlan::try_new(vec![
                ("one".into(), writer),
                ("two".into(), transfer(true, "a", pull_same)),
            ])
            .unwrap_err(),
            PlanError::Cycle
        );
    }
}
