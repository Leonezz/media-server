use std::{net::Ipv4Addr, time::Duration};

use client_utils::sink::ClientControl;
use futures::{SinkExt, StreamExt};
use rtsp_client::{
    client::{RtspClient, RtspClientConfig, RtspUdpFallback},
    engine::{RtspClientEngineConfig, RtspNegotiatedTransport, RtspTransportPreference},
};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{methods::RtspMethod, status::RtspStatus, version::RtspVersion},
    header::RtspHeader,
    interleaved::RtspInterleavedPacket,
    response::RtspResponse,
};
use stream_center::gop::MediaFrame;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;

use super::{finish, start_player};

const MIXED_SDP: &str = "\
v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=mixed\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1\r\n\
a=control:streamid=0\r\n\
m=audio 0 RTP/AVP 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=control:streamid=1\r\n";

enum Tracks {
    Mixed,
    SilentMixed,
    Tcp,
}

async fn serve_tracks(listener: &TcpListener, mode: Tracks) {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    // Keep both advertised sockets bound through TEARDOWN. A connected
    // unicast client can otherwise receive ICMP port-unreachable after PLI.
    let control = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let control_port = control.local_addr().unwrap().port();
    let (tcp, _) = listener.accept().await.unwrap();
    let mut dialog = Framed::new(tcp, RtspMessageFramed::default());
    let mut video_port = None;
    let mut audio_channel = None;
    let mut rejected_udp = false;

    loop {
        let message = dialog.next().await.expect("EOF before TEARDOWN").unwrap();
        let req = match message {
            RtspMessage::Request(req) => req,
            RtspMessage::Interleaved(_) => continue,
            RtspMessage::Response(_) => panic!("unexpected client response"),
        };
        let response = |status| {
            RtspResponse::builder(status)
                .version(RtspVersion::V1)
                .header(RtspHeader::CSeq, req.headers().cseq().unwrap().to_string())
                .unwrap()
        };
        let ok = response(RtspStatus::OK);
        let response = match req.method() {
            RtspMethod::Options => ok
                .header(RtspHeader::Public, "DESCRIBE, SETUP, PLAY, TEARDOWN")
                .unwrap(),
            RtspMethod::Describe => ok.body(rtsp_formats::header::ContentType::Sdp, MIXED_SDP),
            RtspMethod::Setup if matches!(mode, Tracks::Tcp) => {
                let video = req.uri().unwrap().path().ends_with("streamid=0");
                let (rtp, rtcp) = req.headers().transport().unwrap().interleaved.unwrap();
                assert_eq!((rtp, rtcp), if video { (0, 1) } else { (2, 3) });
                if !video {
                    audio_channel = Some(rtp);
                }
                ok.header(RtspHeader::Session, "RETRY")
                    .unwrap()
                    .header(
                        RtspHeader::Transport,
                        format!("RTP/AVP/TCP;unicast;interleaved={rtp}-{rtcp}"),
                    )
                    .unwrap()
            }
            RtspMethod::Setup if req.uri().unwrap().path().ends_with("streamid=0") => {
                let transport = req.headers().transport().unwrap();
                let (rtp, rtcp) = transport
                    .unicast_ports(transport.client_port.unwrap(), req.version())
                    .unwrap();
                assert!(
                    video_port.replace(rtp).is_none(),
                    "video track was renegotiated"
                );
                ok.header(RtspHeader::Session, "SESS42").unwrap().header(
                    RtspHeader::Transport,
                    format!(
                        "RTP/AVP;unicast;client_port={rtp}-{rtcp};server_port={udp_port}-{control_port}"
                    ),
                ).unwrap()
            }
            RtspMethod::Setup if req.uri().unwrap().path().ends_with("streamid=1") => {
                let transport = req.headers().transport().unwrap();
                if let Some((rtp, rtcp)) = transport.interleaved {
                    assert!(rejected_udp, "expected UDP before TCP fallback");
                    audio_channel = Some(rtp);
                    ok.header(RtspHeader::Session, "SESS42")
                        .unwrap()
                        .header(
                            RtspHeader::Transport,
                            format!("RTP/AVP/TCP;unicast;interleaved={rtp}-{rtcp}"),
                        )
                        .unwrap()
                } else {
                    assert!(video_port.is_some() && transport.client_port.is_some());
                    rejected_udp = true;
                    response(RtspStatus::UnsupportedTransport)
                }
            }
            RtspMethod::Play | RtspMethod::TearDown => ok
                .header(
                    RtspHeader::Session,
                    if matches!(mode, Tracks::Tcp) {
                        "RETRY"
                    } else {
                        "SESS42"
                    },
                )
                .unwrap(),
            other => panic!("unexpected {other} {}", req.uri().unwrap()),
        };
        dialog
            .send(RtspMessage::Response(response.build().unwrap()))
            .await
            .unwrap();
        match req.method() {
            RtspMethod::Play if !matches!(mode, Tracks::SilentMixed) => {
                send_media(&mut dialog, &udp, video_port, audio_channel.unwrap()).await
            }
            RtspMethod::TearDown => break,
            _ => {}
        }
    }
}

