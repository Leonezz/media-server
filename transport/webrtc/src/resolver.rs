//! Runtime-only DNS for Full ICE. No resolver, task or pending lookup enters the agent.

use std::{
    collections::HashSet,
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use futures::{StreamExt, stream};
use tokio::time::{Instant, timeout_at};
use yams_diagnostics::{
    Diagnostic, FailureCount, ResultExt, frame, log_failure, reason, with_context,
};

use webrtc_proto::{
    ice::ResolvedIceServer,
    types::{IceMode, IceServerConfig},
};

const DNS_BUDGET: Duration = Duration::from_secs(2);
const MAX_LOOKUPS: usize = 8;

/// Resolve static and signaled servers together before handing a session to the engine.
/// Dropping this future discards all pending results. No task can update an agent after restart.
pub async fn resolve_ice_servers(
    mode: IceMode,
    servers: &[IceServerConfig],
) -> Vec<ResolvedIceServer> {
    resolve_with(mode, servers, async |host, port| {
        tokio::net::lookup_host((host, port))
            .await
            .map(Iterator::collect)
    })
    .await
}

#[with_context]
#[derive(Debug, thiserror::Error)]
enum ResolveError {
    #[error("invalid ICE server endpoint")]
    #[context]
    InvalidEndpoint,
    #[error("ICE lookup budget exhausted")]
    BudgetExhausted,
    #[context(from = tokio::time::error::Elapsed)]
    #[error("ICE name resolution timed out")]
    Timeout,
    #[context]
    #[error("ICE name resolution failed")]
    Lookup,
    #[error("no addresses for ICE server")]
    Empty,
}

impl ResolveError {
    fn reason(&self) -> yams_diagnostics::Reason {
        match self {
            Self::InvalidEndpoint(source) => source.diagnostic_or("ice.invalid_endpoint"),
            Self::BudgetExhausted => reason!("ice.dns_budget"),
            Self::Timeout(_) => reason!("ice.dns_timeout"),
            Self::Lookup(_) => reason!("ice.dns_lookup"),
            Self::Empty => reason!("ice.dns_empty"),
        }
    }
}

async fn resolve_one(
    server: &IceServerConfig,
    deadline: Instant,
    lookup: &impl AsyncFn(&str, u16) -> io::Result<Vec<SocketAddr>>,
) -> Result<Vec<SocketAddr>, ResolveError> {
    let (host, port) = server
        .host_port()
        .ctx(ResolveError::InvalidEndpoint, |error| {
            frame!("ice.endpoint").with_reason(error.diagnostic())
        })?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if Instant::now() >= deadline {
        return Err(ResolveError::BudgetExhausted);
    }
    let addresses = timeout_at(deadline, lookup(host, port))
        .await?
        .ctx(ResolveError::Lookup, |e| {
            frame!("ice.dns").with_reason(e.diagnostic())
        })?;
    if addresses.is_empty() {
        return Err(ResolveError::Empty);
    }
    Ok(addresses)
}

async fn resolve_with(
    mode: IceMode,
    servers: &[IceServerConfig],
    lookup: impl AsyncFn(&str, u16) -> io::Result<Vec<SocketAddr>>,
) -> Vec<ResolvedIceServer> {
    if mode == IceMode::Lite || servers.is_empty() {
        return Vec::new();
    }

    // Share one deadline across the entire list, including Link headers received from peers.
    let deadline = Instant::now() + DNS_BUDGET;
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    let lookup = &lookup;
    let mut results = stream::iter(0..servers.len())
        .map(|index| async move { (index, resolve_one(&servers[index], deadline, lookup).await) })
        .buffer_unordered(MAX_LOOKUPS)
        .collect::<Vec<_>>()
        .await;
    // A slow first name must not hold up later jobs. Restore input order before deduplication.
    results.sort_unstable_by_key(|(index, _)| *index);
    let mut failures = FailureCount::default();
    for (index, result) in results {
        let server = &servers[index];
        let addresses = match result {
            Ok(addresses) => addresses,
            Err(error) => {
                if let Some(count) = failures.record_at(tokio::time::Instant::now().into_std()) {
                    log_failure!(
                        DEBUG,
                        "ice.resolve",
                        &error,
                        error.reason(),
                        "Skipping unavailable ICE server",
                        endpoint_index = index,
                        turn = server.is_turn(),
                        count = count
                    );
                }
                continue;
            }
        };
        for addr in addresses {
            // The TURN engine demultiplexes by server address. A single UDP allocation
            // has one credential pair. Preserve configured precedence over later Link values.
            if seen.insert((server.is_turn(), addr)) {
                endpoints.push(ResolvedIceServer {
                    addr,
                    config: server.clone(),
                });
            }
        }
    }
    endpoints
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc_proto::{
        ice::{IceAgent, IceAgentConfig},
        transport::TransportId,
    };

    #[tokio::test]
    async fn gathering_uses_all_compatible_answers_and_relay_only_bases() {
        let v4: SocketAddr = "192.0.2.1:3478".parse().unwrap();
        let alt_v4: SocketAddr = "192.0.2.2:3478".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:3478".parse().unwrap();
        for (base, transport, answers, expected) in [
            (
                "127.0.0.1:5000",
                TransportId::UdpV4,
                vec![v6, v4, v4, alt_v4],
                vec![v4, alt_v4],
            ),
            ("[::1]:5000", TransportId::UdpV6, vec![v4, v6, v6], vec![v6]),
        ] {
            for relay_only in [false, true] {
                let server = if relay_only {
                    IceServerConfig::turn("turn:ice.test", "user", "first")
                } else {
                    IceServerConfig::stun("stun:ice.test")
                };
                let ice_servers = resolve_with(
                    IceMode::Full,
                    std::slice::from_ref(&server),
                    async |host, port| {
                        assert_eq!((host, port), ("ice.test", 3478));
                        Ok(answers.clone())
                    },
                )
                .await;
                assert!(ice_servers.iter().all(|s| s.config == server));
                let now = std::time::Instant::now();
                let mut agent = IceAgent::new(
                    now,
                    IceAgentConfig {
                        mode: IceMode::Full,
                        ice_servers,
                        ..Default::default()
                    },
                );
                let base: SocketAddr = base.parse().unwrap();
                if relay_only {
                    agent.add_udp_gather_base(transport, base);
                    assert_eq!(agent.local_candidates().count(), 0);
                } else {
                    agent.add_local_host_candidates(&[base.ip()], base.port(), None);
                }
                let sent = agent.start_gathering(now).transmits;
                assert!(sent.iter().all(|tx| tx.transport_id == transport));
                assert_eq!(sent.iter().map(|tx| tx.dst).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_and_stalled_names_do_not_discard_other_servers() {
        let start = Instant::now();
        let mut servers = vec![IceServerConfig::stun("stun:slow.test")];
        for i in 0..MAX_LOOKUPS {
            servers.push(IceServerConfig::stun(format!("stun:missing-{i}.test")));
        }
        let preferred = IceServerConfig::turn("turn:good.test", "first", "first-key");
        let literal = IceServerConfig::stun("stun:[::1]:3500");
        servers.extend([
            preferred.clone(),
            IceServerConfig::turn("turn:192.0.2.1", "other", "other-key"),
            literal.clone(),
        ]);
        let resolved = resolve_with(IceMode::Full, &servers, async |host, _| match host {
            "slow.test" => std::future::pending().await,
            h if h.starts_with("missing-") => Err(io::ErrorKind::NotFound.into()),
            "good.test" => Ok(vec!["192.0.2.1:3478".parse().unwrap()]),
            _ => panic!("literal IPs should bypass DNS"),
        })
        .await;
        assert_eq!(Instant::now() - start, DNS_BUDGET);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].config, preferred);
        assert_eq!(resolved[1].config, literal);
        assert_eq!(resolved[1].addr, "[::1]:3500".parse().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_one_lookup_cannot_update_the_next_session() {
        let servers = [IceServerConfig::stun("stun:pending.test")];
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let pending = resolve_with(IceMode::Full, &servers, async move |_, _| {
            sender.send(()).unwrap();
            std::future::pending().await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(1), pending)
                .await
                .is_err()
        );
        assert_eq!(receiver.recv().await, Some(()));
        assert_eq!(receiver.recv().await, None);

        let later = tokio::spawn(async {
            resolve_ice_servers(IceMode::Full, &[IceServerConfig::stun("stun:127.0.0.1")]).await
        })
        .await
        .unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].addr, "127.0.0.1:3478".parse().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn lookup_failures_are_sampled_without_server_names_or_credentials() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        // Other resolver tests can initialize this callsite concurrently on a
        // thread without a subscriber. Keep two dispatches alive so tracing
        // computes interest across dispatches instead of caching that thread's
        // disabled default for the whole binary.
        let _other_dispatch = tracing::Dispatch::new(tracing_subscriber::registry());
        let _guard = tracing::subscriber::set_default(subscriber);
        let servers = [
            IceServerConfig::turn("turn:PRIVATE_NAME", "PRIVATE_USER", "PRIVATE_KEY"),
            IceServerConfig::stun("stun:slow.test"),
            IceServerConfig::stun("stun:filtered.test"),
            IceServerConfig::stun("stun:empty.test"),
            IceServerConfig::stun("stun:127.0.0.1"),
        ];
        let resolved = resolve_with(IceMode::Full, &servers, async |host, _| match host {
            "slow.test" => std::future::pending().await,
            "empty.test" => Ok(Vec::new()),
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "PRIVATE_DNS_ERROR")),
        })
        .await;
        assert_eq!(resolved.len(), 1);
        let logged = logs.contents();
        assert_eq!(logged.matches("ice.resolve").count(), 3, "{logged}");
        for fact in [
            "io.not_found",
            "ice.dns_timeout",
            "ice.dns_empty",
            "count=4",
            "turn=true",
        ] {
            assert!(logged.contains(fact), "{logged}");
        }
        assert!(!logged.contains("PRIVATE_"));
    }

    #[tokio::test]
    async fn malformed_peer_endpoint_skips_dns_and_preserves_usable_siblings() {
        let malformed = IceServerConfig::turn("turn:PRIVATE:bad", "PRIVATE", "PRIVATE");
        let no_lookup =
            async |_: &str, _: u16| -> io::Result<Vec<SocketAddr>> { panic!("unexpected lookup") };
        let error = resolve_one(&malformed, Instant::now(), &no_lookup)
            .await
            .unwrap_err();
        assert_eq!(error.reason().code(), "ice.port");
        assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&error).is_some());
        assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        let servers = [malformed, IceServerConfig::stun("stun:127.0.0.1")];
        let resolved = resolve_with(IceMode::Full, &servers, no_lookup).await;
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].addr.port(), 3478);
    }

    #[tokio::test]
    async fn lite_mode_skips_dns() {
        let servers = [IceServerConfig::stun("stun:ice.test")];
        let resolved = resolve_with(IceMode::Lite, &servers, async |_, _| {
            panic!("unexpected DNS lookup")
        })
        .await;
        assert!(resolved.is_empty());
    }
}
