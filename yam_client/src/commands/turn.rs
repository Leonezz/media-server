use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use bytes::Bytes;
use serde::Serialize;
use tokio::{net::UdpSocket, time::timeout};
use turn_client::{engine::TurnClientConfig, errors::TurnClientError, session::TurnClientSession};
use url::Url;

use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use crate::{
    cli::{GlobalOpts, TurnArgs},
    errors::{ClientError, ClientResult, TurnConfigError},
};

#[derive(Debug, Clone, Serialize)]
pub struct TurnReport {
    pub server: String,
    pub peer: String,
    pub mapped_addr: Option<String>,
    pub relayed_addr: String,
    pub packets_sent: usize,
    pub packets_received: usize,
    pub rtt_avg_ms: Option<f64>,
    pub elapsed_ms: u64,
}

fn parse_turn_addr(raw: &str) -> ClientResult<SocketAddr> {
    if !raw.contains("://") {
        return raw
            .parse::<SocketAddr>()
            .ctx(ClientError::TurnAddress, |_| frame!("turn.parse_address"));
    }
    let url = Url::parse(raw).ctx(ClientError::TurnAddress, |_| frame!("turn.parse_url"))?;
    if url.scheme() != "turn" {
        return Err(TurnConfigError::Scheme.into());
    }
    let host = url.host_str().ok_or(TurnConfigError::MissingHost)?;
    let port = url.port().unwrap_or(3478);
    format!("{host}:{port}")
        .parse::<SocketAddr>()
        .ctx(ClientError::TurnAddress, |_| {
            frame!("turn.parse_host", port)
        })
}

#[test]
fn malformed_addresses_never_echo_userinfo_or_queries() {
    for input in [
        "turn://user:PRIVATE_PASS@example.test:3478?token=PRIVATE_QUERY",
        "PRIVATE_ADDR",
    ] {
        let err = parse_turn_addr(input).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("PRIVATE_"));
    }
}

async fn echo(socket: Option<UdpSocket>) -> ClientResult<()> {
    let Some(socket) = socket else {
        return std::future::pending().await;
    };
    let mut buf = vec![0u8; u16::MAX as usize];
    loop {
        let (len, src) = socket
            .recv_from(&mut buf)
            .await
            .ctx(ClientError::TurnEcho, |e| {
                frame!("turn.echo_receive").with_reason(e.diagnostic())
            })?;
        socket
            .send_to(&buf[..len], src)
            .await
            .ctx(ClientError::TurnEcho, |e| {
                frame!("turn.echo_send", bytes = len).with_reason(e.diagnostic())
            })?;
    }
}

fn finish_probe(probe: ClientResult<()>, release: ClientResult<()>) -> ClientResult<()> {
    match (probe, release) {
        (Err(first), Err(secondary)) => {
            log_failure!(
                WARN,
                "turn.release",
                &secondary,
                secondary.reason(),
                "TURN release also failed after the probe failed"
            );
            Err(first)
        }
        (probe, release) => probe.and(release),
    }
}

// One budget covers admission to the driver and waiting for the echo.
// Only a queued packet can be counted as missing from the replies.
async fn probe_packet(
    seq: usize,
    budget: Duration,
    enqueue: impl Future<Output = Result<(), TurnClientError>>,
    receive: impl Future<Output = Result<(), TurnClientError>>,
) -> ClientResult<Option<Duration>> {
    let mut queued = false;
    let result = timeout(budget, async {
        enqueue.await.ctx(ClientError::Turn, |e| {
            frame!("turn.enqueue", seq).with_reason(e.diagnostic())
        })?;
        queued = true;
        let start = Instant::now();
        receive.await.ctx(ClientError::Turn, |e| {
            frame!("turn.receive", seq).with_reason(e.diagnostic())
        })?;
        Ok(Some(start.elapsed()))
    })
    .await;
    match result {
        Ok(probe) => probe,
        Err(_) if queued => Ok(None),
        Err(error) => Err(error).ctx(ClientError::TurnDeadline, |_| {
            frame!(
                "turn.enqueue",
                seq,
                timeout_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX)
            )
            .with_reason(reason!("turn.deadline"))
        }),
    }
}

