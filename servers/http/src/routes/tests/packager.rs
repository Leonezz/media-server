//! Identity, lifecycle and HTTP attribution of a shared HLS/DASH window.
use std::{future::poll_fn, pin::Pin, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode},
};
use http_body::Body as _;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use mp4_adapter::live::Fmp4StreamDemuxEngine;
use observability::{EventQuery, EventRecord, NodeLifecycle, ObservabilityHub};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, RequestMeta, authorize,
};
use stream_center::{
    events::{Publication, PublishRequest},
    stream_center::StreamCenter,
    stream_source::PublishProtocol,
};
use stream_types::{PlaybackOptions, StreamIdentifier, TrackSelection};

use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerHandle, CmafPackagerManager};

use super::{
    PACKAGER_KIND, ShortGrant, build_cmaf_vp8_aac_wire, cmaf_router, delivery::overview, request,
    spawn_center,
};

async fn send_first_part(publisher: &mut Publication) {
    let mut frames = Vec::new();
    let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
    demux
        .push_bytes(&build_cmaf_vp8_aac_wire(), &mut frames)
        .unwrap();
    demux.finish_eof().unwrap();
    for mut frame in frames {
        if frame.get_decode_timestamp_ns() > 0 {
            frame.set_decode_timestamp_ns(500_000_000);
            frame.set_presentation_timestamp_ns(500_000_000);
        }
        publisher.send(frame).await.unwrap();
    }
}

