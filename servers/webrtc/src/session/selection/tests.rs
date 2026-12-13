use std::time::{Duration, Instant};
use stream_types::StreamIdentifier;

use server_utils::contracts::webrtc::{
    IceMode, WebRtcPatchPayload, WebRtcSelectLayerResponse, WebRtcSignalingError,
};
use stream_center::{
    control::StreamControl,
    events::{Publication, PublishRequest, SubscribeRequest},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    test_support::{StreamCenterEvent, channel, override_center},
};
use tokio::{
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;

use super::{LayerSelections, MAX_WAITING};
use crate::session::tests::spawn_center;
use crate::{
    cert::ServerCertificate,
    ice::{IceAgent, IceAgentConfig, IceRole},
    obs::WebRtcSessionObs,
    session::{SessionCommand, StreamHandle, WebRtcSession, tests::assert_patch_responds},
    transport::BoundUdpSockets,
};

struct WhepFixture {
    session: WebRtcSession,
    commands: mpsc::Sender<SessionCommand>,
    publisher: Publication,
    center: StreamCenterHandle,
    _center: tokio_util::task::AbortOnDropHandle<()>,
}

async fn pending_offer(want_video: bool) -> (WhepFixture, String) {
    use crate::negotiate::{
        WhepClientAnswerParams, WhepOfferParams, generate_whep_offer,
        negotiate_whep_server_offer_as_client,
    };
    use stream_center::stream_source::{PlayProtocol, PublishProtocol};

    let id = StreamIdentifier::new("live".into(), "viewer".into()).unwrap();
    let (tx, task) = spawn_center();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let sub = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    let now = Instant::now();
    let ice = IceAgent::new(now, IceAgentConfig::default());
    let cert = ServerCertificate::generate().unwrap();
    let offer = generate_whep_offer(WhepOfferParams {
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
        cert_fingerprint: &cert.sha256_fingerprint,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: Default::default(),
    })
    .unwrap();
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &offer.answer_sdp,
        local_ufrag: "playerUfrag",
        local_pwd: "playerPassword123456789012",
        cert_fingerprint: &cert.sha256_fingerprint,
        local_candidates: &[],
        want_audio: true,
        want_video,
    })
    .unwrap();
    let obs = WebRtcSessionObs::register(
        &observability::ObservabilityHub::noop(),
        "viewer".into(),
        id.to_string(),
        IceMode::Lite,
        IceRole::Controlled,
        ice.local_ufrag().to_owned(),
        &offer,
        &[],
        8000,
    );
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let session = WebRtcSession::new(
        "viewer".into(),
        ice,
        cert.dtls_cert,
        offer,
        BoundUdpSockets {
            v4: None,
            v6: None,
            port: 8000,
        },
        mpsc::unbounded_channel().0,
        cmd_rx,
        StreamHandle::Subscribe(Box::new(sub)),
        obs,
    )
    .unwrap();
    (
        WhepFixture {
            session,
            commands: cmd_tx,
            publisher,
            center: tx,
            _center: task,
        },
        answer.local_sdp,
    )
}

async fn whep_fixture(want_video: bool) -> WhepFixture {
    let (mut fixture, answer) = pending_offer(want_video).await;
    let accepted = fixture
        .session
        .engine
        .prepare_answer(None, &answer)
        .unwrap();
    fixture
        .session
        .engine
        .commit_answer(Instant::now(), accepted)
        .unwrap();
    fixture
}

