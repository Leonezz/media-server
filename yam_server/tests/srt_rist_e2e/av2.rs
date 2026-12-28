//! AV2 has no MPEG-TS mapping. Check both preflight and changes on a live
//! connection, including a source whose audio would otherwise mask the error.
use super::*;
use codec_common::video::reader::parse_to_nal_units;
use futures::FutureExt;
use observability::NodeLifecycle;
use stream_center::events::{Publication, PublishRequest};

async fn announce_av2(source: &Publication) {
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let VideoFrameUnit::Av2 { unit } =
        parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap()
    else {
        unreachable!()
    };
    source
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 120_000_000,
            config: Box::new(unit.config().unwrap().clone().into()),
            layer_id: None,
        })
        .await
        .unwrap();
    source
        .observe_tracks()
        .wait_for(|t| t.codecs.video == Some(VideoCodecCommon::AV2))
        .await
        .unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Transport {
    Srt,
    Rist(RistProfile),
}

const TRANSPORTS: [Transport; 3] = [
    Transport::Srt,
    Transport::Rist(RistProfile::Simple),
    Transport::Rist(RistProfile::Main),
];

#[tokio::test]
async fn known_av2_cannot_silently_downgrade_to_audio() {
    for protocol in TRANSPORTS {
        verify_rejection(protocol, true).await;
    }
}

#[tokio::test]
async fn late_av2_configuration_ends_playback_before_the_first_video_sample() {
    for protocol in TRANSPORTS {
        verify_rejection(protocol, false).await;
    }
}

