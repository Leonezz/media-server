//! Observe actual registry and source commits with the observability hub disabled.
use std::sync::Arc;

use media_event_dispatch::Dispatch;
use media_events::{
    Consumer, EventKind, MediaEvent, PublicationEnd, PublicationPhase, Publisher, StateRevision,
    SubscriptionEnd,
};
use tokio::sync::{mpsc, oneshot};

use super::*;

type Inbox = mpsc::Receiver<Arc<MediaEvent>>;

async fn observe(test: impl AsyncFnOnce(StreamCenterHandle, &mut Inbox)) {
    let (events, mut inbox) = mpsc::channel(32);
    let mut dispatch = Dispatch::new();
    let loss = dispatch.register(
        [
            EventKind::Publication,
            EventKind::Tracks,
            EventKind::Subscription,
        ],
        events,
    );
    let mut registry = StreamCenter::new().with_media_events(dispatch.into_reporter());
    let handle = registry.handle();
    let (stop, signal) = oneshot::channel();
    let (finished, ()) = tokio::join!(registry.run_until(async { signal.await.unwrap() }), async {
        test(handle, &mut inbox).await;
        stop.send(()).unwrap();
    });
    finished.unwrap();
    assert_eq!(loss.pending(), 0);
    assert!(inbox.is_empty(), "unexpected duplicate or late event");
}

fn stream() -> StreamIdentifier {
    StreamIdentifier::new("live".into(), "events".into()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn commits_are_scoped_to_one_generation_and_omit_custom_text() {
    observe(async |center, inbox| {
        let reader = center.reader();
        let empty = reader.publications().await.unwrap();
        assert_eq!(empty.revision, StateRevision(0));
        assert!(empty.value.is_empty());
        let mut request = PublishRequest::new(PublishProtocol::Custom("private".into()), stream());
        request.endpoint = EndpointInfo::new(Some("private-session".into()), None);
        request.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
        request.track_ids.complete = true;
        let publisher = center.publish(request).await.unwrap();
        let key = publisher.key().clone();
        let published = inbox.try_recv().unwrap();
        let MediaEvent::Published { key: actual, publisher: Publisher::Other, tracks, catalog_revision: StateRevision(1), .. } = &*published else {
            panic!("missing committed publication");
        };
        assert_eq!(actual, &key);
        assert_eq!(tracks.video.codec(), Some(VideoCodecCommon::VP8));
        assert_eq!(tracks.audio, TrackState::Absent);
        assert_eq!(tracks.video_key, None);
        let current = reader.publication(&key).await.unwrap();
        assert_eq!(current.revision, StateRevision(1));
        assert_eq!(current.value.phase, PublicationPhase::Active);
        assert_eq!(current.value.publisher, Publisher::Other);
        assert_eq!(&current.value.source.value.tracks, tracks);
        assert_eq!(current.value.source.revision, StateRevision(0));
        assert!(!format!("{published:?}{current:?}").contains("private"));

        assert!(center.publish(PublishRequest::new(PublishProtocol::RTMP, stream())).await.is_err());
        let mut invalid = PublishRequest::new(PublishProtocol::WebRTC, StreamIdentifier::new("live".into(), "bad".into()).unwrap());
        invalid.track_ids.simulcast_rids.push("../invalid rid".into());
        assert!(center.publish(invalid).await.is_err());
        assert!(inbox.is_empty());

        let first = center.subscribe(SubscribeRequest::current(PlayProtocol::CmafPackager, stream(), Default::default())).await.unwrap();
        let last = center.subscribe(SubscribeRequest::current(PlayProtocol::Custom("private".into()), stream(), Default::default())).await.unwrap();
        for (sub, consumer, count) in [(&first, Consumer::CmafPackager, 1), (&last, Consumer::Other, 2)] {
            assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Subscribed {
                state_revision: StateRevision(count as u64), key: key.clone(), id: sub.id(), consumer, count,
            });
        }
        let subs = reader.subscriptions(&key).await.unwrap();
        let view = reader.publication(&key).await.unwrap();
        assert_eq!(view.revision, StateRevision(1));
        assert_eq!(view.value.source.revision, StateRevision(2));
        assert_eq!(view.value.source.revision, subs.revision);
        assert_eq!(view.value.source.value.subscriptions, subs.value.len());
        assert!(subs.value.iter().any(|s| s.id == last.id() && s.consumer == Consumer::Other));
        assert!(subs.value.iter().any(|s| s.id == first.id() && s.consumer == Consumer::CmafPackager));
        assert!(!format!("{subs:?}{view:?}").contains("private"));
        let id = first.id();
        first.close().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unsubscribed {
            state_revision: StateRevision(3), key: key.clone(), id, reason: SubscriptionEnd::Released, count: 1,
        });
        publisher.close().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Closing { catalog_revision: StateRevision(2), key: key.clone() });
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unpublished {
            catalog_revision: StateRevision(3), key: key.clone(), reason: PublicationEnd::Unpublished,
        });

        let replacement = center.publish(PublishRequest::new(PublishProtocol::RTMP, stream())).await.unwrap();
        assert_ne!(replacement.key(), &key);
        assert!(matches!(&*inbox.try_recv().unwrap(), MediaEvent::Published { key, publisher: Publisher::Rtmp, .. } if key == replacement.key()));
        assert!(matches!(reader.publication(&key).await, Err(stream_center::errors::StreamCenterError::PublicationChanged)));
        assert!(matches!(reader.subscriptions(&key).await, Err(stream_center::errors::StreamCenterError::PublicationChanged)));
        let fresh = reader.publication(replacement.key()).await.unwrap();
        assert_eq!(fresh.revision, StateRevision(4));
        assert_eq!(fresh.value.source.revision, StateRevision(0));
        assert_eq!(fresh.value.source.value.subscriptions, 0);
        drop(last);
        assert_eq!(center.describe(&stream()).await.unwrap().subscriber_count, 0);
        let next = replacement.key().clone();
        let released = replacement.lifetime();
        drop(replacement);
        released.released().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unpublished {
            catalog_revision: StateRevision(5), key: next, reason: PublicationEnd::SourceEnded,
        });
    }).await;
}