pub async fn execute(args: TurnArgs) -> ClientResult<TurnReport> {
    let started = Instant::now();
    let server_addr = parse_turn_addr(&args.server)?;
    if args.count == 0 {
        return Err(TurnConfigError::EmptyProbe.into());
    }
    if !(8..=usize::from(u16::MAX)).contains(&args.payload_bytes) {
        return Err(TurnConfigError::PayloadBytes(args.payload_bytes).into());
    }
    if args.timeout.is_zero() {
        return Err(TurnConfigError::ZeroTimeout.into());
    }
    if media_core::delivery::validate_duration(args.timeout).is_err() {
        return Err(TurnConfigError::TimeoutTooLarge.into());
    }
    let (echo_peer, socket) = if let Some(peer) = args.peer {
        (peer, None)
    } else {
        let socket = UdpSocket::bind("127.0.0.1:0")
            .await
            .ctx(ClientError::TurnEcho, |e| {
                frame!("turn.echo_bind").with_reason(e.diagnostic())
            })?;
        let addr = socket.local_addr().at(ClientError::TurnEcho)?;
        (addr, Some(socket))
    };

    let timeout_ms = u64::try_from(args.timeout.as_millis()).unwrap_or(u64::MAX);
    let cfg = TurnClientConfig::new(server_addr, args.username, args.password);
    let (handle, mut inbound_rx, session) =
        timeout(args.timeout, TurnClientSession::allocate(args.bind, cfg))
            .await
            .ctx(ClientError::TurnDeadline, |_| {
                frame!("turn.allocate", timeout_ms)
            })?
            .ctx(ClientError::Turn, |e| {
                frame!("turn.allocate", ipv6 = server_addr.is_ipv6()).with_reason(e.diagnostic())
            })?;

    let mut received = 0usize;
    let mut total_rtt_ms = 0.0;
    let probe = async {
        for seq in 0..args.count {
            let mut packet = vec![0xA5u8; args.payload_bytes];
            packet[..8].copy_from_slice(&(seq as u64).to_be_bytes());
            let packet = Bytes::from(packet);
            let send = handle.send_to_peer(echo_peer, packet.clone());
            let receive = async {
                loop {
                    let msg = inbound_rx.recv().await.ok_or(TurnClientError::Closed)?;
                    if msg.peer_addr == echo_peer && msg.payload == packet {
                        return Ok(());
                    }
                }
            };
            if let Some(rtt) = probe_packet(seq, args.timeout, send, receive).await? {
                received += 1;
                total_rtt_ms += rtt.as_secs_f64() * 1_000.0;
            }
        }
        if received < args.count {
            return Err(ClientError::TurnLoss {
                queued: args.count,
                received,
            });
        }
        Ok(())
    };

    // Poll all owners together. A dropped command future or a deadline drops
    // both sockets. A driver failure wins over the resulting closed channel.
    let driver = session.run();
    tokio::pin!(driver);
    let outcome = tokio::select! {
        biased;
        result = &mut driver => {
            let error = result.err().unwrap_or(TurnClientError::Closed);
            return Err(error).ctx(ClientError::Turn, |e| frame!("turn.session").with_reason(e.diagnostic()));
        }
        result = echo(socket) => result,
        result = probe => result,
    };
    let release = timeout(args.timeout, async {
        tokio::try_join!(biased; &mut driver, handle.deallocate()).map(|_| ())
    })
    .await
    .ctx(ClientError::TurnDeadline, |_| {
        frame!("turn.release", timeout_ms).with_reason(reason!("turn.deadline"))
    })
    .and_then(|result| {
        result.ctx(ClientError::Turn, |e| {
            frame!("turn.release").with_reason(e.diagnostic())
        })
    });
    finish_probe(outcome, release)?;

    Ok(TurnReport {
        server: server_addr.to_string(),
        peer: echo_peer.to_string(),
        mapped_addr: handle.mapped_addr().map(|a| a.to_string()),
        relayed_addr: handle.relayed_addr().to_string(),
        packets_sent: args.count,
        packets_received: received,
        rtt_avg_ms: if received == 0 {
            None
        } else {
            Some(total_rtt_ms / received as f64)
        },
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub async fn run(global: GlobalOpts, args: TurnArgs) -> ClientResult<()> {
    super::reject_tap_out(&global, "turn")?;
    let format = global.format;
    let report = execute(args).await?;
    super::emit_report("turn", false, format, &report, |out| {
        writeln!(
            out,
            "turn ok: server={} mapped={:?} relayed={} peer={} echo={}/{} avg_rtt_ms={:?} elapsed_ms={}",
            report.server,
            report.mapped_addr,
            report.relayed_addr,
            report.peer,
            report.packets_received,
            report.packets_sent,
            report.rtt_avg_ms,
            report.elapsed_ms,
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn probe_only_counts_timeouts_after_enqueue_as_echo_loss() {
        use std::future::{pending, ready};

        let budget = Duration::from_millis(20);
        let error = probe_packet(3, budget, pending(), ready(Ok(())))
            .await
            .unwrap_err();
        assert!(matches!(error, ClientError::TurnDeadline(_)));
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());
        let message = error.public_message();
        for field in ["turn.deadline", "turn.enqueue", "seq=3", "timeout_ms=20"] {
            assert!(message.contains(field), "{message}");
        }
        let start = tokio::time::Instant::now();
        let enqueue = async {
            tokio::time::sleep(Duration::from_millis(15)).await;
            Ok(())
        };
        assert_eq!(
            probe_packet(4, budget, enqueue, pending()).await.unwrap(),
            None
        );
        assert_eq!(start.elapsed(), budget);
        let error = probe_packet(
            5,
            budget,
            ready(Ok(())),
            ready(Err(TurnClientError::Closed)),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ClientError::Turn(_)));
        let message = error.public_message();
        assert!(
            message.contains("turn.receive") && message.contains("turn.closed"),
            "{message}"
        );
        assert!(message.contains("seq=5"));
    }

    #[tokio::test]
    async fn invalid_probe_options_fail_before_socket_allocation() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let valid = TurnArgs {
            server: "turn://127.0.0.1:3478".into(),
            username: "PRIVATE_USER".into(),
            password: "PRIVATE_PASS".into(),
            bind: occupied.local_addr().unwrap(),
            peer: None,
            count: 1,
            payload_bytes: 8,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(
            parse_turn_addr("turn://[::1]").unwrap(),
            "[::1]:3478".parse().unwrap()
        );
        for (args, code) in [
            (
                TurnArgs {
                    server: "https://PRIVATE@127.0.0.1/?sig=PRIVATE".into(),
                    ..valid.clone()
                },
                "turn.scheme",
            ),
            (
                TurnArgs {
                    count: 0,
                    ..valid.clone()
                },
                "turn.count",
            ),
            (
                TurnArgs {
                    timeout: Duration::ZERO,
                    ..valid.clone()
                },
                "turn.timeout_value",
            ),
            (
                TurnArgs {
                    timeout: Duration::MAX,
                    ..valid.clone()
                },
                "turn.timeout_value",
            ),
            (
                TurnArgs {
                    payload_bytes: 7,
                    ..valid.clone()
                },
                "turn.payload_bytes",
            ),
            (
                TurnArgs {
                    payload_bytes: 65536,
                    ..valid
                },
                "turn.payload_bytes",
            ),
        ] {
            let err = execute(args).await.unwrap_err();
            assert!(matches!(err, ClientError::TurnConfig(_)));
            assert_eq!(err.reason().code(), code);
            assert!(err.public_message().contains(code));
            assert!(!format!("{err:?} {}", err.public_message()).contains("PRIVATE"));
        }
    }

    #[test]
    fn failed_release_is_secondary_only_when_the_probe_already_failed() {
        let release = || Err(ClientError::from(TurnClientError::Closed));
        assert!(matches!(
            finish_probe(Ok(()), release()),
            Err(ClientError::Turn(_))
        ));
        let failure =
            finish_probe(Err(ClientError::AssertionFailed(vec![])), release()).unwrap_err();
        assert!(matches!(failure, ClientError::AssertionFailed(_)));
    }

    #[tokio::test]
    async fn allocation_error_includes_operation_and_typed_cause_without_credentials() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let args = TurnArgs {
            server: "turn://PRIVATE_USER:PRIVATE_PASS@127.0.0.1:3478".into(),
            username: "PRIVATE_USER".into(),
            password: "PRIVATE_PASS".into(),
            bind: occupied.local_addr().unwrap(),
            peer: None,
            count: 1,
            payload_bytes: 64,
            timeout: std::time::Duration::from_secs(1),
        };
        assert!(!format!("{args:?}").contains("PRIVATE_"));
        let error = execute(args).await.unwrap_err();
        assert!(matches!(error, ClientError::Turn(_)));
        let io = yams_diagnostics::find_source::<std::io::Error>(&error).unwrap();
        assert_eq!(io.kind(), std::io::ErrorKind::AddrInUse);
        let report = error.public_message();
        assert!(report.contains("turn.allocate") && report.contains("turn.bind"));
        assert!(!report.contains("PRIVATE_"));
    }
}
