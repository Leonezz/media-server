use codec_common::audio::{
    Ac3Config, AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig,
    SampleFormat, SampleRate,
};
use moq_formats::msf::MsfCatalogDocument;

use super::*;

fn subgroup(actions: &[Action], kind: MoqStandardTrackKind) -> &OutboundUniContext {
    actions
        .iter()
        .find_map(|action| match action {
            Action::OpenUniDataStream {
                context:
                    context @ OutboundUniContext::Subgroup {
                        source: moq_proto::moqt_engine::SubgroupSource::Media(track_kind),
                        ..
                    },
                ..
            } if *track_kind == kind => Some(context),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {kind:?} subgroup"))
}

async fn expect_unsupported(session: &mut Session, request: Message) {
    let (reply, actions) = session.request(request).await;
    assert!(matches!(
        reply,
        Message::RequestError(error) if error.error_code == RequestErrorCode::NotSupported
    ));
    assert!(actions.is_empty(), "unexpected delivery {actions:?}");
    assert!(!session.engine.is_closed());
}

pub(super) fn audio(codec: AudioCodecCommon) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            0,
        ),
        payload: Bytes::from_static(b"\x84\xff\xfe"),
    }
}

fn dispatch(session: &mut Session, frame: MediaFrame) -> Vec<Action> {
    session.inject(frame);
    session.engine.poll().actions
}

fn rejected_ids(actions: &[Action]) -> Vec<RequestId> {
    actions
        .iter()
        .filter_map(|action| {
            let Action::WriteStream {
                bytes,
                fin: true,
                stream_id,
            } = action
            else {
                return None;
            };
            if bytes.is_empty() {
                return None;
            }
            let Message::PublishDone(done) = Message::decode_exact(bytes.clone()).unwrap() else {
                panic!("expected PUBLISH_DONE")
            };
            assert_eq!(done.status_code, PublishDoneCode::MalformedTrack);
            Some(RequestId(stream_id.index() * 2))
        })
        .collect()
}

#[tokio::test]
async fn announced_audio_is_checked_before_subscribe_fetch_and_first_binding() {
    for codec in [AudioCodecCommon::MP3, AudioCodecCommon::AC3] {
        let mut session = Session::new().await;
        let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let mut request = CenterPublish::new(PublishProtocol::RTMP, id);
        request.track_ids.announced_audio_codec = Some(codec);
        request.track_ids.complete = true;
        let publisher = session.center.publish(request).await.unwrap();
        for request in [
            subscribe(0, "a", "audio"),
            subscribe(2, "a", "catalog"),
            fetch_track(4, "a", "audio"),
            fetch_track(6, "a", "catalog"),
        ] {
            expect_unsupported(&mut session, request).await;
            assert!(session.bindings.egress().is_none());
        }
        assert!(matches!(
            session.request(announce(8, "other")).await.0,
            Message::RequestOk(_)
        ));
        session.bindings.close().await;
        publisher.close().await.unwrap();
    }
}