#[tokio::test(start_paused = true)]
async fn timeline_reports_changes_while_unready_and_skips_repeated_frames() {
    observe(async |center, inbox| {
        let publisher = center
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream()))
            .await
            .unwrap();
        let key = publisher.key().clone();
        let observer = publisher.observe_tracks();
        assert!(matches!(
            &*inbox.try_recv().unwrap(),
            MediaEvent::Published { .. }
        ));
        for width in [320, 320, 640] {
            publisher.send(config(width)).await.unwrap();
        }
        publisher.send(video(1, 640, true)).await.unwrap();
        observer
            .wait_for(|s| s.video_key == Some(TrackRevision(2)))
            .await
            .unwrap();
        for ms in 2..=8 {
            publisher.send(video(ms, 640, false)).await.unwrap();
        }
        publisher.send(config(960)).await.unwrap();
        observer.wait_for(|s| s.video_key.is_none()).await.unwrap();
        let view = center.reader().publication(&key).await.unwrap();
        assert_eq!(view.revision, StateRevision(1));
        assert_eq!(view.value.source.revision, StateRevision(4));
        assert_eq!(
            view.value.source.value.tracks.video.revision(),
            Some(TrackRevision(3))
        );
        assert_eq!(view.value.source.value.tracks.video_key, None);
        for (index, (revision, ready)) in
            [(1, None), (2, None), (2, Some(TrackRevision(2))), (3, None)]
                .into_iter()
                .enumerate()
        {
            let event = inbox.try_recv().unwrap();
            let MediaEvent::TracksChanged {
                key: actual,
                tracks,
                layers,
                state_revision,
            } = &*event
            else {
                panic!("expected track facts");
            };
            assert_eq!(actual, &key);
            assert_eq!(state_revision.0, index as u64 + 1);
            assert!(layers.is_empty());
            assert_eq!(tracks.video.revision(), Some(TrackRevision(revision)));
            assert_eq!(tracks.video_key, ready);
        }
        publisher.close().await.unwrap();
        assert!(matches!(
            &*inbox.try_recv().unwrap(),
            MediaEvent::Closing { .. }
        ));
        assert!(matches!(
            &*inbox.try_recv().unwrap(),
            MediaEvent::Unpublished { .. }
        ));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn non_primary_rid_changes_survive_but_rejected_frames_do_not() {
    observe(async |center, inbox| {
        let publisher = center.publish(simulcast()).await.unwrap();
        // This changes the fallback cache, not the exposed primary or RID map.
        publisher.send(config(480)).await.unwrap();
        for (rid, width) in [
            ("high", 960),
            ("low", 320),
            ("invalid rid", 320),
            ("low", 640),
            ("low", 640),
        ] {
            publisher
                .send(config(width).with_video_layer(Some(rid.into())))
                .await
                .unwrap();
        }
        publisher.close().await.unwrap();
        let mut changes = Vec::new();
        while let Ok(event) = inbox.try_recv() {
            if let MediaEvent::TracksChanged { layers, .. } = &*event {
                assert_eq!(layers.len(), 2);
                changes.push((layers["high"].revision(), layers["low"].revision()));
            }
        }
        assert_eq!(
            changes,
            [
                (Some(TrackRevision(1)), None),
                (Some(TrackRevision(1)), Some(TrackRevision(1))),
                (Some(TrackRevision(1)), Some(TrackRevision(2))),
            ]
        );
    })
    .await;
}

fn simulcast() -> PublishRequest {
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, stream());
    request.track_ids.simulcast_rids = vec!["high".into(), "low".into()];
    request
}

