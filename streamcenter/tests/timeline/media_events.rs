//! Observe actual registry and source commits with the observability hub disabled.
use std::sync::Arc;

use media_event_dispatch::Dispatch;
use media_events::{Consumer, EventKind, MediaEvent, PublicationEnd, Publisher, SubscriptionEnd};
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
        let mut request = PublishRequest::new(PublishProtocol::Custom("private".into()), stream());
        request.endpoint = EndpointInfo::new(Some("private-session".into()), None);
        request.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
        request.track_ids.complete = true;
        let publisher = center.publish(request).await.unwrap();
        let key = publisher.key().clone();
        let published = inbox.try_recv().unwrap();
        let MediaEvent::Published { key: actual, publisher: Publisher::Other, tracks } = &*published else {
            panic!("missing committed publication");
        };
        assert_eq!(actual, &key);
        assert_eq!(tracks.video.codec(), Some(VideoCodecCommon::VP8));
        assert_eq!(tracks.audio, TrackState::Absent);
        assert_eq!(tracks.video_key, None);
        assert!(!format!("{published:?}").contains("private"));

        assert!(center.publish(PublishRequest::new(PublishProtocol::RTMP, stream())).await.is_err());
        let mut invalid = PublishRequest::new(PublishProtocol::WebRTC, StreamIdentifier::new("live".into(), "bad".into()).unwrap());
        invalid.track_ids.simulcast_rids.push("../invalid rid".into());
        assert!(center.publish(invalid).await.is_err());
        assert!(inbox.is_empty());

        let first = center.subscribe(SubscribeRequest::current(PlayProtocol::CmafPackager, stream(), Default::default())).await.unwrap();
        let last = center.subscribe(SubscribeRequest::current(PlayProtocol::Custom("private".into()), stream(), Default::default())).await.unwrap();
        for (sub, consumer, count) in [(&first, Consumer::CmafPackager, 1), (&last, Consumer::Other, 2)] {
            assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Subscribed {
                key: key.clone(), id: sub.id(), consumer, count,
            });
        }
        let id = first.id();
        first.close().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unsubscribed {
            key: key.clone(), id, reason: SubscriptionEnd::Released, count: 1,
        });
        publisher.close().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Closing { key: key.clone() });
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unpublished {
            key: key.clone(), reason: PublicationEnd::Unpublished,
        });

        let replacement = center.publish(PublishRequest::new(PublishProtocol::RTMP, stream())).await.unwrap();
        assert_ne!(replacement.key(), &key);
        assert!(matches!(&*inbox.try_recv().unwrap(), MediaEvent::Published { key, publisher: Publisher::Rtmp, .. } if key == replacement.key()));
        drop(last);
        assert_eq!(center.describe(&stream()).await.unwrap().subscriber_count, 0);
        let next = replacement.key().clone();
        let released = replacement.lifetime();
        drop(replacement);
        released.released().await.unwrap();
        assert_eq!(*inbox.try_recv().unwrap(), MediaEvent::Unpublished {
            key: next, reason: PublicationEnd::SourceEnded,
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
        for (revision, ready) in [(1, None), (2, None), (2, Some(TrackRevision(2))), (3, None)] {
            let event = inbox.try_recv().unwrap();
            let MediaEvent::TracksChanged {
                key: actual,
                tracks,
                layers,
            } = &*event
            else {
                panic!("expected track facts");
            };
            assert_eq!(actual, &key);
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
