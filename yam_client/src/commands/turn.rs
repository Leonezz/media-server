use std::{net::SocketAddr, time::Instant};

use bytes::Bytes;
use serde::Serialize;
use tokio::{net::UdpSocket, time::timeout};
use turn_client::{engine::TurnClientConfig, errors::TurnClientError, session::TurnClientSession};
use url::Url;

use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use crate::{
    cli::{GlobalOpts, OutputFormat, TurnArgs},
    errors::{ClientError, ClientResult},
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
    let url = Url::parse(raw)?;
    let host = url
        .host_str()
        .ok_or_else(|| ClientError::InvalidArgument("missing TURN server host".into()))?;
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
                reason!("turn.cleanup"),
                "TURN release also failed after the probe failed"
            );
            Err(first)
        }
        (probe, release) => probe.and(release),
    }
}

pub async fn execute(args: TurnArgs) -> ClientResult<TurnReport> {
    let started = Instant::now();
    let server_addr = parse_turn_addr(&args.server)?;
    if args.payload_bytes > u16::MAX as usize {
        return Err(ClientError::InvalidArgument(
            "TURN payload exceeds 65535 bytes".into(),
        ));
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
            let mut packet = vec![0xA5u8; args.payload_bytes.max(8)];
            packet[..8].copy_from_slice(&(seq as u64).to_be_bytes());
            let packet = Bytes::from(packet);
            let sent_at = Instant::now();
            let response = timeout(args.timeout, async {
                handle.send_to_peer(echo_peer, packet.clone()).await?;
                loop {
                    let msg = inbound_rx.recv().await.ok_or(TurnClientError::Closed)?;
                    if msg.peer_addr == echo_peer && msg.payload == packet {
                        return Ok::<(), TurnClientError>(());
                    }
                }
            })
            .await;
            // A missing echo is counted as loss. A closed session is a driver failure.
            if let Ok(result) = response {
                result.ctx(ClientError::Turn, |e| {
                    frame!("turn.probe", seq).with_reason(e.diagnostic())
                })?;
                received += 1;
                total_rtt_ms += sent_at.elapsed().as_secs_f64() * 1_000.0;
            }
        }
        if received < args.count {
            return Err(ClientError::AssertionFailed(vec![format!(
                "TURN echo lost packets: sent={}, received={received}",
                args.count
            )]));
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
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Text => {
            println!(
                "turn ok: server={} mapped={:?} relayed={} peer={} echo={}/{} avg_rtt_ms={:?} elapsed_ms={}",
                report.server,
                report.mapped_addr,
                report.relayed_addr,
                report.peer,
                report.packets_received,
                report.packets_sent,
                report.rtt_avg_ms,
                report.elapsed_ms,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
