//! Feed independent subgroup streams in QUIC delivery order, then check the
//! objects admitted to the depackager and the media seen by a center reader.
use super::*;
use moq_adapter::ingest::DEFAULT_PENDING_TRACK_EXPIRY;
use stream_center::{events::SubscribeRequest as CenterSubscribe, stream_source::PlayProtocol};

const VIDEO: RequestId = RequestId(2);
const ALIAS: TrackAlias = TrackAlias(2);

async fn catalog(session: &mut Session, now: Instant, group: u64, mapping: &str, rate: u64) {
    let document = format!(
        r#"{{"version":"draft-02","tracks":[
        {{"name":"video","isLive":true,"packaging":"loc","codec":"vp8","role":"video",
         "packagingMetadata":"streamMapping={mapping}","framerate":30,"bitrate":{rate}}}]}}"#
    );
    push_inbound_object(
        session,
        now,
        RequestId(0),
        "a",
        "catalog",
        TrackAlias(1),
        group,
        0,
        vec![],
        Bytes::from(document),
    )
    .await;
}

async fn announced(now: Instant) -> Session {
    let mut session = Session::new().await;
    for (id, name, alias) in [(0, "catalog", 1), (VIDEO.0, "video", ALIAS.0)] {
        assert!(matches!(
            session
                .request_at(now, publish_named(id, "a", name, alias))
                .await
                .0,
            Message::RequestOk(_)
        ));
    }
    session
}

async fn published(now: Instant) -> Session {
    let mut session = announced(now).await;
    catalog(&mut session, now, 0, "object", 600000).await;
    session
}

async fn video(session: &mut Session, now: Instant, group: u64, object: u64) {
    inbound(
        session,
        now,
        MoqtSessionEvent::InboundObject {
            request_id: VIDEO,
            track: track("a", "video"),
            track_alias: ALIAS,
            group_id: GroupId(group),
            subgroup_id: SubgroupId(object),
            object_id: ObjectId(object),
            status: ObjectStatus::Normal,
            properties: vec![LocProperty::Timestamp(object * 33_000)],
            raw_properties: Bytes::new(),
            payload: vp8_sample(b"independent"),
            from_datagram: false,
        },
    )
    .await;
}

fn received(session: &Session) -> u64 {
    session
        .bindings
        .ingest()
        .unwrap()
        .snapshots()
        .find(|t| t.name == "video")
        .map_or(0, |track| track.objects_total)
}

#[tokio::test]
async fn first_media_snapshot_uses_the_committed_codec_and_forgets_withdrawn_tracks() {
    let now = Instant::now();
    let mut session = published(now).await;
    video(&mut session, now, 1, 0).await;
    let snapshot = |session: &Session| {
        session
            .bindings
            .ingest()
            .unwrap()
            .snapshots()
            .find(|track| track.alias == ALIAS.0)
            .unwrap()
    };
    assert_eq!(snapshot(&session).codec.as_deref(), Some("vp8"));

    // The direct PUBLISH is still active. Only its catalog entry disappears.
    push_inbound_object(
        &mut session,
        now,
        RequestId(0),
        "a",
        "catalog",
        TrackAlias(1),
        1,
        0,
        vec![],
        Bytes::from_static(br#"{"version":"draft-02","tracks":[]}"#),
    )
    .await;
    let withdrawn = snapshot(&session);
    assert_eq!(withdrawn.codec, None);
    assert_eq!(withdrawn.objects_total, 1);
    assert!(!session.engine.is_closed());
    session.bindings.close().await;
}

#[tokio::test]
async fn live_prefix_releases_independent_streams_across_a_bitrate_only_catalog() {
    let now = Instant::now();
    let mut session = published(now).await;
    let key = session.bindings.ingest().unwrap().publication.key().clone();
    let mut subscriber = session
        .center
        .subscribe(CenterSubscribe::current(
            PlayProtocol::MoQ,
            key.stream_id.clone(),
            stream_types::PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    video(&mut session, now, 3, 1).await;
    assert_eq!(received(&session), 0);
    assert_eq!(
        session.bindings.next_ingest_expiry(),
        Some(now + DEFAULT_PENDING_TRACK_EXPIRY)
    );
    catalog(&mut session, now, 1, "object", 700000).await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 1);
    video(&mut session, now, 3, 0).await;
    assert_eq!(received(&session), 2);
    assert_eq!(session.bindings.next_ingest_expiry(), None);
    session.bindings.close().await;
    let mut times = Vec::new();
    while let Some(frame) = subscriber.recv().await.unwrap() {
        if frame.is_video_key_frame() {
            times.push(frame.get_presentation_timestamp_ns());
        }
    }
    assert_eq!(times, [0, 33_000_000]);
}

#[tokio::test]
async fn expired_reset_or_rebound_gaps_never_replay_into_a_later_prefix() {
    let now = Instant::now();
    let mut session = published(now).await;
    video(&mut session, now, 1, 1).await;
    let later = now + DEFAULT_PENDING_TRACK_EXPIRY;
    assert_eq!(
        session
            .bindings
            .expire_pending_ingest(&mut session.engine, later),
        1
    );
    assert_eq!(session.bindings.next_ingest_expiry(), None);
    video(&mut session, later, 1, 0).await;
    assert_eq!(received(&session), 1);

    video(&mut session, later, 2, 1).await;
    inbound(
        &mut session,
        later,
        MoqtSessionEvent::InboundDataReset {
            subgroup: Some((track("a", "video"), ALIAS, GroupId(2), VIDEO)),
            code: StreamResetErrorCode::Cancelled,
        },
    )
    .await;
    assert_eq!(session.bindings.next_ingest_expiry(), None);
    video(&mut session, later, 2, 0).await;
    assert_eq!(received(&session), 2);

    video(&mut session, later, 3, 1).await;
    catalog(&mut session, later, 1, "group", 600000).await;
    assert_eq!(session.bindings.next_ingest_expiry(), None);
    video(&mut session, later, 3, 0).await;
    assert_eq!(received(&session), 3);
    session.bindings.close().await;
}

#[tokio::test]
async fn an_early_stream_waits_for_its_prefix_or_the_authoritative_group_mapping() {
    let now = Instant::now();
    for (mapping, prefix_first) in [("object", true), ("object", false), ("group", false)] {
        let mut session = announced(now).await;
        video(&mut session, now, 4, u64::from(!prefix_first)).await;
        assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 1);
        catalog(&mut session, now, 0, mapping, 600000).await;
        if mapping == "object" {
            assert_eq!(received(&session), u64::from(prefix_first));
            video(&mut session, now, 4, u64::from(prefix_first)).await;
            assert_eq!(received(&session), 2);
        } else {
            assert_eq!(received(&session), 1);
        }
        assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 0);
        assert_eq!(session.bindings.next_ingest_expiry(), None);
        session.bindings.close().await;
    }
}
