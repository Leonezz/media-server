use std::{net::SocketAddr, time::Instant};

use serde::Serialize;
use tokio::{net::UdpSocket, time::timeout};
use turn_client::{engine::TurnClientConfig, session::TurnClientSession};
use url::Url;

use yams_diagnostics::{ResultExt, frame};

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

pub async fn execute(args: TurnArgs) -> ClientResult<TurnReport> {
    let started = Instant::now();
    let server_addr = parse_turn_addr(&args.server)?;
    let (echo_peer, echo_task) = if let Some(peer) = args.peer {
        (peer, None)
    } else {
        let sock = UdpSocket::bind("127.0.0.1:0").await?;
        let peer_addr = sock.local_addr()?;
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            loop {
                match sock.recv_from(&mut buf).await {
                    Ok((n, src)) => {
                        let _ = sock.send_to(&buf[..n], src).await;
                    }
                    Err(_) => break,
                }
            }
        });
        (peer_addr, Some(task))
    };

    let cfg = TurnClientConfig::new(server_addr, args.username, args.password);
    let (handle, mut inbound_rx, session) =
        timeout(args.timeout, TurnClientSession::allocate(args.bind, cfg))
            .await
            .map_err(|_| ClientError::Timeout("TURN ALLOCATE"))??;

    let session_task = tokio::spawn(session.run());
    let relayed_addr = handle.relayed_addr();
    let mapped_addr = handle.mapped_addr();

    let mut received = 0usize;
    let mut rtts_ms = Vec::with_capacity(args.count);
    let payload_len = args.payload_bytes.max(8);

    for seq in 0..args.count {
        let mut pkt = vec![0xA5u8; payload_len];
        pkt[..8].copy_from_slice(&(seq as u64).to_be_bytes());
        let sent_at = Instant::now();
        handle.send_to_peer(echo_peer, pkt.clone()).await?;
        match timeout(args.timeout, inbound_rx.recv()).await {
            Ok(Some(msg)) if msg.payload.as_ref() == pkt.as_slice() => {
                received += 1;
                rtts_ms.push(sent_at.elapsed().as_secs_f64() * 1_000.0);
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {}
        }
    }

    let _ = handle.deallocate().await;
    let _ = timeout(args.timeout, session_task).await;
    if let Some(t) = echo_task {
        t.abort();
    }

    let rtt_avg_ms = if rtts_ms.is_empty() {
        None
    } else {
        Some(rtts_ms.iter().sum::<f64>() / (rtts_ms.len() as f64))
    };

    let report = TurnReport {
        server: server_addr.to_string(),
        peer: echo_peer.to_string(),
        mapped_addr: mapped_addr.map(|a| a.to_string()),
        relayed_addr: relayed_addr.to_string(),
        packets_sent: args.count,
        packets_received: received,
        rtt_avg_ms,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };

    if received < args.count {
        return Err(ClientError::AssertionFailed(vec![format!(
            "TURN echo lost packets: sent={}, received={received}",
            args.count
        )]));
    }

    Ok(report)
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