async fn verify_rejection(protocol: Transport, known: bool) {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let hub = ObservabilityHub::with_defaults();
    let auth = AdmissionService::local_development();
    let (url, serve, proxy) = match protocol {
        Transport::Srt => {
            let server = PreparedSrtServer::bind(
                SrtServerConfig {
                    address: Ipv4Addr::LOCALHOST.into(),
                    port: 0,
                    latency_ms: 60,
                    ..Default::default()
                },
                handle.clone(),
                auth,
                Some(hub.clone()),
            )
            .await
            .unwrap();
            let url = format!(
                "srt://{}?mode=caller&streamid=#!::r=live/av2,m=request&latency=60",
                server.local_addr()
            );
            (
                url,
                async move { server.run_until(cancel).await.unwrap() }.left_future(),
                None,
            )
        }
        Transport::Rist(profile) => {
            let server = PreparedRistServer::bind(
                RistServerConfig {
                    address: Ipv4Addr::LOCALHOST.into(),
                    port: 0,
                    mode: RistServerMode::Egress,
                    profile,
                    stream: "av2".into(),
                    ..Default::default()
                },
                handle.clone(),
                auth,
                Some(hub.clone()),
            )
            .await
            .unwrap();
            let name = match profile {
                RistProfile::Simple => "simple",
                RistProfile::Main => "main",
            };
            // Keep the server-facing socket bound across a Main profile reconnect.
            let (address, proxy) = if profile == RistProfile::Main {
                let (peer, token, _) =
                    spawn_udp_proxy(server.local_addr(), false, false, false).await;
                (peer, Some(token.drop_guard()))
            } else {
                (server.local_addr(), None)
            };
            let url = format!("rist://{address}?profile={name}");
            (
                url,
                async move { server.run_until(cancel).await.unwrap() }.right_future(),
                proxy,
            )
        }
    };

    let exercise = async {
        let id = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
        let source = handle
            .publish(PublishRequest::new(PublishProtocol::CmafIngest, id.clone()))
            .await
            .unwrap();
        for frame in sample_frames(3).into_iter().filter(MediaFrame::is_audio) {
            source.send(frame).await.unwrap();
        }
        source
            .observe_tracks()
            .wait_for(|t| t.audio_sample.is_some())
            .await
            .unwrap();
        if known {
            announce_av2(&source).await;
        }
        let (tx, mut rx) = mpsc::channel(16);

        let play = async {
            let mut sink = TokioMpscMediaSink::new(tx);
            match protocol {
                Transport::Srt => {
                    let result = SrtClient::default().pull(&url, &mut sink, None).await;
                    if known {
                        assert!(
                            matches!(
                                result,
                                Err(SrtClientError::Rejected {
                                    reason: SrtRejectReason::Resource
                                })
                            ),
                            "{result:?}"
                        );
                    } else {
                        result.unwrap();
                    }
                }
                Transport::Rist(_) => {
                    // RIST signals neither rejection nor EOF. Keep sending ordinary
                    // receiver reports beyond the first retry interval.
                    let error = RistClient::new(RistClientConfig {
                        read_idle_timeout: Duration::from_millis(1200),
                        ..Default::default()
                    })
                    .pull(&url, &mut sink, None)
                    .await
                    .unwrap_err();
                    assert!(
                        matches!(
                            error,
                            rist_client::RistClientError::Proto(
                                rist_proto::RistProtoError::Timeout
                            )
                        ),
                        "{error:?}"
                    );
                    assert_eq!(hub.list_nodes(Some("rist_session"), true).len(), 1);
                }
            }
        };
        let observe = async {
            if known && matches!(protocol, Transport::Srt) {
                return;
            }
            if !known {
                // Confirm real audio playback before the video track appears.
                while !matches!(
                    rx.recv().await.expect("no audio before AV2"),
                    MediaFrame::Audio { .. }
                ) {}
                announce_av2(&source).await;
            }
            loop {
                let failed = hub.list_nodes(None, true).iter().any(|node| {
                    matches!(&node.lifecycle, NodeLifecycle::Closed { reason, .. } if reason == "mux_failed")
                });
                if failed && handle.describe(&id).await.unwrap().subscriber_count == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::join!(Box::pin(play), observe);
        if known {
            assert!(rx.is_empty());
            // An explicit audio-only selection remains usable on the same source.
            let audio = PlaybackOptions::new(
                stream_types::TrackSelection::AudioOnly,
                Default::default(),
                Default::default(),
            )
            .unwrap();
            let play = match protocol {
                Transport::Srt => PlayProtocol::SRT,
                Transport::Rist(_) => PlayProtocol::RIST,
            };
            let mut sub = handle
                .subscribe(SubscribeRequest::same_publication(
                    play,
                    source.key().clone(),
                    audio,
                ))
                .await
                .unwrap();
            let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
            let mut out = BytesMut::new();
            while out.is_empty() {
                let frame = sub.recv().await.unwrap().unwrap();
                assert!(!frame.is_video());
                mux.push_frame(&frame, &mut out).unwrap();
            }
            sub.close().await.unwrap();
        }
        assert_eq!(handle.describe(&id).await.unwrap().subscriber_count, 0);
        source.close().await.unwrap();
        if proxy.is_some() {
            verify_same_peer_recovery(&handle, &hub, id, &url).await;
        }
        stop.cancel();
    };
    let (c, (), ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(
            center.run_until(stop.cancelled()),
            serve,
            Box::pin(exercise)
        )
    })
    .await
    .unwrap_or_else(|_| panic!("{protocol:?} did not release the AV2 subscription, known={known}"));
    c.unwrap();
}

async fn verify_same_peer_recovery(
    handle: &stream_center::stream_center::StreamCenterHandle,
    hub: &ObservabilityHub,
    stream: StreamIdentifier,
    url: &str,
) {
    // The old reader has timed out. Leave its address quiet for one cooldown.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let source = handle
        .publish(PublishRequest::new(PublishProtocol::SRT, stream))
        .await
        .unwrap();
    let (tx, mut frames) = mpsc::channel(16);
    let (stop, mut control) = mpsc::channel(1);
    let play = async {
        RistClient::default()
            .pull(url, &mut TokioMpscMediaSink::new(tx), Some(&mut control))
            .await
            .unwrap();
    };
    let publish = async {
        wait_for_players(handle, "av2", 1).await;
        let fixture = vvc::Fixture::vtm();
        for frame in fixture.frames() {
            source.send(frame).await.unwrap();
        }
        fixture.expect_gop(&mut frames).await;
        let sessions = hub.list_nodes(Some("rist_session"), true);
        assert_eq!(sessions.len(), 2);
        let peer = |i: usize| sessions[i].snapshot["peer_addr"].as_str().unwrap();
        assert_eq!(peer(0), peer(1));
        stop.send(ClientControl::Stop).await.unwrap();
    };
    tokio::join!(Box::pin(play), publish);
    source.close().await.unwrap();
}
