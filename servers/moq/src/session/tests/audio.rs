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
                context: context @ OutboundUniContext::Subgroup { track_kind, .. },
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
    session
        .bindings
        .dispatch_batch(&mut session.engine, frame)
        .unwrap();
    session.engine.poll().actions
}

fn rejected_ids(actions: &[Action]) -> Vec<RequestId> {
    actions
        .iter()
        .filter_map(|action| {
            let Action::WriteStream {
                bytes, fin: true, ..
            } = action
            else {
                return None;
            };
            if bytes.is_empty() {
                return None;
            }
            let Message::RequestError(error) = Message::decode_exact(bytes.clone()).unwrap() else {
                panic!("expected REQUEST_ERROR")
            };
            assert_eq!(error.error_code, RequestErrorCode::NotSupported);
            Some(error.request_id)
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
async fn late_unsupported_sample_ends_audio_and_catalog_requests_once() {
    let mut session = Session::new().await;
    assert!(matches!(
        session.request(announce(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    for request in [subscribe(2, "a", "catalog"), subscribe(4, "a", "audio")] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
    }
    let actions = dispatch(&mut session, audio(AudioCodecCommon::MP3));
    assert_eq!(rejected_ids(&actions), [RequestId(2), RequestId(4)]);
    for id in [RequestId(2), RequestId(4)] {
        assert!(!session.engine.peer_request_active(id));
        assert!(!session.bindings.egress().unwrap().is_subscribed(id));
    }
    assert!(dispatch(&mut session, audio(AudioCodecCommon::MP3)).is_empty());
    expect_unsupported(&mut session, subscribe(6, "a", "catalog")).await;
    expect_unsupported(&mut session, fetch_track(8, "a", "audio")).await;
    session.bindings.close().await;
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
    assert_eq!(rejected_ids(&actions), [RequestId(4)]);
    assert!(actions.iter().any(|action| matches!(action,
        Action::WriteStream { stream_id, fin: true, bytes } if *stream_id == stream && bytes.is_empty()
    )));
    assert!(session.engine.peer_request_active(RequestId(2)));
    assert!(session.engine.peer_request_active(RequestId(6)));
    // A bare AAC sample cannot restore a retired track or become visible to FETCH.
    assert!(dispatch(&mut session, audio(AudioCodecCommon::AAC)).is_empty());
    expect_unsupported(&mut session, subscribe(8, "a", "audio")).await;
    expect_unsupported(&mut session, fetch_track(10, "a", "audio")).await;
    let (reply, actions) = session.request(fetch_track(12, "a", "catalog")).await;
    assert!(matches!(reply, Message::FetchOk(_)));
    let bytes = actions
        .into_iter()
        .find_map(|action| match action {
            Action::OpenUniDataStream {
                context: OutboundUniContext::Fetch { .. },
                initial_bytes,
                ..
            } => Some(initial_bytes),
            _ => None,
        })
        .unwrap();
    let mut reader = ByteReader::new(bytes);
    assert!(matches!(
        UniStreamHeader::decode(&mut reader).unwrap(),
        UniStreamHeader::Fetch(_)
    ));
    let record = FetchObjectRecord::decode(&mut reader).unwrap();
    let MsfCatalogDocument::Snapshot(catalog) =
        MsfCatalogDocument::from_json_slice(&record.payload).unwrap()
    else {
        panic!("expected a complete catalog");
    };
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(catalog.tracks[0].name, "video");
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
                    track("a", "catalog"),
                    TrackAlias(1),
                    GroupId(group),
                    ObjectId(0),
                    &[],
                    payload,
                );
            };
        push(ingest, &mut session.engine, 0, Bytes::from_static(b"{"));
        assert!(!session.engine.is_closed());
        let catalog = |codec| {
            Bytes::from(format!(
                r#"{{"version":1,"tracks":[{{"name":"audio","role":"audio","isLive":true,"packaging":"loc","codec":"{codec}"}}]}}"#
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
