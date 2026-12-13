//! Blackhole UDP candidates in signaling to exercise active TCP fallback.
use ice_formats::IceMode;
use std::time::Duration;

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, RtpWireTransport, TapEvent, TapTransportKind},
};
use codec_common::video::VideoCodecCommon;
use futures::StreamExt;
use media_core::MediaFrame;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    time::timeout,
};
use webrtc_client::client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WebRtcControl};

use super::environment::{Publisher, TestWebRtcEnv};

pub(super) async fn udp_blocked() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let whip_url = env.whip_url("live", "udp_blocked_tcp_fallback");
    let whep_direct_path = "/webrtc/v1/whep/live/udp_blocked_tcp_fallback".to_owned();

    // Publish VP8 + Opus stream over normal WHIP
    let publisher =
        Publisher::start(WebRtcClient::default(), whip_url, VideoCodecCommon::VP8, 32).await;

    // Blackhole UDP sink socket (receives and ignores all UDP packets, never replying)
    let blackhole_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let blackhole_port = blackhole_udp.local_addr().unwrap().port();
    env.tasks.start(|stop| async move {
        let mut sink_buf = [0u8; 2048];
        loop {
            tokio::select! {
                () = stop.cancelled() => return Ok::<_, std::io::Error>(()),
                packet = blackhole_udp.recv_from(&mut sink_buf) => { packet?; }
            }
        }
    });

    // HTTP reverse proxy forwarding WHEP signaling to `env.http_port`, rewriting ONLY the
    // server SDP's UDP candidate port to `blackhole_port` while keeping passive TCP intact.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let upstream_port = env.http_port;
    env.tasks.start(|stop| async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (mut cli_tcp, _) = tokio::select! {
                () = stop.cancelled() => break,
                client = proxy_listener.accept() => client?,
                Some(result) = connections.join_next() => {
                    result.unwrap();
                    continue;
                }
            };
            connections.spawn(async move {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = cli_tcp.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head_str = String::from_utf8_lossy(&req_buf[..head_end]).into_owned();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            k.trim()
                                .eq_ignore_ascii_case("Content-Length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or(0);
                while req_buf.len() < head_end + content_len {
                    let Ok(n) = cli_tcp.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }

                let Ok(mut up_tcp) =
                    tokio::net::TcpStream::connect(("127.0.0.1", upstream_port)).await
                else {
                    return;
                };
                // Inject `Connection: close` so `http-server` closes the upstream TCP stream after its response
                let mut patched_head = String::new();
                for line in head_str.trim_end_matches("\r\n\r\n").split("\r\n") {
                    if !line.to_ascii_lowercase().starts_with("connection:") {
                        patched_head.push_str(line);
                        patched_head.push_str("\r\n");
                    }
                }
                patched_head.push_str("Connection: close\r\n\r\n");
                let _ = up_tcp.write_all(patched_head.as_bytes()).await;
                let _ = up_tcp.write_all(&req_buf[head_end..]).await;

                let mut resp_buf = Vec::new();
                let _ = up_tcp.read_to_end(&mut resp_buf).await;
                let Some(resp_head_end) = resp_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    let _ = cli_tcp.write_all(&resp_buf).await;
                    return;
                };
                let resp_head = String::from_utf8_lossy(&resp_buf[..resp_head_end]);
                let resp_body = String::from_utf8_lossy(&resp_buf[resp_head_end + 4..]);

                // Rewrite any SDP `a=candidate:... udp <prio> <ip> <port> typ host` port to `blackhole_port`
                let mut rewritten_lines = Vec::new();
                for line in resp_body.split("\r\n") {
                    if line.starts_with("a=candidate:") && line.contains(" udp ") {
                        let mut parts: Vec<String> =
                            line.split_whitespace().map(str::to_owned).collect();
                        if parts.len() >= 6 {
                            parts[5] = blackhole_port.to_string();
                            rewritten_lines.push(parts.join(" "));
                            continue;
                        }
                    }
                    rewritten_lines.push(line.to_owned());
                }
                let new_body = rewritten_lines.join("\r\n");

                let mut out_headers = String::new();
                for hline in resp_head.split("\r\n") {
                    if hline.to_ascii_lowercase().starts_with("content-length:") {
                        out_headers.push_str(&format!("Content-Length: {}\r\n", new_body.len()));
                    } else {
                        out_headers.push_str(hline);
                        out_headers.push_str("\r\n");
                    }
                }
                out_headers.push_str("\r\n");
                let _ = cli_tcp.write_all(out_headers.as_bytes()).await;
                let _ = cli_tcp.write_all(new_body.as_bytes()).await;
            });
        }
        connections.shutdown().await;
        Ok::<_, std::io::Error>(())
    });

    // This test sends exactly one WHEP POST. Wait for WHIP admission before
    // measuring transport fallback so an early 404 cannot masquerade as ICE failure.
    env.wait_for_publication("live", "udp_blocked_tcp_fallback")
        .await;

    // Subscriber uses DEFAULT `IceTransportPolicy::UdpAndTcp` (does NOT force TcpOnly)!
    let whep_proxy_url = format!("http://127.0.0.1:{proxy_port}{whep_direct_path}");
    let tap = MemoryTap::new();
    let cfg = WebRtcClientConfig {
        transport_policy: IceTransportPolicy::UdpAndTcp,
        ..Default::default()
    };
    assert_eq!(cfg.transport_policy, IceTransportPolicy::UdpAndTcp);
    let sub_client = WebRtcClient::new(cfg).with_tap(tap.clone());
    let (mut sink, mut rx) = frame_channel(32);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(4);
    let sub_handle = tokio::spawn(async move {
        sub_client
            .pull_with_webrtc_control(&whep_proxy_url, &mut sink, Some(sub_ctrl_rx))
            .await
    });

    let mut got_video = false;
    let mut got_audio = false;
    let mut ts_ms = 33u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let ok = timeout(Duration::from_secs(6), async {
        while !got_video || !got_audio {
            tokio::select! {
                maybe_item = rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    match item.frame {
                        MediaFrame::Video { .. } => got_video = true,
                        MediaFrame::Audio { .. } => got_audio = true,
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    publisher.tick(ts_ms, 5);
                    ts_ms += 33;
                }
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(
        ok,
        "default UdpAndTcp policy must fall back to passive TCP when UDP is blackholed"
    );

    let _ = sub_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    publisher.stop().await;
    sub_handle.await.unwrap().unwrap();

    // Confirm media actually rode over `TransportId::Tcp` (`TcpInterleaved`)
    assert!(
        tap.snapshot().iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::TcpInterleaved { .. },
                    ..
                },
                ..
            }
        )),
        "expected WireTap to confirm fallback media arrived over TCP"
    );
    env.tasks.shutdown().await;
}
