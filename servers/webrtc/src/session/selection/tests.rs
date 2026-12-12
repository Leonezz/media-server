use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use server_utils::contracts::webrtc::{
    IceMode, WebRtcPatchPayload, WebRtcSelectLayerResponse, WebRtcSignalingError,
};
use stream_center::{
    events::{PublishResponse, StreamCenterEvent},
    gop::MediaFrame,
    stream_source::StreamIdentifier,
};
use tokio::{
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;

use super::{LayerSelections, MAX_WAITING};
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
    publisher: PublishResponse,
    _center: tokio_util::task::AbortOnDropHandle<()>,
}

async fn whep_fixture(want_video: bool) -> WhepFixture {
    use crate::negotiate::{
        WhepClientAnswerParams, WhepOfferParams, generate_whep_offer,
        negotiate_whep_server_offer_as_client,
    };
    use stream_center::{
        stream_center::StreamCenter,
        stream_source::{PlayProtocol, PublishProtocol},
    };

    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "viewer".into(),
    };
    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        center.run().await.unwrap()
    }));
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let sub = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &id, &HashMap::new())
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
    let mut session = WebRtcSession::new(
        "viewer".into(),
        id,
        ice,
        cert.dtls_cert,
        offer,
        BoundUdpSockets {
            v4: None,
            v6: None,
            port: 8000,
        },
        tx,
        mpsc::unbounded_channel().0,
        cmd_rx,
        StreamHandle::Subscribe(Box::new(sub)),
        obs,
    )
    .unwrap();
    session
        .engine
        .handle_patch(now, None, WebRtcPatchPayload::AnswerSdp(answer.local_sdp))
        .unwrap();

    WhepFixture {
        session,
        commands: cmd_tx,
        publisher,
        _center: task,
    }
}

#[tokio::test]
async fn audio_only_whep_does_not_select_video_layers_or_request_keyframes_on_lag() {
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    use stream_center::stream_center::StreamCenter;

    let WhepFixture {
        mut session,
        publisher,
        _center,
        ..
    } = whep_fixture(false).await;
    let StreamHandle::Subscribe(sub) = &mut session.stream_handle else {
        unreachable!()
    };
    // The source still offers video, but this viewer will reject that track.
    assert!(sub.has_video);
    let (control, requests) = mpsc::channel(8);
    sub.control_sender = control;
    for n in 0..400 {
        publisher
            .frame_sender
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
    StreamCenter::unpublish(&session.stream_center_tx, &session.stream_id)
        .await
        .unwrap();
    let first = sub.media_receiver.recv().await.unwrap();
    assert_eq!(sub.media_receiver.len(), 399);

    session.handle_whep_egress_batch(first);
    assert!(requests.is_empty(), "audio backlog requested video");
    for layer in [None, Some("high".into())] {
        let (responder, mut response) = oneshot::channel();
        LayerSelections::default().enqueue(&session, layer, responder);
        assert!(matches!(
            response.try_recv().unwrap(),
            Err(WebRtcSignalingError::BadRequest(_))
        ));
    }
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
async fn stalled_selection_does_not_block_patch_or_close() {
    let WhepFixture {
        mut session,
        commands,
        publisher: _publisher,
        _center,
    } = whep_fixture(true).await;
    let (tx, mut selections) = mpsc::unbounded_channel();
    session.stream_center_tx = tx;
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
        _center,
    } = whep_fixture(true).await;
    let (tx, mut selections) = mpsc::unbounded_channel();
    session.stream_center_tx = tx;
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
    let (tx, mut events) = mpsc::unbounded_channel();
    session.stream_center_tx = tx;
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
