use super::*;

#[tokio::test]
async fn publish_namespace_short_one_gop_delivers_second_rtt_media_subscribes() {
    publish_short_gop(false, false).await;
}

#[tokio::test]
async fn announce_keeps_audio_subscription_open_after_video_fin_ack() {
    publish_short_gop(false, true).await;
}

#[tokio::test]
async fn announce_delivers_audio_at_the_first_video_boundary() {
    publish_short_gop(true, false).await;
}

async fn publish_short_gop(audio_first: bool, delayed_audio: bool) {
    let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) =
        publisher_and_server(MoqPublishMode::PublishNamespace, None, NoopTap).await;
    // Queue 1 GOP + immediate EOF before RTT 1 even finishes.
    cli.push_frame(
        now,
        &MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Default::default())),
            layer_id: None,
        },
    )
    .unwrap();
    cli.push_frame(
        now,
        &MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        },
    )
    .unwrap();
    let video = MediaFrame::Video {
        frame_info: codec_common::video::VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp8 {
            frame: make_synthetic_vp8_keyframe(),
        },
    };
    let audio = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            if audio_first { 0 } else { 20_000_000 },
        ),
        payload: Bytes::from_static(b"\x84\xff\xfe"),
    };
    for frame in if audio_first {
        [&audio, &video]
    } else {
        [&video, &audio]
    } {
        cli.push_frame(now, frame).unwrap();
    }
    cli.begin_graceful_push_drain(now);

    let mut srv_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
    let mut tx_buf = Vec::with_capacity(65536);
    let mut srv_resp_buf = Vec::with_capacity(4096);
    let mut received = Vec::new();
    let mut catalog_acked_before_media = false;
    let mut video_subscribed = false;
    let mut audio_subscribed = false;

    let pump_step = |now: Instant,
                     cli: &mut MoqClientEngine<NoopTap>,
                     srv_ep: &mut Endpoint,
                     srv_slot: &mut Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
                     tx_buf: &mut Vec<u8>,
                     srv_resp_buf: &mut Vec<u8>,
                     received: &mut Vec<String>| {
        while let Some((_, size)) = cli.poll_transmit(now, tx_buf) {
            srv_resp_buf.clear();
            match srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                BytesMut::from(&tx_buf[..size]),
                srv_resp_buf,
            ) {
                Some(DatagramEvent::NewConnection(inc)) => {
                    let (ch, conn) = srv_ep.accept(inc, now, srv_resp_buf, None).unwrap();
                    *srv_slot = Some((
                        ch,
                        QuicMoqConnectionDriver::new(
                            now,
                            conn,
                            "/moq",
                            MoqtEngineConfig::default(),
                        ),
                    ));
                }
                Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                    if let Some((_, drv)) = srv_slot {
                        drv.handle_connection_event(now, cev);
                    }
                }
                _ => {}
            }
        }
        if let Some((ch, drv)) = srv_slot {
            let poll = drv.drive(now);
            for ep_ev in poll.endpoint_events {
                if let Some(rev) = srv_ep.handle_event(*ch, ep_ev) {
                    drv.handle_connection_event(now, rev);
                }
            }
            for ev in poll.moqt_events {
                match ev {
                    MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                        let moqt = drv.moqt_mut().unwrap();
                        moqt.accept_publish_namespace(request.request_id);
                        // RTT 1: server subscribes only to "catalog" first!
                        moqt.send_server_subscribe(
                            FullTrackName::new(request.namespace, "catalog"),
                            moq_formats::primitives::SubscriberPriority(0),
                        )
                        .unwrap();
                    }
                    MoqtSessionEvent::InboundObject { track, .. }
                    | MoqtSessionEvent::InboundFetchObject {
                        track,
                        record: FetchObjectRecord::Object { .. },
                        ..
                    } => {
                        received.push(track.name_str().unwrap().to_owned());
                    }
                    _ => {}
                }
            }
            let _ = drv.drive(now);
            while let Some(tx) = drv.poll_transmit(now, 1, tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
        }
    };

    for _ in 0..24 {
        now += Duration::from_millis(20);
        cli.handle_timeout(now);
        if let Some((_, drv)) = &mut srv_slot {
            drv.handle_timeout(now);
        }
        pump_step(
            now,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
            &mut tx_buf,
            &mut srv_resp_buf,
            &mut received,
        );

        // Once "catalog" has arrived AND its FIN ACK has reached the client, verify
        // the client has NOT prematurely sealed subgroups before RTT 2 media SUBSCRIBEs!
        if received == ["catalog"] && !cli.driver.has_pending_delivery() && !video_subscribed {
            catalog_acked_before_media = true;
            assert!(
                !cli.is_push_drain_complete(),
                "must stay open for 2nd-RTT media SUBSCRIBEs after catalog FIN ACK"
            );
            let (_, drv) = srv_slot.as_mut().unwrap();
            let moqt = drv.moqt_mut().unwrap();
            moqt.send_server_subscribe(
                FullTrackName::new(cli.namespace.clone(), "video"),
                moq_formats::primitives::SubscriberPriority(32),
            )
            .unwrap();
            video_subscribed = true;
            let _ = drv.drive(now);
        }
        if video_subscribed
            && !audio_subscribed
            && (!delayed_audio
                || (received == ["catalog", "video"] && !cli.driver.has_pending_delivery()))
        {
            assert!(
                !cli.is_push_drain_complete(),
                "the first media FIN cannot seal the namespace"
            );
            let (_, drv) = srv_slot.as_mut().unwrap();
            drv.moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "audio"),
                    moq_formats::primitives::SubscriberPriority(16),
                )
                .unwrap();
            let _ = drv.drive(now);
            audio_subscribed = true;
        }
    }

    assert!(catalog_acked_before_media);
    assert!(video_subscribed);
    assert!(audio_subscribed);
    if delayed_audio {
        // The audio request was sent only after the video FIN was acknowledged.
        assert_eq!(received, ["catalog", "video", "audio"]);
    } else {
        // In the same flight, the audio Fill (priority 16) precedes video (32)
        // regardless of which frame the publisher received first.
        assert_eq!(received, ["catalog", "audio", "video"]);
    }
    assert!(cli.is_push_drain_complete());
}