#[tokio::test]
async fn audio_only_whep_does_not_select_video_layers_or_request_keyframes_on_lag() {
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };

    let WhepFixture {
        mut session,
        mut publisher,
        _center,
        ..
    } = whep_fixture(false).await;
    let StreamHandle::Subscribe(sub) = &mut session.stream_handle else {
        unreachable!()
    };
    // The source still offers video, but this viewer will reject that track.
    assert!(sub.has_video());
    for n in 0..450 {
        publisher
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    n * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
            })
            .await
            .unwrap();
    }
    time::timeout(Duration::from_secs(1), async {
        while sub.len() < 400 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("waiting for audio backlog");
    let pending = sub.len();
    let first = sub.recv().await.unwrap().unwrap();
    session.handle_whep_egress_batch(first).unwrap();
    let StreamHandle::Subscribe(sub) = &session.stream_handle else {
        unreachable!()
    };
    assert_eq!(
        sub.len(),
        pending - 16,
        "audio backlog was fast-forwarded as video"
    );

    // A targeted request is a FIFO barrier. A spurious backlog PLI would be first.
    sub.try_control(StreamControl::RequestLayerKeyFrame {
        layer_id: "barrier".into(),
    })
    .unwrap();
    assert!(matches!(
        time::timeout(Duration::from_secs(1), publisher.recv_control()).await.unwrap(),
        Some(StreamControl::RequestLayerKeyFrame { layer_id }) if layer_id == "barrier"
    ));
    for layer in [None, Some("high".into())] {
        let (responder, mut response) = oneshot::channel();
        LayerSelections::default().enqueue(&session, layer, responder);
        assert!(matches!(
            response.try_recv().unwrap(),
            Err(WebRtcSignalingError::BadRequest(_))
        ));
    }
}

fn intercept_control(
    session: &mut WebRtcSession,
) -> (
    StreamCenterHandle,
    mpsc::UnboundedReceiver<StreamCenterEvent>,
) {
    let StreamHandle::Subscribe(sub) = &mut session.stream_handle else {
        unreachable!()
    };
    let (proxy, events) = channel();
    override_center(sub, &proxy);
    (proxy, events)
}

fn select_layer(
    commands: &mpsc::Sender<SessionCommand>,
    layer: &str,
) -> oneshot::Receiver<Result<WebRtcSelectLayerResponse, WebRtcSignalingError>> {
    let (responder, result) = oneshot::channel();
    commands
        .try_send(SessionCommand::SelectLayer {
            encoding_id: Some(layer.into()),
            responder,
        })
        .unwrap();
    result
}

#[tokio::test]
async fn pending_answer_allows_trickle_cancellation_and_close() {
    time::timeout(Duration::from_secs(2), async {
        let (
            WhepFixture {
                mut session,
                commands,
                publisher: _publisher,
                center,
                _center,
            },
            answer,
        ) = pending_offer(false).await;
        let (_proxy, mut events) = intercept_control(&mut session);
        let (notify, mut notifications) = mpsc::unbounded_channel();
        session.notify_tx = notify;
        let run = tokio::spawn(session.run());
        let submit = || {
            let (responder, reply) = oneshot::channel();
            commands
                .try_send(SessionCommand::Patch {
                    if_match: None,
                    payload: WebRtcPatchPayload::AnswerSdp(answer.clone()),
                    responder,
                })
                .unwrap();
            reply
        };
        let first = submit();
        let Some(StreamCenterEvent::Validate {
            audio: true,
            video: false,
            mut result_sender,
            ..
        }) = events.recv().await
        else {
            panic!("wrong validation request")
        };
        assert_patch_responds(&commands).await;
        assert!(matches!(
            select_layer(&commands, "high").await.unwrap(),
            Err(WebRtcSignalingError::Conflict(_))
        ));
        assert!(
            events.is_empty(),
            "selection reached the source during PATCH"
        );
        assert!(matches!(
            submit().await.unwrap(),
            Err(WebRtcSignalingError::Conflict(_))
        ));
        drop(first);
        result_sender.closed().await;

        // Cancellation released the check and left the offer uncommitted.
        let second = submit();
        let Some(StreamCenterEvent::Validate { result_sender, .. }) = events.recv().await else {
            panic!("missing second validation request")
        };
        commands.try_send(SessionCommand::Close).unwrap();
        let cleanup = events.recv().await.unwrap();
        assert!(matches!(cleanup, StreamCenterEvent::Unsubscribe { .. }));
        assert!(
            notifications.is_empty(),
            "Closed preceded unsubscribe confirmation"
        );
        stream_center::test_support::forward(&center, cleanup).unwrap();
        run.await.unwrap();
        assert!(matches!(
            notifications.try_recv(),
            Ok(crate::session::SessionNotify::Closed { .. })
        ));
        assert!(result_sender.is_closed());
        assert!(matches!(
            second.await.unwrap(),
            Err(WebRtcSignalingError::NotFound(_))
        ));
    })
    .await
    .expect("pending answer blocked the session");
}

#[tokio::test]
async fn stalled_selection_does_not_block_patch_or_close() {
    let WhepFixture {
        mut session,
        commands,
        publisher: _publisher,
        center,
        _center,
    } = whep_fixture(true).await;
    let (_proxy, mut selections) = intercept_control(&mut session);
    let run = tokio::spawn(session.run());
    let first = select_layer(&commands, "high");
    let Some(StreamCenterEvent::SelectLayer { result_sender, .. }) =
        time::timeout(Duration::from_secs(1), selections.recv())
            .await
            .unwrap()
    else {
        panic!("missing selection")
    };
    let second = select_layer(&commands, "low");
    assert_patch_responds(&commands).await;
    assert!(selections.is_empty());
    commands.try_send(SessionCommand::Close).unwrap();
    let cleanup = time::timeout(Duration::from_secs(1), selections.recv())
        .await
        .unwrap()
        .unwrap();
    stream_center::test_support::forward(&center, cleanup).unwrap();
    time::timeout(Duration::from_secs(1), run)
        .await
        .expect("close blocked")
        .unwrap();
    assert!(result_sender.is_closed());
    for response in [first, second] {
        assert!(matches!(
            response.await.unwrap(),
            Err(WebRtcSignalingError::NotFound(_))
        ));
    }
}

#[tokio::test]
async fn selections_are_ordered_and_skip_cancelled_waiters() {
    use stream_center::{errors::StreamCenterError, events::LayerSelectionResult};

    let WhepFixture {
        mut session,
        commands,
        publisher: _publisher,
        center,
        _center,
    } = whep_fixture(true).await;
    let (_proxy, mut selections) = intercept_control(&mut session);
    let run = tokio::spawn(session.run());
    let first = select_layer(&commands, "high");
    drop(select_layer(&commands, "cancelled"));
    let second = select_layer(&commands, "invalid");
    assert_patch_responds(&commands).await;
    let StreamCenterEvent::SelectLayer {
        target_layer,
        result_sender,
        ..
    } = selections.try_recv().unwrap()
    else {
        panic!("missing first selection")
    };
    assert_eq!(target_layer.as_deref(), Some("high"));
    assert!(selections.is_empty());
    result_sender
        .send(Ok(LayerSelectionResult {
            active_layer: Some("low".into()),
            target_layer,
            available_layers: vec!["high".into(), "low".into()],
            switch_count: 0,
        }))
        .unwrap();
    let response = time::timeout(Duration::from_secs(1), first)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.target_layer.as_deref(), Some("high"));
    assert_eq!(response.active_layer.as_deref(), Some("low"));
    let StreamCenterEvent::SelectLayer {
        target_layer,
        result_sender,
        ..
    } = selections.try_recv().unwrap()
    else {
        panic!("missing next selection")
    };
    assert_eq!(target_layer.as_deref(), Some("invalid"));
    result_sender
        .send(Err(StreamCenterError::InvalidLayer("invalid".into())))
        .unwrap();
    assert!(matches!(
        time::timeout(Duration::from_secs(1), second)
            .await
            .unwrap()
            .unwrap(),
        Err(WebRtcSignalingError::BadRequest(_))
    ));
    commands.try_send(SessionCommand::Close).unwrap();
    stream_center::test_support::forward(&center, selections.recv().await.unwrap()).unwrap();
    run.await.unwrap();
}