async fn next_tracks(inbox: &mut Inbox) -> media_events::PrimaryTracks {
    let event = timeout(Duration::from_secs(3), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let MediaEvent::TracksChanged { tracks, layers, .. } = &*event else {
        panic!("expected track facts, got {event:?}");
    };
    let rid = tracks.primary_rid.as_ref().unwrap().as_str();
    assert_eq!(tracks.video, layers[rid]);
    tracks.clone()
}

async fn end_simulcast(publisher: stream_center::events::Publication, inbox: &mut Inbox) {
    publisher.close().await.unwrap();
    assert!(matches!(
        &*inbox.try_recv().unwrap(),
        MediaEvent::Closing { .. }
    ));
    assert!(matches!(
        &*inbox.try_recv().unwrap(),
        MediaEvent::Unpublished { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn automatic_primary_uses_the_selected_rids_own_revision() {
    observe(async |center, inbox| {
        let publisher = center.publish(simulcast()).await.unwrap();
        let observer = publisher.observe_tracks();
        assert!(matches!(
            &*inbox.try_recv().unwrap(),
            MediaEvent::Published { .. }
        ));
        for (rid, width) in [("high", 960), ("low", 320), ("low", 640)] {
            publisher
                .send(config(width).with_video_layer(Some(rid.into())))
                .await
                .unwrap();
            assert_eq!(next_tracks(inbox).await.video_key, None);
        }
        publisher
            .send(video(10, 640, true).with_video_layer(Some("low".into())))
            .await
            .unwrap();
        let tracks = next_tracks(inbox).await;
        let description = center.describe(&stream()).await.unwrap();
        assert_eq!(description.selected_layer.as_deref(), Some("low"));
        assert_eq!(
            tracks.primary_rid.as_ref().map(LayerId::as_str),
            Some("low")
        );
        assert_eq!(observer.current().unwrap().primary_rid, tracks.primary_rid);
        assert_eq!(
            description.snapshot.video.revision(),
            Some(TrackRevision(2))
        );
        assert_eq!(tracks.video, description.snapshot.video);
        assert_eq!(tracks.video_key, Some(TrackRevision(2)));
        assert_eq!(observer.current().unwrap().video_key, tracks.video_key);
        end_simulcast(publisher, inbox).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn automatic_primary_never_inherits_the_previous_rids_keyframe() {
    observe(async |center, inbox| {
        let publisher = center.publish(simulcast()).await.unwrap();
        let observer = publisher.observe_tracks();
        assert!(matches!(
            &*inbox.try_recv().unwrap(),
            MediaEvent::Published { .. }
        ));
        for (rid, frame, ready) in [
            ("high", config(960), None),
            ("high", video(10, 960, true), Some(TrackRevision(1))),
            ("low", config(320), Some(TrackRevision(1))),
            ("high", config(160), None),
            ("low", video(30, 320, true), Some(TrackRevision(1))),
        ] {
            publisher
                .send(frame.with_video_layer(Some(rid.into())))
                .await
                .unwrap();
            let tracks = next_tracks(inbox).await;
            let description = center.describe(&stream()).await.unwrap();
            assert_eq!(
                tracks.primary_rid.as_ref().map(LayerId::as_str),
                description.selected_layer.as_deref()
            );
            assert_eq!(tracks.video, description.snapshot.video);
            assert_eq!(
                tracks.video_key, ready,
                "selected {:?}",
                description.selected_layer
            );
            assert_eq!(observer.current().unwrap().video_key, ready);
        }
        end_simulcast(publisher, inbox).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn automatic_primary_reports_idle_expiry_and_equal_revision_switches() {
    observe(async |center, inbox| {
        let publisher = center.publish(simulcast()).await.unwrap();
        let observer = publisher.observe_tracks();
        let published = inbox.try_recv().unwrap();
        let MediaEvent::Published { tracks, .. } = &*published else {
            panic!("missing publication")
        };
        assert_eq!(
            tracks.primary_rid.as_ref().map(LayerId::as_str),
            Some("high")
        );
        for (rid, width) in [("high", 960), ("low", 320)] {
            publisher
                .send(config(width).with_video_layer(Some(rid.into())))
                .await
                .unwrap();
            next_tracks(inbox).await;
        }
        for (input, expected, ready) in [
            (Some(("low", video(10, 320, true))), "low", true),
            // With no input, the last active layer stalls. The higher ranked
            // configuration has never received a usable keyframe.
            (None, "high", false),
            (Some(("low", video(20, 320, false))), "low", true),
            // Same codec, same revision and both ready. Only the RID changes.
            (Some(("high", video(30, 960, true))), "high", true),
        ] {
            if let Some((rid, frame)) = input {
                publisher
                    .send(frame.with_video_layer(Some(rid.into())))
                    .await
                    .unwrap();
            }
            let tracks = next_tracks(inbox).await;
            assert_eq!(
                tracks.primary_rid.as_ref().map(LayerId::as_str),
                Some(expected)
            );
            assert_eq!(tracks.video_key, ready.then_some(TrackRevision(1)));
            let applied = observer.current().unwrap();
            assert_eq!(applied.primary_rid, tracks.primary_rid);
            assert_eq!(applied.video_key, tracks.video_key);
            assert_eq!(
                center
                    .describe(&stream())
                    .await
                    .unwrap()
                    .selected_layer
                    .as_deref(),
                Some(expected)
            );
        }
        publisher
            .send(video(40, 960, false).with_video_layer(Some("high".into())))
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(4)).await;
        end_simulcast(publisher, inbox).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn drop_and_eviction_each_report_the_actual_post_removal_count() {
    use media_core::delivery::{DeliveryPolicy, QueueLimits};
    observe(async |center, inbox| {
        let publisher = center
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream()))
            .await
            .unwrap();
        let key = publisher.key().clone();
        let slow = center
            .subscribe(
                SubscribeRequest::current(PlayProtocol::RTMP, stream(), Default::default())
                    .with_delivery(DeliveryPolicy::Ordered {
                        limits: QueueLimits::new(10, 1024 * 1024, Duration::from_secs(1)).unwrap(),
                        stall_timeout: Duration::from_secs(5),
                    }),
            )
            .await
            .unwrap();
        let peer = center
            .subscribe(SubscribeRequest::current(
                PlayProtocol::RTSP,
                stream(),
                Default::default(),
            ))
            .await
            .unwrap();
        let peer_id = peer.id();
        let released = peer.lifetime();
        drop(peer);
        released.released().await.unwrap();
        publisher.send(opus(ChannelLayout::Stereo)).await.unwrap();
        timeout(Duration::from_secs(2), slow.lifetime().released())
            .await
            .unwrap()
            .unwrap();
        let slow_id = slow.id();
        drop(slow);
        publisher.close().await.unwrap();
        let mut removed = Vec::new();
        while let Ok(event) = inbox.try_recv() {
            if let MediaEvent::Unsubscribed {
                key: actual,
                id,
                reason,
                count,
                ..
            } = &*event
            {
                assert_eq!(actual, &key);
                removed.push((*id, *reason, *count));
            }
        }
        assert_eq!(
            removed,
            [
                (peer_id, SubscriptionEnd::Released, 1),
                (slow_id, SubscriptionEnd::Overloaded, 0)
            ]
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn full_inbox_recovers_from_owner_views_without_replaying_events() {
    let mut dispatch = Dispatch::new();
    let (tx, mut inbox) = mpsc::channel(1);
    let mut loss = dispatch.register(
        [
            EventKind::Publication,
            EventKind::Tracks,
            EventKind::Subscription,
        ],
        tx,
    );
    let mut center = StreamCenter::new().with_media_events(dispatch.into_reporter());
    let handle = center.handle();
    let reader = handle.reader();
    let (stop, signal) = oneshot::channel();
    let (finished, ()) = tokio::join!(center.run_until(async { signal.await.unwrap() }), async {
        let publication = handle.publish(simulcast()).await.unwrap();
        let key = publication.key().clone();
        let initial = reader.publication(&key).await.unwrap();
        assert_eq!(initial.value.source.value.layers.len(), 2);
        assert_eq!(initial.value.source.revision, StateRevision(0));
        let sub = handle
            .subscribe(SubscribeRequest::current(
                PlayProtocol::RTMP,
                stream(),
                Default::default(),
            ))
            .await
            .unwrap();
        publication
            .send(config(960).with_video_layer(Some("high".into())))
            .await
            .unwrap();
        publication
            .send(video(1, 960, true).with_video_layer(Some("high".into())))
            .await
            .unwrap();
        publication
            .observe_tracks()
            .wait_for(|s| s.video_key.is_some())
            .await
            .unwrap();
        let directory = reader.publications().await.unwrap();
        let entry = &directory.value[0];
        assert_eq!(entry.key, key);
        assert_eq!(entry.source.value.subscriptions, 1);
        assert_eq!(
            entry.source.value.layers["high"].revision(),
            Some(TrackRevision(1))
        );
        assert_eq!(entry.source.value.tracks.video_key, Some(TrackRevision(1)));
        assert_eq!(entry.source.revision.0, loss.take());
        assert_eq!(
            reader.subscriptions(&key).await.unwrap().revision,
            entry.source.revision
        );
        let MediaEvent::Published {
            catalog_revision,
            layers,
            started_at,
            ..
        } = &*inbox.try_recv().unwrap()
        else {
            panic!("only the original announcement should fit");
        };
        assert_eq!(catalog_revision, &directory.revision);
        assert_eq!(started_at, &entry.started_at);
        assert!(Arc::ptr_eq(layers, &initial.value.source.value.layers));
        assert_eq!(layers["high"].revision(), None);
        drop(sub);
        // The source list is a FIFO barrier even for Drop, which has no ack.
        let after = reader.subscriptions(&key).await.unwrap();
        assert!(after.value.is_empty());
        assert_eq!(after.revision.0, entry.source.revision.0 + 1);
        let current = reader.publication(&key).await.unwrap();
        assert_eq!(current.value.source.revision, after.revision);
        assert_eq!(current.value.source.value.subscriptions, 0);
        assert!(Arc::ptr_eq(
            &entry.source.value.layers,
            &current.value.source.value.layers
        ));
        publication.close().await.unwrap();
        assert_eq!(loss.take(), 2);
        let empty = reader.publications().await.unwrap();
        assert!(empty.value.is_empty());
        assert_eq!(empty.revision, StateRevision(3));
        stop.send(()).unwrap();
    });
    finished.unwrap();
}
