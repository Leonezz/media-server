//! AV2 has no MPEG-TS mapping. Check both preflight and changes on a live
//! connection, including a source whose audio would otherwise mask the error.
use super::*;
use codec_common::video::reader::parse_to_nal_units;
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
    let (url, serve, proxy) =
        bind_egress(protocol, "av2", None, handle.clone(), hub.clone(), cancel).await;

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