#[tokio::test]
async fn known_unsupported_audio_still_allows_video_and_its_catalog() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
    let mut request = CenterPublish::new(PublishProtocol::RTMP, id);
    request.track_ids.announced_audio_codec = Some(AudioCodecCommon::AC3);
    request.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
    request.track_ids.complete = true;
    let publisher = session.center.publish(request).await.unwrap();
    for request in [subscribe(0, "a", "catalog"), subscribe(2, "a", "video")] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
    }
    expect_unsupported(&mut session, subscribe(4, "a", "audio")).await;
    let actions = dispatch(&mut session, vp8(0, b"first"));
    subgroup(&actions, MoqStandardTrackKind::Video);
    subgroup(&actions, MoqStandardTrackKind::Catalog);
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn an_av2_replay_keeps_opus_and_an_audio_only_catalog() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    publisher.send(av2_config()).await.unwrap();
    publisher.send(audio(AudioCodecCommon::OPUS)).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        publisher
            .observe_tracks()
            .wait_for(|s| s.audio_sample.is_some()),
    )
    .await
    .unwrap()
    .unwrap();
    expect_unsupported(&mut session, status(0, "a", "video")).await;
    assert!(matches!(
        session.request(status(2, "a", "catalog")).await.0,
        Message::RequestOk(_)
    ));
    let (reply, actions) = session.request(subscribe(4, "a", "audio")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    let objects = fetched(&actions, RequestId(4));
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].1.as_ref(), b"\x84\xff\xfe");
    assert_single_track_catalog(&mut session, 6, "audio").await;
    expect_unsupported(&mut session, fetch(8, "a")).await;
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn late_unsupported_sample_ends_its_track_and_catalog_requests_once() {
    use codec_common::video::reader::parse_to_nal_units;
    let vtm = include_bytes!("../../../../../analyzer/inputs/tests/vtm.vvc");
    let vvc = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: parse_to_nal_units(&vtm[..364], VideoCodecCommon::VVC, None).unwrap(),
    };
    for (kind, sample) in [("audio", audio(AudioCodecCommon::MP3)), ("video", vvc)] {
        let mut session = Session::new().await;
        assert!(matches!(
            session.request(announce(0, "a")).await.0,
            Message::RequestOk(_)
        ));
        for request in [subscribe(2, "a", "catalog"), subscribe(4, "a", kind)] {
            assert!(matches!(
                session.request(request).await.0,
                Message::SubscribeOk(_)
            ));
        }
        let actions = dispatch(&mut session, sample.clone());
        assert_eq!(rejected_ids(&actions), [RequestId(2), RequestId(4)]);
        for id in [RequestId(2), RequestId(4)] {
            assert!(!session.engine.peer_request_active(id));
            assert!(!session.bindings.egress().unwrap().is_subscribed(id));
        }
        assert!(dispatch(&mut session, sample).is_empty());
        expect_unsupported(&mut session, subscribe(6, "a", "catalog")).await;
        expect_unsupported(&mut session, fetch_track(8, "a", kind)).await;
        expect_unsupported(&mut session, status(10, "a", kind)).await;
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn switching_to_ac3_retires_only_audio_and_updates_the_video_catalog() {
    let mut session = Session::new().await;
    assert!(matches!(
        session.request(announce(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    for request in [
        subscribe(2, "a", "video"),
        subscribe(4, "a", "audio"),
        subscribe(6, "a", "catalog"),
    ] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
    }
    dispatch(&mut session, vp8(0, b"first"));
    let initial = dispatch(&mut session, audio(AudioCodecCommon::OPUS));
    let stream = StreamId::new(Side::Server, Dir::Uni, 1);
    let context = subgroup(&initial, MoqStandardTrackKind::Audio);
    session.engine.register_opened_uni_stream(context, stream);
    let ac3 = AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, 7, true, 10).unwrap());
    let actions = dispatch(&mut session, MediaFrame::audio_config(0, ac3).unwrap());
    // The driver must finish the audio data stream before PUBLISH_DONE
    // can include it in Stream Count. The other tracks remain active.
    assert!(rejected_ids(&actions).is_empty());
    assert!(
        !session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(4))
    );
    assert!(session.engine.peer_request_active(RequestId(4)));
    assert!(actions.iter().any(|action| matches!(action,
        Action::WriteStream { stream_id, fin: true, bytes } if *stream_id == stream && bytes.is_empty()
    )));
    assert!(session.engine.peer_request_active(RequestId(2)));
    assert!(session.engine.peer_request_active(RequestId(6)));
    // A bare AAC sample cannot restore a retired track or become visible to FETCH.
    assert!(dispatch(&mut session, audio(AudioCodecCommon::AAC)).is_empty());
    expect_unsupported(&mut session, subscribe(8, "a", "audio")).await;
    expect_unsupported(&mut session, fetch_track(10, "a", "audio")).await;
    assert_single_track_catalog(&mut session, 12, "video").await;
    subgroup(
        &dispatch(&mut session, vp8(10, b"live")),
        MoqStandardTrackKind::Video,
    );
    // A fresh configuration may recover audio, but must never replay old Opus.
    let opus = AudioConfig::Opus(OpusConfig::default());
    dispatch(&mut session, MediaFrame::audio_config(0, opus).unwrap());
    let (reply, actions) = session.request(subscribe(14, "a", "audio")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert!(actions.is_empty());
    session.bindings.close().await;
}

async fn assert_single_track_catalog(session: &mut Session, id: u64, name: &str) {
    let Message::Fetch(mut request) = fetch_track(id, "a", "catalog") else {
        unreachable!()
    };
    let start = session
        .bindings
        .egress()
        .unwrap()
        .timeline
        .largest(MoqStandardTrackKind::Catalog)
        .unwrap();
    request.parameters.push(MessageParameter::LocationFilter(
        LocationFilter::AbsoluteStart { start },
    ));
    let (reply, actions) = session.request(Message::Fetch(request)).await;
    assert!(matches!(reply, Message::RequestOk(_)), "{reply:?}");
    let objects = fetched(&actions, RequestId(id));
    assert_eq!(objects.len(), 1);
    let MsfCatalogDocument::Snapshot(catalog) =
        MsfCatalogDocument::from_json_slice(&objects[0].1).unwrap()
    else {
        panic!("expected a complete catalog");
    };
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(catalog.tracks[0].name, name);
}

#[tokio::test]
async fn switching_to_av2_retires_video_history_and_alias_but_keeps_audio_live() {
    use MoqStandardTrackKind::{Audio, Catalog, Video};
    let mut session = Session::new().await;
    assert!(matches!(
        session.request(announce(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    for request in [
        subscribe(2, "a", "video"),
        subscribe(4, "a", "audio"),
        subscribe(6, "a", "catalog"),
    ] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
    }
    let initial = dispatch(&mut session, vp8(0, b"first"));
    let (old, _) = timeline::live_object(&initial);
    let stream = StreamId::new(Side::Server, Dir::Uni, 1);
    session
        .engine
        .register_opened_uni_stream(subgroup(&initial, Video), stream);
    subgroup(
        &dispatch(&mut session, audio(AudioCodecCommon::OPUS)),
        Audio,
    );
    let actions = dispatch(&mut session, av2_config());
    subgroup(&actions, Catalog);
    assert!(actions.iter().any(|action| matches!(action,
        Action::WriteStream { stream_id, fin: true, bytes } if *stream_id == stream && bytes.is_empty()
    )));
    let reader = session.bindings.egress().unwrap();
    assert!(!reader.is_subscribed(RequestId(2)));
    assert!(reader.is_subscribed(RequestId(4)) && reader.is_subscribed(RequestId(6)));
    assert_eq!(reader.timeline.largest(Video), None);
    assert!(dispatch(&mut session, av2_config()).is_empty());
    expect_unsupported(&mut session, status(8, "a", "video")).await;
    expect_unsupported(&mut session, subscribe(10, "a", "video")).await;
    expect_unsupported(&mut session, fetch(12, "a")).await;
    assert_single_track_catalog(&mut session, 14, "audio").await;
    dispatch(&mut session, audio(AudioCodecCommon::OPUS));
    let (reply, actions) = session.request(fetch_track(16, "a", "audio")).await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(fetched(&actions, RequestId(16)).len(), 2);

    // A new keyframe can restart video, without reusing the retired GOP.
    dispatch(&mut session, vp8(10, b"fresh"));
    let (reply, actions) = session.request(subscribe(18, "a", "video")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    let objects = fetched(&actions, RequestId(18));
    assert_eq!(objects.len(), 1);
    assert!(objects[0].0.group > old.group);
    assert_eq!(objects[0].1, vp8_sample(b"fresh"));
    session.bindings.close().await;
}

#[tokio::test]
async fn malformed_catalog_can_retry_but_unsupported_publish_is_terminal() {
    for codec in ["mp3", "ac-3", "mp4a.40.34"] {
        let mut session = Session::new().await;
        assert!(matches!(
            session.request(announce(0, "a")).await.0,
            Message::RequestOk(_)
        ));
        let ingest = session.bindings.receivers().0.unwrap();
        let now = Instant::now();
        let push =
            |ingest: &mut super::super::Ingest, engine: &mut MoqtSessionEngine, group, payload| {
                ingest.push_object(
                    engine,
                    now,
                    RequestId::SERVER_INITIAL,
                    track("a", "catalog"),
                    TrackAlias(1),
                    moq_adapter::ingest::MoqIngestObject {
                        location: moq_formats::primitives::Location {
                            group: GroupId(group),
                            object: ObjectId(0),
                        },
                        subgroup: Some(moq_formats::primitives::SubgroupId(0)),
                        properties: &[],
                        payload,
                    },
                );
            };
        push(ingest, &mut session.engine, 0, Bytes::from_static(b"{"));
        assert!(!session.engine.is_closed());
        let catalog = |codec| {
            Bytes::from(format!(
                r#"{{"version":"draft-02","tracks":[{{"name":"audio","isLive":true,"packaging":"loc","role":"audio","codec":"{codec}","bitrate":96000,"samplerate":48000,"channelConfig":"2"}}]}}"#
            ))
        };
        push(ingest, &mut session.engine, 1, catalog("opus"));
        assert!(!session.engine.is_closed());
        push(ingest, &mut session.engine, 2, catalog(codec));
        assert!(session.engine.is_closed());
        assert!(session.engine.poll().actions.iter().any(|a| matches!(
            a, Action::CloseSession { reason, .. } if reason == "unsupported audio codec"
        )));
        session.bindings.close().await;
    }
}