async fn send_media(
    dialog: &mut Framed<TcpStream, RtspMessageFramed>,
    udp: &UdpSocket,
    video_port: Option<u16>,
    audio_channel: u8,
) {
    // The timestamp change flushes the first H.264 access unit.
    let mut h264_rtp_1 = vec![
        0x80, 0xE0, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44,
    ];
    h264_rtp_1.extend_from_slice(&[0x65, 0x88, 0x84, 0x00, 0x10]);

    let mut h264_rtp_2 = vec![
        0x80, 0xE0, 0x00, 0x02, 0x00, 0x00, 0x0B, 0xB8, 0x11, 0x22, 0x33, 0x44,
    ];
    h264_rtp_2.extend_from_slice(&[0x41, 0x9A, 0x24, 0x6C]);
    for packet in [h264_rtp_1, h264_rtp_2] {
        if let Some(port) = video_port {
            udp.send_to(&packet, (Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
        } else {
            dialog
                .send(RtspMessage::Interleaved(
                    RtspInterleavedPacket::try_new(0, packet.into()).unwrap(),
                ))
                .await
                .unwrap();
        }
    }

    // Send Opus RTP over TCP interleaved on track 1
    let mut opus_rtp = vec![
        0x80, 0xEF, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x55, 0x66, 0x77, 0x88,
    ];
    opus_rtp.extend_from_slice(b"\xfcopus-tcp"); // One 20 ms stereo Opus packet.
    dialog
        .send(RtspMessage::Interleaved(
            RtspInterleavedPacket::try_new(audio_channel, opus_rtp.into()).unwrap(),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn repeated_pulls_on_one_capture_keep_admissions_and_frames_in_their_own_dialog() {
    use std::collections::HashSet;

    use client_utils::tap::{
        MemoryTap, TapDir, TapEvent, TapQosEvent, TapRtpAdmission, TapTransportKind,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/reconnect", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        // Same SDP, track keys, SSRCs and RTP sequence numbers on both connections.
        serve_tracks(&listener, Tracks::Tcp).await;
        serve_tracks(&listener, Tracks::Tcp).await;
    });
    let tap = MemoryTap::new();
    let mut next_unit = 0;
    let mut next_frame = 0;
    let mut negotiations = HashSet::new();
    for _ in 0..2 {
        let start = tap.len();
        let (stop, control) = mpsc::channel(1);
        let (mut rx, player) = start_player(
            &url,
            RtspClient::default().with_tap(tap.clone()),
            Some(control),
        );
        let audio = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let item = rx.next().await.expect("expected interleaved audio");
                if matches!(item.frame, MediaFrame::Audio { .. }) {
                    break item.frame_seq;
                }
            }
        })
        .await
        .unwrap();
        stop.send(ClientControl::Stop).await.unwrap();
        finish(player).await;
        let mut inputs = HashSet::new();
        let mut admitted = HashSet::new();
        let mut dialog = HashSet::new();
        let mut linked = false;
        for (_, event) in &tap.snapshot()[start..] {
            match event {
                TapEvent::TransportUnit {
                    id,
                    direction,
                    kind,
                    ..
                } => {
                    assert_eq!(id.0, next_unit);
                    next_unit += 1;
                    if matches!(
                        (direction, kind),
                        (TapDir::Rx, TapTransportKind::Rtp { .. })
                    ) {
                        inputs.insert(*id);
                    }
                }
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => {
                    dialog.insert(config.negotiation);
                }
                TapEvent::Qos(TapQosEvent::RtpAdmission {
                    source,
                    decision: TapRtpAdmission::Accepted,
                    ..
                }) => {
                    assert!(dialog.contains(&source.negotiation.unwrap()));
                    assert!(inputs.contains(&source.unit));
                    admitted.insert(source.unit);
                }
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq, units, ..
                }) => {
                    assert_eq!(*frame_seq, next_frame);
                    next_frame += 1;
                    if *frame_seq == audio {
                        assert_eq!(units.len(), 1);
                        assert!(admitted.contains(&units[0]));
                        linked = true;
                    }
                }
                _ => {}
            }
        }
        assert!(linked);
        assert_eq!(dialog.len(), 1);
        assert!(negotiations.insert(dialog.into_iter().next().unwrap()));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn test_rtsp_single_track_tcp_fallback_preserves_earlier_udp_track() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/mixed", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move { serve_tracks(&listener, Tracks::Mixed).await });
    let cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        ..Default::default()
    };
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    let (mut rx, mut pull_task) = start_player(&url, RtspClient::new(cfg), Some(ctrl_rx));

    tokio::time::timeout(Duration::from_secs(3), async {
        let (mut video, mut audio) = (false, false);
        while let Some(item) = rx.next().await {
            video |= matches!(item.frame, MediaFrame::Video { .. });
            audio |= matches!(item.frame, MediaFrame::Audio { .. });
            if video && audio {
                return;
            }
        }
        panic!(
            "mixed transport session ended early, video={video}, audio={audio}, result={:?}",
            (&mut pull_task).await.unwrap().err()
        );
    })
    .await
    .expect("expected both UDP video and interleaved TCP audio");

    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let report = finish(pull_task).await;
    assert!(matches!(
        report.udp_fallback,
        Some(RtspUdpFallback::SetupRejected { track_index: 1 })
    ));
    assert_eq!(report.tracks.len(), 2);
    assert!(matches!(
        report.tracks[0].transport,
        RtspNegotiatedTransport::UdpUnicast { .. }
    ));
    assert!(!report.tracks[0].transport.rtcp_mux());
    assert!(matches!(
        report.tracks[1].transport,
        RtspNegotiatedTransport::TcpInterleaved { .. }
    ));
    assert!(report.tracks[0].progress.first_datagram_ms.is_some());
    assert!(report.tracks[1].progress.first_datagram_ms.is_none());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn silent_mixed_transport_retries_both_tracks_over_tcp_before_delivery() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/mixed", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        serve_tracks(&listener, Tracks::SilentMixed).await;
        serve_tracks(&listener, Tracks::Tcp).await;
    });
    let config = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        udp_media_fallback_timeout: Duration::from_millis(150),
        ..Default::default()
    };
    let (stop, control) = mpsc::channel(1);
    let (mut rx, player) = start_player(&url, RtspClient::new(config), Some(control));
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut video, mut audio) = (false, false);
        while !video || !audio {
            let item = rx
                .next()
                .await
                .expect("TCP retry should deliver both tracks");
            video |= matches!(item.frame, MediaFrame::Video { .. });
            audio |= matches!(item.frame, MediaFrame::Audio { .. });
        }
        stop.send(ClientControl::Stop).await.unwrap();
        let report = finish(player).await;
        let Some(RtspUdpFallback::MediaTimeout { tracks, .. }) = report.udp_fallback else {
            panic!("expected the failed mixed attempt");
        };
        assert_eq!(tracks.len(), 2);
        assert!(matches!(
            tracks[0].transport,
            RtspNegotiatedTransport::UdpUnicast { .. }
        ));
        assert!(matches!(
            tracks[1].transport,
            RtspNegotiatedTransport::TcpInterleaved { .. }
        ));
        assert!(tracks.iter().all(|t| t.progress.rtp_packets_accepted == 0));
        assert_eq!(report.tracks.len(), 2);
        assert!(
            report
                .tracks
                .iter()
                .all(|t| matches!(t.transport, RtspNegotiatedTransport::TcpInterleaved { .. }))
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

/// The UDP peer waits for a compound receiver report on the negotiated
/// media port. It then supplies RTCP and an RTP packet with an unrelated PT.
/// A retry, if requested, is a fresh TCP control and media connection.
enum FilteredExit {
    ReadTimeout,
    Stop,
    Retry,
}

async fn serve_filtered_audio(listener: TcpListener, exit: FilteredExit) {
    use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
    use wire_codec::WireDecode;

    const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=filtered\r\nt=0 0\r\n\
        a=control:*\r\nm=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=rtcp-mux\r\na=control:audio\r\n";
    let attempts = if matches!(exit, FilteredExit::Retry) {
        2
    } else {
        1
    };
    for tcp_mode in [false, true].into_iter().take(attempts) {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let mut dialog = Framed::new(tcp, RtspMessageFramed::default());
        let mut client_port = None;
        loop {
            let message = dialog
                .next()
                .await
                .expect("client closed before TEARDOWN")
                .unwrap();
            let RtspMessage::Request(request) = message else {
                continue;
            };
            let ok = RtspResponse::builder(RtspStatus::OK)
                .version(RtspVersion::V1)
                .header(
                    RtspHeader::CSeq,
                    request.headers().cseq().unwrap().to_string(),
                )
                .unwrap();
            let response = match request.method() {
                RtspMethod::Options => ok
                    .header(RtspHeader::Public, "DESCRIBE, SETUP, PLAY, TEARDOWN")
                    .unwrap(),
                RtspMethod::Describe => ok.body(rtsp_formats::header::ContentType::Sdp, SDP),
                RtspMethod::Setup => {
                    let offer = request.headers().transport().unwrap();
                    let transport = if tcp_mode {
                        assert!(!offer.rtcp_mux);
                        assert_eq!(offer.interleaved, Some((0, 1)));
                        "RTP/AVP/TCP;unicast;interleaved=0-1".to_owned()
                    } else {
                        assert!(offer.rtcp_mux);
                        let (rtp, rtcp) = offer
                            .unicast_ports(offer.client_port.unwrap(), request.version())
                            .unwrap();
                        assert_ne!(rtp, rtcp);
                        client_port = Some(rtp);
                        format!(
                            "RTP/AVP;unicast;RTCP-mux;client_port={rtp};server_port={}",
                            udp.local_addr().unwrap().port()
                        )
                    };
                    ok.header(RtspHeader::Session, "PRIVATE")
                        .unwrap()
                        .header(RtspHeader::Transport, transport)
                        .unwrap()
                }
                RtspMethod::Play | RtspMethod::TearDown => {
                    ok.header(RtspHeader::Session, "PRIVATE").unwrap()
                }
                other => panic!("unexpected {other}"),
            };
            dialog
                .send(RtspMessage::Response(response.build().unwrap()))
                .await
                .unwrap();
            match request.method() {
                RtspMethod::Setup if !tcp_mode => {
                    let mut buf = [0u8; 2048];
                    let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
                    assert_eq!(Some(peer.port()), client_port);
                    let report = RtcpCompoundPacket::decode_exact(&buf[..n]).unwrap();
                    assert!(matches!(
                        report.packets(),
                        [
                            RtcpPacket::ReceiverReport(_),
                            RtcpPacket::SourceDescription(_)
                        ]
                    ));
                }
                RtspMethod::Play if matches!(exit, FilteredExit::Stop) => {}
                RtspMethod::Play => {
                    let mut audio =
                        vec![0x80, 0xef, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4, 0xf8, 0xff, 0xfe];
                    if tcp_mode {
                        dialog
                            .send(RtspMessage::Interleaved(
                                RtspInterleavedPacket::try_new(0, audio.into()).unwrap(),
                            ))
                            .await
                            .unwrap();
                    } else {
                        let dst = (Ipv4Addr::LOCALHOST, client_port.unwrap());
                        let rr = [
                            0x80, 201, 0, 1, 1, 2, 3, 4, 0x81, 202, 0, 2, 1, 2, 3, 4, 1, 1, b's', 0,
                        ];
                        udp.send_to(&rr, dst).await.unwrap();
                        audio[1] = 0xee; // PT 110 rather than the offered 111.
                        udp.send_to(&audio, dst).await.unwrap();
                        if matches!(exit, FilteredExit::ReadTimeout) {
                            // A read-idle timeout treats the control connection
                            // as unresponsive; the driver deliberately skips
                            // TEARDOWN only on this branch.
                            assert!(dialog.next().await.is_none());
                            break;
                        }
                    }
                }
                RtspMethod::TearDown => break,
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn forced_udp_stop_before_first_accepted_rtp_is_graceful() {
    use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent, WireTap};

    struct StopOnPlay {
        stop: mpsc::Sender<ClientControl>,
        awaiting_play: bool,
    }

    impl WireTap for StopOnPlay {
        const ENABLED: bool = true;

        fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
            let TapEvent::Signaling(TapSignalingEvent::RtspControl {
                direction,
                raw_bytes,
                ..
            }) = event
            else {
                return;
            };
            match direction {
                TapDir::Tx => self.awaiting_play = raw_bytes.starts_with(b"PLAY "),
                TapDir::Rx if self.awaiting_play => {
                    self.stop.try_send(ClientControl::Stop).unwrap()
                }
                _ => {}
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/filtered", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_filtered_audio(listener, FilteredExit::Stop));
    let config = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpUnicast,
            ..Default::default()
        },
        ..Default::default()
    };
    let (stop, control) = mpsc::channel(1);
    let client = RtspClient::new(config).with_tap(StopOnPlay {
        stop,
        awaiting_play: false,
    });
    let (_rx, player) = start_player(&url, client, Some(control));
    let report = finish(player).await;
    assert!(report.play_started_ms.is_some());
    assert!(report.udp_fallback.is_none());
    assert_eq!(report.tracks[0].progress.rtp_packets_accepted, 0);
    assert_eq!(report.tracks[0].progress.rtp_packets_received, 0);
    server.await.unwrap();
}

#[tokio::test]
async fn forced_udp_reports_failed_ingress_and_explicit_fallback_retains_the_attempt() {
    use rtsp_client::errors::RtspClientError;
    for retry in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "rtsp://{}/live/filtered?token=PRIVATE",
            listener.local_addr().unwrap()
        );
        let exit = if retry {
            FilteredExit::Retry
        } else {
            FilteredExit::ReadTimeout
        };
        let server = tokio::spawn(serve_filtered_audio(listener, exit));
        let config = RtspClientConfig {
            engine: RtspClientEngineConfig {
                transport: if retry {
                    RtspTransportPreference::UdpWithTcpFallback
                } else {
                    RtspTransportPreference::UdpUnicast
                },
                read_timeout: Duration::from_millis(900),
                ..Default::default()
            },
            udp_media_fallback_timeout: Duration::from_millis(250),
            ..Default::default()
        };
        let (stop, control) = mpsc::channel(1);
        let tap = client_utils::tap::MemoryTap::new();
        let (mut rx, player) = start_player(
            &url,
            RtspClient::new(config).with_tap(tap.clone()),
            Some(control),
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            if retry {
                let audio_seq = loop {
                    let item = rx.next().await.expect("TCP retry should deliver audio");
                    if matches!(item.frame, MediaFrame::Audio { .. }) {
                        break item.frame_seq;
                    }
                };
                stop.send(ClientControl::Stop).await.unwrap();
                let report = finish(player).await;
                assert!(report.play_started_ms.is_some());
                assert!(matches!(
                    report.tracks[0].transport,
                    RtspNegotiatedTransport::TcpInterleaved { .. }
                ));
                let Some(RtspUdpFallback::MediaTimeout {
                    tracks,
                    play_started_ms,
                }) = report.udp_fallback
                else {
                    panic!("missing original UDP attempt")
                };
                let progress = tracks[0].progress;
                assert!(tracks[0].transport.rtcp_mux());
                assert!(
                    tracks[0]
                        .udp_receive_buffer_bytes
                        .is_some_and(|size| size > 0)
                );
                assert!(
                    progress
                        .first_udp_rtcp_sent_ms
                        .is_some_and(|t| t <= play_started_ms)
                );
                assert_eq!(progress.rtcp_packets_received, 1);
                assert_eq!(progress.rtp_packets_received, 1);
                assert_eq!(progress.unexpected_payload_type, 1);
                assert_eq!(progress.rtp_packets_accepted, 0);
                assert!(progress.first_sample_ms.is_none());

                // The rejected UDP input and the new TCP connection are
                // two attempts in the same capture, each with a fresh SSRC window.
                use client_utils::tap::{
                    RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapTransportKind,
                };
                let events = tap.snapshot();
                let mut ids = Vec::new();
                let mut rtp = Vec::new();
                let mut frames = Vec::new();
                for (_, event) in &events {
                    match event {
                        TapEvent::TransportUnit {
                            id,
                            direction,
                            kind,
                            ..
                        } => {
                            ids.push(*id);
                            if let (TapDir::Rx, TapTransportKind::Rtp { transport, .. }) =
                                (direction, kind)
                            {
                                rtp.push((*id, transport));
                            }
                        }
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq, units, ..
                        }) => {
                            // A configuration derived solely from SDP has no packet.
                            if *frame_seq == audio_seq {
                                frames.push(units.as_slice());
                            } else {
                                assert!(units.is_empty());
                            }
                        }
                        _ => {}
                    }
                }
                assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
                let [
                    (_, RtpWireTransport::Udp { .. }),
                    (audio, RtpWireTransport::TcpInterleaved { .. }),
                ] = rtp.as_slice()
                else {
                    panic!("expected a rejected UDP packet and one TCP input");
                };
                assert_eq!(frames, [&[*audio][..]]);
            } else {
                let error = player.await.unwrap().unwrap_err();
                assert!(
                    matches!(
                        &error,
                        RtspClientError::NoUdpRtp {
                            tracks: 1,
                            datagrams: 2,
                            rtp: 1,
                            rtcp: 1,
                            unexpected_pt: 1,
                            source: Some(source),
                        } if matches!(source.as_ref(), RtspClientError::ReadIdleTimeout(_))
                    ),
                    "{error:?}"
                );
                assert!(!format!("{error:?}").contains("PRIVATE"));
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn silent_negotiated_video_times_out_and_tears_down_the_dialog() {
    use client_utils::errors::ClientUtilsError;
    use media_core::delivery::{DeliveryError, DeliveryPolicy};
    use rtsp_client::errors::RtspClientError;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/silent", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { serve_tracks(&listener, Tracks::SilentMixed).await });
    let mut cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        ..Default::default()
    };
    let DeliveryPolicy::Live {
        recovery_timeout, ..
    } = &mut cfg.session.delivery
    else {
        panic!("expected live playback");
    };
    *recovery_timeout = Duration::from_millis(50);
    let (_rx, player) = start_player(&url, RtspClient::new(cfg), None);
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(matches!(
            player.await.unwrap(),
            Err(RtspClientError::ClientUtils(ClientUtilsError::Delivery(
                DeliveryError::RecoveryTimeout
            )))
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}