#[tokio::test]
async fn stalled_selection_bounds_work_until_the_late_reply_arrives() {
    let WhepFixture {
        mut session,
        publisher: _publisher,
        _center,
        ..
    } = whep_fixture(true).await;
    let (_proxy, mut events) = intercept_control(&mut session);
    let mut selections = LayerSelections::default();
    let request = |selections: &mut LayerSelections, session: &WebRtcSession| {
        let (responder, reply) = oneshot::channel();
        selections.enqueue(session, None, responder);
        reply
    };
    let replies: Vec<_> = (0..=MAX_WAITING)
        .map(|_| request(&mut selections, &session))
        .collect();
    let StreamCenterEvent::SelectLayer { result_sender, .. } = events.try_recv().unwrap() else {
        panic!("missing initial selection")
    };
    assert!(matches!(
        request(&mut selections, &session).try_recv().unwrap(),
        Err(WebRtcSignalingError::Internal(_))
    ));
    assert!(events.is_empty());

    selections.active.as_mut().unwrap().deadline = time::Instant::now();
    let expired = selections.next().await;
    assert!(expired.is_none());
    selections.complete(&mut session, expired);
    for mut reply in replies {
        assert_eq!(reply.try_recv().unwrap(), Err(super::timed_out()));
    }
    assert!(matches!(
        request(&mut selections, &session).try_recv().unwrap(),
        Err(WebRtcSignalingError::Internal(_))
    ));
    assert!(events.is_empty());

    drop(result_sender);
    let late = selections.next().await;
    selections.complete(&mut session, late);
    let _next = request(&mut selections, &session);
    assert!(matches!(
        events.try_recv(),
        Ok(StreamCenterEvent::SelectLayer { .. })
    ));
}