async fn read_window_response(app: &axum::Router, path: &str) -> Bytes {
    let response = app
        .clone()
        .oneshot(request(Method::GET, path, Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert!(!bytes.is_empty(), "{path}");
    bytes
}

async fn packager_event(hub: &ObservabilityHub, kind: &str, instance: Option<&str>) -> EventRecord {
    let mut events = hub
        .subscribe_events(EventQuery {
            instance_id: instance.map(str::to_owned),
            kind: Some(kind.to_owned()),
            ..Default::default()
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(event) = events.recv().await.unwrap().events.pop() {
                break event;
            }
        }
    })
    .await
    .unwrap()
}

const UNPINNED_MANIFESTS: [&str; 3] = [
    "/hls/v1/live/cold/master.m3u8?tracks=video",
    "/hls/v1/live/cold/index.m3u8?tracks=video",
    "/dash/v1/live/cold/manifest.mpd?tracks=video",
];

#[tokio::test]
async fn full_packager_rejects_cold_and_already_published_misses_before_source_access() {
    use server_utils::playback::{Playback, SourceLease, SourceProvider, SourceReply};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stream_center::errors::{StreamCenterError, StreamCenterResult};

    struct Source(Arc<AtomicUsize>);
    impl SourceProvider for Source {
        fn is_mapped(&self, stream: &StreamIdentifier) -> bool {
            matches!(stream.stream_name(), "cold" | "active")
        }

        fn retain(
            &self,
            key: &stream_types::PublicationKey,
        ) -> StreamCenterResult<Option<SourceLease>> {
            if self.is_mapped(&key.stream_id) {
                self.0.fetch_add(1, Ordering::SeqCst);
                return Ok(Some(SourceLease::new(key.clone(), ())));
            }
            Ok(None)
        }
        fn acquire<'a>(&'a self, _: &'a StreamIdentifier, _: TrackSelection) -> SourceReply<'a> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(StreamCenterError::Busy) })
        }
    }

    let (center, task) = spawn_center();
    let manager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .max_packagers(1)
            .build()
            .unwrap(),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let app = super::playback_router(
        &center,
        manager.clone(),
        AdmissionService::local_development(),
        ObservabilityHub::noop(),
        Playback::new(Source(calls.clone())),
    );
    let sid = StreamIdentifier::new("live".into(), "active".into()).unwrap();
    let mut publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    publisher.ignore_control();
    send_first_part(&mut publisher).await;
    // Start with the same CMAF window through DASH. No HLS media segment
    // has been advertised yet, so EOS makes this slot reclaimable.
    let active = "/dash/v1/live/active/manifest.mpd?tracks=video";
    read_window_response(&app, active).await;
    assert_eq!(calls.swap(0, Ordering::SeqCst), 1);
    // Another track selection on the same generation cannot supersede it.
    for path in UNPINNED_MANIFESTS
        .into_iter()
        .chain(["/hls/v1/live/active/index.m3u8?tracks=audio"])
    {
        let response = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    read_window_response(&app, active).await;
    assert_eq!(manager.active_packager_count(), 1);
    let missing = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/unmapped/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Repeated 503s must not retain a live relay and restart its idle timer.
    let sid = StreamIdentifier::new("live".into(), "cold".into()).unwrap();
    let relay = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    for path in UNPINNED_MANIFESTS {
        let response = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    relay.close().await.unwrap();
    publisher.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let body = read_window_response(&app, active).await;
            let mpd = dash_formats::parser::parse_mpd(std::str::from_utf8(&body).unwrap()).unwrap();
            if mpd.mpd_type == dash_formats::types::MpdType::Static {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // An ended window is reclaimable. Failed admission must leave it intact.
    let response = app
        .clone()
        .oneshot(request(Method::GET, UNPINNED_MANIFESTS[0], Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls.swap(0, Ordering::SeqCst), 1);
    read_window_response(&app, active).await;

    // Sharing the same ended window with an HLS Media Playlist now commits
    // the segment's lifetime (RFC 8216 §6.2.1). A new miss must be rejected
    // before touching the source, and that exact resource must still work.
    let playlist = read_window_response(&app, "/hls/v1/live/active/index.m3u8?tracks=video").await;
    let hls_formats::playlist::HlsPlaylist::Media(media) =
        hls_formats::parser::parse_playlist(std::str::from_utf8(&playlist).unwrap()).unwrap()
    else {
        panic!("expected HLS media playlist");
    };
    assert!(media.end_list);
    let asset = format!("/hls/v1/live/active/{}", media.segments[0].uri);
    let before = read_window_response(&app, &asset).await;
    for path in UNPINNED_MANIFESTS {
        let response = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(manager.active_packager_count(), 1);
    assert_eq!(read_window_response(&app, &asset).await, before);
    manager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test]
async fn unpinned_manifests_reselect_a_retiring_publication_before_starting_a_worker() {
    use server_utils::playback::{Playback, SourceLease, SourceProvider, SourceReply};
    use stream_center::{
        errors::{StreamCenterError, StreamCenterResult},
        stream_center::StreamCenterHandle,
    };
    use stream_types::PublicationKey;
    struct Retiring {
        center: StreamCenterHandle,
        old: std::sync::Mutex<Option<Publication>>,
    }
    impl SourceProvider for Retiring {
        fn retain(&self, key: &PublicationKey) -> StreamCenterResult<Option<SourceLease>> {
            assert_eq!(self.old.lock().unwrap().as_ref().unwrap().key(), key);
            Err(StreamCenterError::PublicationChanged)
        }
        fn acquire<'a>(
            &'a self,
            stream: &'a StreamIdentifier,
            tracks: TrackSelection,
        ) -> SourceReply<'a> {
            assert_eq!(tracks, TrackSelection::VideoOnly);
            Box::pin(async move {
                let old = self.old.lock().unwrap().take().unwrap();
                old.close().await?;
                let mut fresh = self
                    .center
                    .publish(PublishRequest::new(PublishProtocol::RTMP, stream.clone()))
                    .await?;
                fresh.ignore_control();
                send_first_part(&mut fresh).await;
                Ok(Some(SourceLease::new(fresh.key().clone(), fresh)))
            })
        }
    }
    for path in UNPINNED_MANIFESTS {
        let (center, task) = spawn_center();
        let manager = CmafPackagerManager::default();
        let sid = StreamIdentifier::new("live".into(), "cold".into()).unwrap();
        // A is still addressable by instance. B was opened by another
        // protocol and retires without ever creating a CMAF window.
        let mut a = center
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
            .await
            .unwrap();
        a.ignore_control();
        send_first_part(&mut a).await;
        let local = cmaf_router(
            &center,
            manager.clone(),
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        let playlist = UNPINNED_MANIFESTS[1];
        let body = read_window_response(&local, playlist).await;
        let id = std::str::from_utf8(&body)
            .unwrap()
            .split_once("instances/")
            .unwrap()
            .1
            .split('/')
            .next()
            .unwrap();
        let init_path = format!("/hls/v1/live/cold/instances/{id}/init.mp4?tracks=video");
        let a_init = read_window_response(&local, &init_path).await;
        let part_path = format!("/hls/v1/live/cold/instances/{id}/part_0_0.m4s?tracks=video");
        let a_part = read_window_response(&local, &part_path).await;
        a.close().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !std::str::from_utf8(&read_window_response(&local, playlist).await)
                .unwrap()
                .contains("#EXT-X-ENDLIST")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let old = center
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
            .await
            .unwrap();
        let key = old.key().clone();
        let app = super::playback_router(
            &center,
            manager.clone(),
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
            Playback::new(Retiring {
                center: center.clone(),
                old: std::sync::Mutex::new(Some(old)),
            }),
        );
        let current = read_window_response(&app, path).await;
        assert!(
            !std::str::from_utf8(&current).unwrap().contains(id),
            "{path} selected A"
        );
        let desc = center.describe(&sid).await.unwrap();
        assert_ne!(desc.key(), key);
        assert_eq!(desc.subscriber_count, 1);
        assert_eq!(manager.active_packager_count(), 2);
        assert_eq!(read_window_response(&app, &init_path).await, a_init);
        assert_eq!(read_window_response(&app, &part_path).await, a_part);
        manager.shutdown_and_wait().await;
        task.abort();
    }
}

#[tokio::test]
async fn only_live_windows_retain_a_source_and_cached_assets_never_reacquire_it() {
    use server_utils::playback::{Playback, SourceLease, SourceProvider, SourceReply};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    struct Source {
        key: stream_types::PublicationKey,
        owners: Arc<Semaphore>,
        calls: Arc<AtomicUsize>,
    }
    impl SourceProvider for Source {
        fn retain(
            &self,
            key: &stream_types::PublicationKey,
        ) -> stream_center::errors::StreamCenterResult<Option<SourceLease>> {
            assert_eq!(key, &self.key);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let owner = self.owners.clone().try_acquire_owned().unwrap();
            Ok(Some(SourceLease::new(self.key.clone(), owner)))
        }

        fn acquire<'a>(&'a self, _: &'a StreamIdentifier, _: TrackSelection) -> SourceReply<'a> {
            panic!("existing local publication and historical assets must not dial")
        }
    }
    let (center, task) = spawn_center();
    let manager = CmafPackagerManager::default();
    let sid = StreamIdentifier::new("live".into(), "on-demand".into()).unwrap();
    let mut publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
        .await
        .unwrap();
    publisher.ignore_control();
    send_first_part(&mut publisher).await;
    let owners = Arc::new(Semaphore::new(4));
    let calls = Arc::new(AtomicUsize::new(0));
    let app = super::playback_router(
        &center,
        manager.clone(),
        AdmissionService::local_development(),
        ObservabilityHub::noop(),
        Playback::new(Source {
            key: publisher.key().clone(),
            owners: owners.clone(),
            calls: calls.clone(),
        }),
    );
    let master = "/hls/v1/live/on-demand/master.m3u8?tracks=video";
    let mpd = "/dash/v1/live/on-demand/manifest.mpd?tracks=video";
    let playlist = "/hls/v1/live/on-demand/index.m3u8?tracks=video";
    let first = String::from_utf8(read_window_response(&app, playlist).await.to_vec()).unwrap();
    let id = first
        .split_once("instances/")
        .unwrap()
        .1
        .split('/')
        .next()
        .unwrap();
    assert_eq!(owners.available_permits(), 3);
    for path in [master, mpd] {
        let body = String::from_utf8(read_window_response(&app, path).await.to_vec()).unwrap();
        assert!(body.contains(id));
        assert_eq!(owners.available_permits(), 3);
    }
    assert_eq!(manager.active_packager_count(), 1);
    let before = calls.load(Ordering::SeqCst);
    assert_eq!(before, 1, "a manifest refresh re-acquired the live lease");
    publisher.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while owners.available_permits() != 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(manager.active_packager_count(), 1);
    for path in [master, mpd, playlist] {
        read_window_response(&app, path).await;
    }
    for protocol in ["hls", "dash"] {
        let path = format!("/{protocol}/v1/live/on-demand/instances/{id}/init.mp4?tracks=video");
        read_window_response(&app, &path).await;
    }
    let pinned = format!("/hls/v1/live/on-demand/instances/{id}/index.m3u8?tracks=video");
    let data = read_window_response(&app, &pinned).await;
    assert!(
        std::str::from_utf8(&data)
            .unwrap()
            .contains("#EXT-X-ENDLIST")
    );
    manager.shutdown_and_wait().await;
    assert_eq!(calls.load(Ordering::SeqCst), before);
    task.abort();
}

#[tokio::test]
async fn packager_identity_survives_protocol_order_republish_and_disabled_observation() {
    const HLS: &str = "/hls/v1/live/shared/master.m3u8?tracks=video";
    const DASH: &str = "/dash/v1/live/shared/manifest.mpd?tracks=video";
    let hub = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let sid = StreamIdentifier::new("live".into(), "shared".into()).unwrap();
    let mut previous = None;
    for (order, enabled) in [
        ([HLS, DASH], true),
        ([DASH, HLS], true),
        ([HLS, DASH], false),
    ] {
        // Keep the center observable independently so the actual subscription
        // identity can be checked when the HTTP probe is disabled.
        let app = cmaf_router(
            &handle,
            packager.clone(),
            AdmissionService::local_development(),
            if enabled {
                hub.clone()
            } else {
                ObservabilityHub::noop()
            },
        );
        let mut publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
            .await
            .unwrap();
        publisher.ignore_control();
        let publication = publisher.id().to_string();
        send_first_part(&mut publisher).await;
        let mut manifests = Vec::new();
        for path in order {
            manifests
                .push(String::from_utf8(read_window_response(&app, path).await.to_vec()).unwrap());
        }
        let stream = hub
            .get_node(Some("stream"), &sid.to_string(), false)
            .unwrap();
        let subscribers = stream.snapshot["topology"]["subscribers"]
            .as_array()
            .unwrap();
        assert_eq!(subscribers.len(), 1);
        let subscriber = &subscribers[0];
        assert_eq!(subscriber["protocol"], "cmaf_packager");
        let id = subscriber["session_id"].as_str().unwrap();
        assert!(
            manifests
                .iter()
                .all(|m| m.contains(&format!("instances/{id}/")))
        );
        assert_ne!(previous.as_deref(), Some(id));
        previous = Some(id.to_owned());
        let node = hub.get_node(Some(PACKAGER_KIND), id, false);
        if !enabled {
            assert!(node.is_none());
            publisher.close().await.unwrap();
            continue;
        }
        let node = node.unwrap();
        assert_eq!(node.meta.labels["protocol"], "cmaf_packager");
        assert_eq!(node.meta.labels["role"], "package");
        assert_eq!(node.snapshot["instance_id"], id);
        assert_eq!(node.snapshot["publication_id"], publication);
        assert_eq!(node.snapshot["subscribe_id"], subscriber["subscribe_id"]);
        assert_eq!(node.snapshot["tracks"], "video");
        assert_eq!(node.snapshot["has_video"], true);
        assert_eq!(node.snapshot["has_audio"], false);
        assert_eq!(node.snapshot["init_ready"], true);
        assert_eq!(node.snapshot["current_msn"], 0);
        assert_eq!(node.snapshot["latest_part"]["msn"], 0);
        assert_eq!(node.snapshot["ended"], false);
        // MPD and master summarize several windows. Only responses bound to
        // this exact window contribute to its per-protocol delivery totals.
        let mut init_len = 0;
        for protocol in ["hls", "dash"] {
            assert_eq!(node.snapshot["delivery"][protocol]["requests"], 0);
            let path = format!("/{protocol}/v1/live/shared/instances/{id}/init.mp4?tracks=video");
            init_len = read_window_response(&app, &path).await.len();
            let report = hub.get_instance(&node.meta.instance_id).unwrap();
            let delivery = &report.snapshot["delivery"][protocol];
            assert_eq!(delivery["requests"], 1);
            assert_eq!(delivery["completed"], 1);
            assert_eq!(delivery["body_bytes"], init_len);
            let missing = path.replace("init.mp4", "seg_999.m4s");
            let r = app
                .clone()
                .oneshot(request(Method::GET, &missing, Body::empty()))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND);
            let report = hub.get_instance(&node.meta.instance_id).unwrap();
            let delivery = &report.snapshot["delivery"][protocol];
            assert_eq!(delivery["requests"], 2);
            assert_eq!(delivery["request_errors"], 1);
            assert_eq!(delivery["completed"], 1);
            assert_eq!(delivery["body_bytes"], init_len);
        }
        publisher.close().await.unwrap();
        packager_event(&hub, "cmaf_packager.ended", Some(&node.meta.instance_id)).await;
        let ended = hub.get_instance(&node.meta.instance_id).unwrap();
        assert_eq!(ended.snapshot["ended"], true);
        assert_eq!(ended.snapshot["first_msn"], 0);
        assert_eq!(ended.snapshot["latest_msn"], 0);
        assert_eq!(ended.snapshot["current_msn"], 1);
        assert_eq!(ended.snapshot["segments_produced"], 1);
        assert_eq!(ended.snapshot["closed"], false);
        // A completed segment contains the same media as its parts.
        let parts = ended.snapshot["parts_produced"].as_u64().unwrap();
        let mut produced = init_len;
        for part in 0..parts {
            let path = format!("/hls/v1/live/shared/instances/{id}/part_0_{part}.m4s?tracks=video");
            produced += read_window_response(&app, &path).await.len();
        }
        assert_eq!(ended.snapshot["bytes_produced"], produced);
        let events = hub
            .read_events(&EventQuery {
                instance_id: Some(node.meta.instance_id.clone()),
                ..Default::default()
            })
            .events;
        for suffix in [
            "connected",
            "init_ready",
            "media_ready",
            "segment_produced",
            "ended",
        ] {
            let event = events
                .iter()
                .find(|e| e.kind == format!("cmaf_packager.{suffix}"))
                .unwrap();
            assert_eq!(event.node.as_deref(), Some(id));
            assert_eq!(event.fields["publication_id"], publication);
            assert_eq!(event.fields["subscribe_id"], subscriber["subscribe_id"]);
        }
    }
    packager.shutdown_and_wait().await;
    let archived = hub.list_nodes(Some(PACKAGER_KIND), true);
    assert_eq!(archived.len(), 2);
    assert_ne!(
        archived[0].snapshot["publication_id"],
        archived[1].snapshot["publication_id"]
    );
    assert!(archived.iter().all(|n| n.snapshot["ended"] == true
        && n.snapshot["closed"] == true
        && n.snapshot["failed"] == false));
    center_task.abort();
}

#[tokio::test(start_paused = true)]
async fn packager_init_failure_is_attributed_before_tracks_are_known() {
    let (handle, center_task) = spawn_center();
    let hub = ObservabilityHub::with_defaults();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::from_millis(100))
            .build()
            .unwrap(),
    );
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::local_development(),
        hub.clone(),
    );
    let sid = StreamIdentifier::new("live".into(), "silent".into()).unwrap();
    let mut publisher = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    publisher.ignore_control();
    let wait = || {
        app.clone().oneshot(request(
            Method::GET,
            "/hls/v1/live/silent/index.m3u8?_HLS_msn=0",
            Body::empty(),
        ))
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(20), wait())
            .await
            .is_err()
    );
    assert_eq!(hub.list_nodes(Some(PACKAGER_KIND), false).len(), 1);
    // A blocking reload outlives the worker's startup deadline. Its 503
    // must be recorded even when the worker finishes before the waiter runs.
    let (response, manifest) = tokio::join!(
        wait(),
        app.clone().oneshot(request(
            Method::GET,
            "/dash/v1/live/silent/manifest.mpd",
            Body::empty()
        ))
    );
    assert_eq!(response.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(manifest.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    let failed = packager_event(&hub, "cmaf_packager.failed", None).await;
    let nodes = hub.list_nodes(Some(PACKAGER_KIND), true);
    assert_eq!(nodes.len(), 1);
    let snap = &nodes[0].snapshot;
    assert_eq!(snap["publication_id"], publisher.id().to_string());
    assert!(snap["subscribe_id"].is_string());
    assert!(snap["has_video"].is_null() && snap["has_audio"].is_null());
    assert_eq!(snap["failed"], true);
    assert_eq!(snap["closed"], true);
    assert_eq!(snap["failure_reason"], "init_timeout");
    assert!(matches!(nodes[0].lifecycle, NodeLifecycle::Closed { .. }));
    let listener = overview(&app).await;
    assert_eq!(snap["delivery"]["dash"]["requests"], 0);
    assert_eq!(listener["http_delivery"]["dash"]["request_errors"], 1);
    for stats in [&snap["delivery"]["hls"], &listener["http_delivery"]["hls"]] {
        assert_eq!(stats["requests"], 2);
        assert_eq!(stats["cancelled_before_headers"], 1);
        assert_eq!(stats["request_errors"], 1);
        assert_eq!(stats["active_bodies"], 0);
        assert_eq!(stats["dropped"], 0);
    }
    assert_eq!(
        failed.instance_id.as_ref(),
        Some(&nodes[0].meta.instance_id)
    );
    assert_eq!(failed.fields["reason"], "init_timeout");
    assert_eq!(failed.fields["publication_id"], snap["publication_id"]);
    assert_eq!(failed.fields["subscribe_id"], snap["subscribe_id"]);
    publisher.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test(start_paused = true)]
async fn shutdown_of_bound_playlist_wait_counts_one_real_503_in_both_scopes() {
    let live = LiveWindow::new(true).await;
    let stop = CancellationToken::new();
    let id = live.handle.instance_id();
    let path = format!("/hls/v1/live/first/instances/{id}/index.m3u8?tracks=video&_HLS_msn=1");
    let mut req = request(Method::GET, &path, Body::empty());
    req.extensions_mut().insert(stop.clone());
    let waiting = live.app.clone().oneshot(req);
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut waiting)
            .await
            .is_err()
    );
    let before = live.hub.get_node(Some(PACKAGER_KIND), id, false).unwrap();
    assert_eq!(before.snapshot["delivery"]["hls"]["requests"], 1);
    stop.cancel();
    assert_eq!(
        waiting.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    live.packager.shutdown_and_wait().await;
    let closed = live.hub.get_instance(&before.meta.instance_id).unwrap();
    assert!(matches!(closed.lifecycle, NodeLifecycle::Closed { .. }));
    let listener = overview(&live.app).await;
    for stats in [
        &closed.snapshot["delivery"]["hls"],
        &listener["http_delivery"]["hls"],
    ] {
        assert_eq!(stats["requests"], 1);
        assert_eq!(stats["cancelled_before_headers"], 0);
        assert_eq!(stats["request_errors"], 1);
        assert_eq!(stats["active_bodies"], 0);
    }
    live.stop().await;
}

