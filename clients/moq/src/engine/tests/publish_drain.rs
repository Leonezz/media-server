use super::*;

#[tokio::test]
async fn publish_drain_ignores_ping_acks_with_blackholed_streams_and_renews_on_slow_stream_acks() {
    let pump_setup_and_accept_publish = |now: Instant,
                                         cli_addr: SocketAddr,
                                         srv_addr: SocketAddr,
                                         cli: &mut MoqClientEngine<NoopTap>,
                                         srv_ep: &mut Endpoint,
                                         srv_slot: &mut Option<(
        ConnectionHandle,
        QuicMoqConnectionDriver,
    )>| {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        for _ in 0..30 {
            let mut moved = false;
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                moved = true;
                let pkt = BytesMut::from(&tx_buf[..size]);
                srv_resp_buf.clear();
                match srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    pkt,
                    &mut srv_resp_buf,
                ) {
                    Some(DatagramEvent::NewConnection(inc)) => {
                        let (ch, conn) = srv_ep.accept(inc, now, &mut srv_resp_buf, None).unwrap();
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
                    if let MoqtSessionEvent::PublishRequested { request, .. } = ev
                        && let Some(moqt) = drv.moqt_mut()
                    {
                        moqt.accept_publish(request.request_id, request.track, request.track_alias);
                    }
                }
                let _ = drv.drive(now);
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    moved = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            let _ = cli.poll_events();
            if !moved {
                break;
            }
        }
    };

    // Case 1: Blackholed STREAM (> 100B) + alive keep-alive PING (<= 100B) MUST NOT renew drain!
    {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) = publisher_and_server(
            MoqPublishMode::PublishTracks,
            Some(Duration::from_millis(400)),
            NoopTap,
        )
        .await;
        let mut srv_slot = None;
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );
        assert!(cli.is_setup_completed());

        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );

        // Push a large VP8 keyframe (~4 KiB) and begin drain, then blackhole all large STREAM datagrams
        // while allowing small keep-alive PINGs and all server ACKs through!
        let mut big_vp8 = make_synthetic_vp8_keyframe().to_vec();
        big_vp8.resize(4096, 0x33);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(big_vp8),
                },
            },
        )
        .unwrap();
        // Accept the video PUBLISH first before draining its media stream:
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
            if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                BytesMut::from(&tx_buf[..size]),
                &mut srv_resp_buf,
            ) && let Some((_, drv)) = &mut srv_slot
            {
                drv.handle_connection_event(now, cev);
            }
        }
        if let Some((_, drv)) = &mut srv_slot {
            let poll = drv.drive(now);
            for ev in poll.moqt_events {
                if let MoqtSessionEvent::PublishRequested { request, .. } = ev
                    && let Some(moqt) = drv.moqt_mut()
                {
                    moqt.accept_publish(request.request_id, request.track, request.track_alias);
                }
            }
            let _ = drv.drive(now);
            while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
        }
        cli.begin_graceful_push_drain(now);
        // Drain initial STREAM packets and DROP them (simulating MTU / stream blackhole!)
        while cli.poll_transmit(now, &mut tx_buf).is_some() {}
        let drain_start = now;
        let idle = Duration::from_millis(1200);
        let initial_deadline = cli.drain_deadline(now, idle).unwrap().unwrap();
        assert_eq!(initial_deadline, drain_start + idle);

        let mut ping_acks_seen = 0u64;
        let prev_acks = cli.driver.connection().stats().frame_rx.acks;
        for _ in 0..20 {
            now += Duration::from_millis(100);
            cli.handle_timeout(now);
            if let Some((_, drv)) = &mut srv_slot {
                drv.handle_timeout(now);
                let _ = drv.drive(now);
            }
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                // Only pass small keep-alive PING packets (<= 90 bytes); drop STREAM packets!
                if size <= 90
                    && let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                        now,
                        cli_addr,
                        Some(srv_addr.ip()),
                        None,
                        BytesMut::from(&tx_buf[..size]),
                        &mut srv_resp_buf,
                    )
                    && let Some((_, drv)) = &mut srv_slot
                {
                    drv.handle_connection_event(now, cev);
                    let _ = drv.drive(now);
                }
            }
            if let Some((_, drv)) = &mut srv_slot {
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            ping_acks_seen = cli
                .driver
                .connection()
                .stats()
                .frame_rx
                .acks
                .saturating_sub(prev_acks);
        }
        assert!(
            ping_acks_seen > 0,
            "keep-alive PINGs must have been ACKed during the blackhole window"
        );
        assert!(!cli.is_push_drain_complete());
        let final_deadline = cli.drain_deadline(now, idle).unwrap().unwrap();
        assert_eq!(
            final_deadline, initial_deadline,
            "PING ACKs + STREAM PTOs must NOT extend PublishDrain deadline"
        );
        assert!(now >= final_deadline);
    }

    // Case 2: Already-transmitted multi-packet STREAM window receiving slow steady ACKs DOES renew drain!
    {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) =
            publisher_and_server(MoqPublishMode::PublishTracks, None, NoopTap).await;
        let mut srv_slot = None;
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );
        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        let mut first_vp8 = make_synthetic_vp8_keyframe().to_vec();
        first_vp8.resize(256, 0x22);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(first_vp8),
                },
            },
        )
        .unwrap();
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );

        // Now video track is already Accepted. Push an 8 KiB keyframe (~7 QUIC packets),
        // begin drain, and capture all transmitted UDP datagrams upfront at `now`!
        let mut large_vp8 = make_synthetic_vp8_keyframe().to_vec();
        large_vp8.resize(8192, 0x44);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_ms(33),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(large_vp8),
                },
            },
        )
        .unwrap();
        cli.begin_graceful_push_drain(now);

        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        let mut wire_flight = VecDeque::new();
        while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
            wire_flight.push_back(BytesMut::from(&tx_buf[..size]));
        }
        assert!(
            wire_flight.len() >= 5,
            "expected >=5 QUIC packets in flight, got {}",
            wire_flight.len()
        );

        let idle = Duration::from_millis(800);
        let start = now;
        let _ = cli.drain_deadline(now, idle).unwrap();
        // Deliver 1 packet every 500ms (total > 2.5s > 3 * idle_timeout) WITHOUT transmitting any new client packets!
        while let Some(pkt) = wire_flight.pop_front() {
            now += Duration::from_millis(500);
            if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                pkt,
                &mut srv_resp_buf,
            ) && let Some((_, drv)) = &mut srv_slot
            {
                drv.handle_connection_event(now, cev);
                // Flush delayed ACK timer on server for each single delivered packet
                drv.handle_timeout(now + Duration::from_millis(30));
                let _ = drv.drive(now);
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            if !cli.is_push_drain_complete() {
                let dl = cli.drain_deadline(now, idle).unwrap().unwrap();
                assert!(
                    dl > now,
                    "slow steady stream ACKs must renew PublishDrain deadline (now={now:?}, dl={dl:?})"
                );
            }
        }
        assert!(now.duration_since(start) > idle * 2);
        assert!(cli.is_push_drain_complete());
    }
}

