use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
};

use percent_encoding::percent_decode_str;
use rtmp_client::url::RtmpTargetUrl;
use stream_types::StreamIdentifier;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{Pull, Push, endpoint::Source};

pub const MAX_JOBS: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("too many relay jobs")]
    Capacity,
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

    fn address(&self) -> (&str, u16) {
        match self {
            Self::Pull(pull) => match &pull.remote {
                Source::Rtmp(target) => (&target.host, target.port),
                Source::Rtsp(target) => (&target.host, target.port),
                Source::HttpFlv(url) => (
                    url.host_str().expect("checked HTTP origin"),
                    url.port_or_known_default().expect("HTTP or HTTPS"),
                ),
            },
            Self::Push(push) => (&push.remote.host, push.remote.port),
        }
    }
}

/// Static jobs are operator-authorized exact routes. Their remote locations
/// and signed query strings never become public stream attributes.
#[derive(Debug, Default)]
pub struct RelayPlan {
    pub(crate) jobs: Vec<(String, Transfer)>,
}

impl RelayPlan {
    pub fn try_new(jobs: Vec<(String, Transfer)>) -> Result<Self, PlanError> {
        if jobs.len() > MAX_JOBS {
            return Err(PlanError::Capacity);
        }
        let mut ids = HashSet::new();
        let mut sources = HashMap::new();
        let mut targets = HashMap::new();
        for (id, transfer) in &jobs {
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(PlanError::InvalidId);
            }
            if !ids.insert(id) {
                return Err(PlanError::DuplicateId);
            }
            match transfer {
                Transfer::Pull(pull) => {
                    if sources.insert(pull.local(), &pull.remote).is_some() {
                        return Err(PlanError::DuplicateSource);
                    }
                }
                Transfer::Push(push) => {
                    if targets
                        .insert(destination(&push.remote), push.local())
                        .is_some()
                    {
                        return Err(PlanError::DuplicateTarget);
                    }
                }
            }
        }
        // Walk known RTMP edges backwards. Each local stream has at most
        // one configured producer. Other nodes' hidden routes are unknowable.
        for &start in sources.keys() {
            let mut visited = HashSet::new();
            let mut current = start;
            while let Some(Source::Rtmp(remote)) = sources.get(current) {
                if !visited.insert(current) {
                    return Err(PlanError::Cycle);
                }
                let Some(&upstream) = targets.get(&destination(remote)) else {
                    break;
                };
                current = upstream;
            }
        }
        Ok(Self { jobs })
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Reject literal self-dials without performing DNS during validation.
    /// Recheck ephemeral and adopted ports once the host has bound them.
    pub fn check_listener(&self, addr: SocketAddr) -> Result<(), PlanError> {
        for (index, (_, route)) in self.jobs.iter().enumerate() {
            let (host, port) = route.address();
            if port != addr.port() {
                continue;
            }
            let ip = host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .ok()
                .map(|ip| ip.to_canonical());
            let listener = addr.ip().to_canonical();
            let localhost = host.trim_end_matches('.').eq_ignore_ascii_case("localhost");
            if ip == Some(listener)
                || (localhost && (listener.is_unspecified() || listener.is_loopback()))
                || (listener.is_unspecified() && ip.is_some_and(|ip| ip.is_loopback()))
            {
                return Err(PlanError::LocalListener { index });
            }
        }
        Ok(())
    }
}

// Credentials and playback arguments don't give a second writer a new name.
fn destination(target: &RtmpTargetUrl) -> (String, u16, Vec<u8>, Vec<u8>) {
    let stream = target
        .stream_target
        .split('?')
        .next()
        .expect("split returns a prefix");
    (
        target.host.trim_end_matches('.').to_ascii_lowercase(),
        target.port,
        percent_decode_str(&target.app).collect(),
        percent_decode_str(stream).collect(),
    )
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
    fn reject_self_dials_but_allow_other_nodes_on_the_same_host() {
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            let route = transfer(true, "a", &format!("rtsp://{host}:8554/live/camera"));
            let plan = RelayPlan::try_new(vec![("camera".into(), route)]).unwrap();
            assert!(matches!(
                plan.check_listener("0.0.0.0:8554".parse().unwrap()),
                Err(PlanError::LocalListener { index: 0 })
            ));
            plan.check_listener("127.0.0.1:8555".parse().unwrap())
                .unwrap();
        }
    }
}