struct LiveWindow {
    app: Router,
    hub: ObservabilityHub,
    packager: CmafPackagerManager,
    handle: Arc<CmafPackagerHandle>,
    publisher: Publication,
    center: tokio::task::JoinHandle<()>,
}

impl LiveWindow {
    async fn new(enabled: bool) -> Self {
        let (center_handle, center) = spawn_center();
        let hub = if enabled {
            ObservabilityHub::with_defaults()
        } else {
            ObservabilityHub::noop()
        };
        let packager = CmafPackagerManager::default();
        let app = cmaf_router(
            &center_handle,
            packager.clone(),
            AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant)),
            hub.clone(),
        );
        let stream = StreamIdentifier::new("live".into(), "first".into()).unwrap();
        let mut publisher = center_handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream.clone()))
            .await
            .unwrap();
        publisher.ignore_control();
        send_first_part(&mut publisher).await;
        let auth = authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Dash,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream,
                options: PlaybackOptions::new(
                    TrackSelection::VideoOnly,
                    Default::default(),
                    Default::default(),
                )
                .unwrap(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let handle = packager
            .get_or_start(&auth, &center_handle, &hub)
            .await
            .unwrap();
        handle.wait_ready(auth.grant()).await.unwrap();
        Self {
            app,
            hub,
            packager,
            handle,
            publisher,
            center,
        }
    }

    async fn open(&self, protocol: &str, asset: &str, stop: &CancellationToken) -> Body {
        let path = format!(
            "/{protocol}/v1/live/first/instances/{}/{asset}?tracks=video",
            self.handle.instance_id()
        );
        let mut req = request(Method::GET, &path, Body::empty());
        req.extensions_mut().insert(stop.clone());
        let response = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body()
    }

    async fn stop(self) {
        self.packager.shutdown_and_wait().await;
        self.publisher.close().await.unwrap();
        self.center.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn window_archives_after_its_last_body_even_with_a_raw_handle() {
    let live = LiveWindow::new(true).await;
    let stop = CancellationToken::new();
    let reading = live.open("hls", "init.mp4", &stop).await;
    let discarded = live.open("dash", "init.mp4", &stop).await;
    let id = live.handle.instance_id();
    live.packager.shutdown_and_wait().await;
    assert_eq!(live.packager.active_packager_count(), 0);
    drop(discarded);
    let pending = live.hub.get_node(Some(PACKAGER_KIND), id, true).unwrap();
    assert_eq!(pending.snapshot["closed"], true);
    assert_eq!(pending.lifecycle, NodeLifecycle::Active);
    assert_eq!(pending.snapshot["delivery"]["hls"]["active_bodies"], 1);
    let terminal = EventQuery {
        instance_id: Some(pending.meta.instance_id.clone()),
        kind: Some("cmaf_packager.disconnected".into()),
        ..Default::default()
    };
    assert!(live.hub.read_events(&terminal).events.is_empty());
    let bytes = to_bytes(reading, 65536).await.unwrap();
    assert!(!bytes.is_empty());
    let archived = live.hub.get_instance(&pending.meta.instance_id).unwrap();
    assert!(matches!(archived.lifecycle, NodeLifecycle::Closed { .. }));
    assert_eq!(live.hub.read_events(&terminal).events.len(), 1);
    let delivery = &archived.snapshot["delivery"];
    assert_eq!(delivery["hls"]["completed"], 1);
    assert_eq!(delivery["hls"]["body_bytes"], bytes.len());
    assert_eq!(delivery["dash"]["dropped"], 1);
    for protocol in ["hls", "dash"] {
        assert_eq!(delivery[protocol]["requests"], 1);
        assert_eq!(delivery[protocol]["active_bodies"], 0);
    }
    live.stop().await;
}

#[tokio::test(start_paused = true)]
async fn dash_cte_drop_after_expiry_preserves_grant_and_shutdown_deadlines() {
    let live = LiveWindow::new(true).await;
    for shutdown in [false, true] {
        let stop = CancellationToken::new();
        let body = live.open("dash", "seg_0.m4s", &stop).await;
        if shutdown {
            stop.cancel();
        } else {
            tokio::time::advance(Duration::from_millis(40)).await;
        }
        drop(body);
    }
    let node = live
        .hub
        .get_node(Some(PACKAGER_KIND), live.handle.instance_id(), false)
        .unwrap();
    let listener = overview(&live.app).await;
    for stats in [
        &node.snapshot["delivery"]["dash"],
        &listener["http_delivery"]["dash"],
    ] {
        assert_eq!(stats["grant_expired"], 1);
        assert_eq!(stats["shutdown"], 1);
        assert_eq!(stats["dropped"], 0);
        assert_eq!(stats["active_bodies"], 0);
    }
    live.stop().await;
}

#[tokio::test(start_paused = true)]
async fn dash_cte_shutdown_after_first_chunk_never_signals_clean_eof() {
    for enabled in [false, true] {
        let live = LiveWindow::new(enabled).await;
        let stop = CancellationToken::new();
        let mut body = live.open("dash", "seg_0.m4s", &stop).await;
        let first = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap();
        let bytes = first.data_ref().unwrap().len();
        assert!(bytes > 0);
        stop.cancel();
        assert!(matches!(
            poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await,
            Some(Err(_))
        ));
        assert!(
            poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                .await
                .is_none()
        );
        drop(body);
        if enabled {
            let node = live
                .hub
                .get_node(Some(PACKAGER_KIND), live.handle.instance_id(), false)
                .unwrap();
            let listener = overview(&live.app).await;
            for stats in [
                &node.snapshot["delivery"]["dash"],
                &listener["http_delivery"]["dash"],
            ] {
                assert_eq!(stats["shutdown"], 1);
                assert_eq!(stats["failed"], 0);
                assert_eq!(stats["completed"], 0);
                assert_eq!(stats["body_bytes"], bytes);
                assert_eq!(stats["active_bodies"], 0);
            }
        }
        live.stop().await;
    }
}