#[tokio::test]
async fn publish_negotiation_deadline_queue_bound_and_publish_namespace_drain() {
    let run_handshake = async |mode| {
        let (now, cli_addr, srv_addr, mut cli, mut srv_ep) =
            publisher_and_server(mode, None, NoopTap).await;
        let mut srv_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        for _ in 0..20 {
            let mut moved = false;
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                moved = true;
                match srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    BytesMut::from(&tx_buf[..size]),
                    &mut srv_resp_buf,
                ) {
                    Some(DatagramEvent::NewConnection(inc)) => {
                        let (ch, conn) = srv_ep.accept(inc, now, &mut srv_resp_buf, None).unwrap();
                        srv_slot = Some((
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
                        if let Some((_, drv)) = &mut srv_slot {
                            drv.handle_connection_event(now, cev);
                        }
                    }
                    _ => {}
                }
            }
            if let Some((ch, drv)) = &mut srv_slot {
                let poll = drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*ch, ep_ev) {
                        drv.handle_connection_event(now, rev);
                    }
                }
                // Complete SETUP only — withhold PUBLISH_OK / REQUEST_OK initially!
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    moved = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            if !moved {
                break;
            }
        }
        assert!(cli.is_setup_completed());
        (now, cli_addr, srv_addr, cli, srv_ep, srv_slot.unwrap())
    };

    // 1. PublishTracks: unanswered PUBLISH arms publish_negotiation_deadline & bounds PendingAccept
    {
        let (now, _, _, mut cli, _, _) = run_handshake(MoqPublishMode::PublishTracks).await;
        assert!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap()
                .is_none()
        );
        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        assert_eq!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap(),
            Some(now + Duration::from_secs(5))
        );

        let mut big = make_synthetic_vp8_keyframe().to_vec();
        big.resize(64 * 1024, 0x55);
        let vf = MediaFrame::Video {
            frame_info: codec_common::video::VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: codec_common::video::VideoFrameUnit::Vp8 {
                frame: Bytes::from(big),
            },
        };
        let mut hit_soft_backpressure = false;
        let mut hit_hard_cap = false;
        for _ in 0..400 {
            if !cli.can_accept_push_frame() {
                hit_soft_backpressure = true;
            }
            if matches!(
                cli.push_frame(now, &vf),
                Err(MoqClientError::PublishFailed(PublishFailure::QueueFull))
            ) {
                hit_hard_cap = true;
                break;
            }
        }
        assert!(hit_soft_backpressure);
        assert!(hit_hard_cap);
    }

    // A namespace must be accepted even for an empty source. When media exists,
    // drain waits for at least one media track subscription (bounded by drain_deadline),
    // without requiring every produced track to have a subscriber.
    for (has_media, video_subscriber) in [(false, false), (true, false), (true, true)] {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep, (_ch, mut srv_drv)) =
            run_handshake(MoqPublishMode::PublishNamespace).await;
        assert_eq!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap(),
            Some(now + Duration::from_secs(5))
        );
        if has_media {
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
            cli.push_frame(
                now,
                &MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: make_synthetic_vp8_keyframe(),
                    },
                },
            )
            .unwrap();
            cli.push_frame(
                now,
                &MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        20_000_000,
                    ),
                    payload: Bytes::from_static(b"\x84\xff\xfe"),
                },
            )
            .unwrap();
        }
        let idle = Duration::from_millis(200);
        cli.begin_graceful_push_drain(now);
        let _ = cli.drain_deadline(now, idle).unwrap();
        assert!(!cli.is_push_drain_complete(), "must wait for REQUEST_OK");
        assert!(!cli.can_accept_push_frame());
        assert!(matches!(
            cli.push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                }
            ),
            Err(MoqClientError::PublishFailed(PublishFailure::InputClosed))
        ));
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        srv_drv
            .moqt_mut()
            .unwrap()
            .accept_publish_namespace(RequestId(0));
        if video_subscriber {
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "catalog"),
                    moq_formats::primitives::SubscriberPriority(0),
                )
                .unwrap();
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "video"),
                    moq_formats::primitives::SubscriberPriority(32),
                )
                .unwrap();
        } else if has_media {
            // Even when RTT 1 subscribes to "catalog" and its FIN is ACKed, the
            // publisher must not prematurely seal subgroups before media SUBSCRIBE
            // or drain_deadline.
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "catalog"),
                    moq_formats::primitives::SubscriberPriority(0),
                )
                .unwrap();
        }
        let mut received = Vec::new();
        for _ in 0..10 {
            now += Duration::from_millis(35);
            srv_drv.handle_timeout(now);
            cli.handle_timeout(now);
            for event in srv_drv.drive(now).moqt_events {
                if let MoqtSessionEvent::InboundObject { track, .. } = event {
                    received.push(track.name);
                }
            }
            while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    BytesMut::from(&tx_buf[..size]),
                    &mut srv_resp_buf,
                ) {
                    srv_drv.handle_connection_event(now, cev);
                }
            }
            let _ = cli.drain_deadline(now, idle).unwrap();
        }
        assert!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap()
                .is_none()
        );
        match (has_media, video_subscriber) {
            (false, false) => {
                assert!(received.is_empty());
                assert!(cli.is_push_drain_complete());
            }
            (true, true) => {
                assert_eq!(received, ["catalog", "video"]);
                assert!(
                    cli.is_push_drain_complete(),
                    "single-track subscriber must complete drain once subscribed track FINs are ACKed"
                );
            }
            (true, false) => {
                assert_eq!(received, ["catalog"]);
                assert!(
                    !cli.is_push_drain_complete(),
                    "must wait for 2nd-RTT media SUBSCRIBEs instead of finishing after catalog-only"
                );
                assert!(
                    cli.drain_deadline(now, idle).unwrap().unwrap() <= now,
                    "drain_deadline must expire cleanly when peer never subscribes to any media track"
                );
            }
            (false, true) => unreachable!(),
        }
    }
}
