use super::*;

fn live_periods(second_start: u64, include_first: bool, depth: u64, low_latency: bool) -> String {
    let period = |id, start| {
        format!(
            r#"
      <Period id="p{id}" start="PT{start}S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate duration="1" startNumber="1" media="p{id}-$Number$.m4s"
            availabilityTimeComplete="{}"/>
          <Representation id="high" bandwidth="1000"/>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
      </Period>"#,
            !low_latency
        )
    };
    let first = if include_first {
        period(0, 0)
    } else {
        String::new()
    };
    format!(
        r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT{depth}S">
      {first}{}</MPD>"#,
        period(1, second_start)
    )
}

fn take_segment(engine: &mut DashPullEngine, expected: &str) {
    let action = engine.next_action().unwrap();
    let DashAction::FetchSegment {
        number, url, role, ..
    } = action
    else {
        panic!("expected {expected}, got {action:?}")
    };
    assert_eq!(url.path(), expected);
    engine.note_segment_fetched(role, number);
}

#[test]
fn future_period_does_not_end_the_current_live_period_on_queue_exhaustion_or_reload() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = live_periods(10, true, 60, false);
    for ordered in [true, false] {
        let mut engine =
            DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        take_segment(&mut engine, "/p0-2.m4s");
        assert!(matches!(
            engine.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));
        assert_eq!(engine.active_period_id.as_deref(), Some("p0"));
        engine.schedule_manifest_at(&url, &xml, 2700).unwrap();
        assert_eq!(engine.active_period_id.as_deref(), Some("p0"));
        engine.schedule_manifest_at(&url, &xml, 3500).unwrap();
        take_segment(&mut engine, "/p0-3.m4s");
    }
}

#[test]
fn live_period_continuation_starts_at_first_segment_in_both_modes() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    for ordered in [true, false] {
        for mode in [DashPullMode::StandardSegments, DashPullMode::AutoLowLatency] {
            let xml = live_periods(2, true, 60, mode == DashPullMode::AutoLowLatency);
            let mut engine =
                DashPullEngine::new(mode, None, Default::default()).with_require_complete(ordered);
            engine.schedule_manifest_at(&url, &xml, 1500).unwrap();
            take_segment(&mut engine, "/p0-1.m4s");
            engine.schedule_manifest_at(&url, &xml, 6500).unwrap();
            take_segment(&mut engine, "/p0-2.m4s");
            for number in 1..=4 {
                take_segment(&mut engine, &format!("/p1-{number}.m4s"));
            }
            assert_eq!(engine.segments_skipped(), 0);
        }
    }
}

#[test]
fn closed_period_includes_the_short_last_segment_even_with_incomplete_advertised() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = live_periods(2, true, 60, true).replace("PT2S", "PT1.5S");
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine.schedule_manifest_at(&url, &xml, 1500).unwrap();
    take_segment(&mut engine, "/p0-1.m4s");
    take_segment(&mut engine, "/p0-2.m4s");
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    assert_eq!(engine.active_period_id.as_deref(), Some("p1"));
}

#[test]
fn eviction_accounts_for_unrequested_segments_after_layer_switch_and_clipped_period_start() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    for ordered in [true, false] {
        for clipped in [false, true] {
            let mut engine =
                DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                    .with_require_complete(ordered);
            engine
                .schedule_manifest_at(&url, &live_periods(2, true, 60, false), 2500)
                .unwrap();
            take_segment(&mut engine, "/p0-1.m4s");
            if clipped {
                take_segment(&mut engine, "/p0-2.m4s");
            }
            engine.set_preferred_layer(Some("low".into())).unwrap();
            let next = live_periods(2, false, if clipped { 2 } else { 60 }, false);
            let result = engine.schedule_manifest_at(&url, &next, 6500);
            if ordered {
                let expected = if clipped { 1 } else { 2 };
                assert!(
                    matches!(result, Err(DashClientError::MissingSegment { number }) if number == expected)
                );
            } else {
                result.unwrap();
                assert_eq!(engine.segments_skipped(), if clipped { 2 } else { 1 });
                assert!(engine.primary.awaiting_video_keyframe);
                take_segment(&mut engine, if clipped { "/p1-3.m4s" } else { "/p1-1.m4s" });
                engine.schedule_manifest_at(&url, &next, 6500).unwrap();
                assert_eq!(engine.segments_skipped(), if clipped { 2 } else { 1 });
            }
        }
    }
}

#[test]
fn dash_engine_missing_segment_backs_off_and_skips_repeated_404() {
    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let url = Url::parse("http://127.0.0.1:8000/live/manifest.mpd").unwrap();
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT1S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="10" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="0" d="1000" r="1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let init = {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    let DashAction::FetchInit { role, url: init_u } = init else {
        panic!("expected FetchInit");
    };
    engine.note_init_fetched(role, &init_u);

    let DashAction::FetchSegment { number, .. } = engine.next_action().unwrap() else {
        panic!("expected FetchSegment 10");
    };
    assert_eq!(number, 10);

    // First 404 backs off via WaitThenReload (not zero-delay FetchManifest!).
    let backoff1 = {
        engine
            .schedule_missing_segment(DashTrackRole::Primary, 10)
            .unwrap();
        engine.next_action().unwrap()
    };
    assert!(
        matches!(backoff1, DashAction::WaitThenReload { delay, .. } if delay >= Duration::from_millis(150))
    );

    // Reloading unchanged MPD retries segment 10 once; second 404 marks segment 10 skipped!
    let retry10 = {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    assert!(matches!(
        retry10,
        DashAction::FetchSegment { number: 10, .. }
    ));
    let backoff2 = {
        engine
            .schedule_missing_segment(DashTrackRole::Primary, 10)
            .unwrap();
        engine.next_action().unwrap()
    };
    assert!(matches!(backoff2, DashAction::WaitThenReload { .. }));

    // Next reload skips permanently missing segment 10 and moves on to segment 11!
    let next = {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    assert!(matches!(next, DashAction::FetchSegment { number: 11, .. }));
}

#[test]
fn dash_live_sliding_window_large_sequence_jump_advances_watermark_in_o_window() {
    let url = Url::parse("http://127.0.0.1:8000/dash/live.mpd").unwrap();
    let init_url = Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap();
    let make_window = |start_num: u64| -> String {
        let t0 = (start_num - 1) * 1_000;
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT1S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="{start_num}" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="{t0}" d="1000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    };

    for gap in [10u64, 10_000_000u64] {
        // 1. Live mode: fixed 3-segment window jumps across `gap` missing segment numbers in O(window).
        let mut live = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let w0 = make_window(1);
        assert!(matches!(
            {
                live.schedule_manifest_at(&url, &w0, 100_000).unwrap();
                live.next_action().unwrap()
            },
            DashAction::FetchInit { .. }
        ));
        live.note_init_fetched(DashTrackRole::Primary, &init_url);
        while let DashAction::FetchSegment { number, .. } = live.next_action().unwrap() {
            live.note_segment_fetched(DashTrackRole::Primary, number);
        }
        assert!(live.primary.consumed_segments.len() <= 3);

        // Initial live sync picked segments 2 and 3 -> next_expected_number is 4; jump to `4 + gap`.
        let jumped_start = 4 + gap;
        let w1 = make_window(jumped_start);
        let next = {
            live.schedule_manifest_at(&url, &w1, (jumped_start + 10) as i64 * 1_000)
                .unwrap();
            live.next_action().unwrap()
        };
        assert!(matches!(
            next,
            DashAction::FetchSegment { number, .. } if number == jumped_start
        ));
        assert_eq!(live.segments_skipped(), gap);
        assert!(
            live.primary.consumed_segments.len() <= 3,
            "consumed_segments size ({}) must remain bounded by window size",
            live.primary.consumed_segments.len()
        );

        // 2. Ordered mode: reports the exact earliest missing segment (`4`) in O(window).
        let mut ordered = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        )
        .with_require_complete(true);
        let _ = {
            ordered.schedule_manifest_at(&url, &w0, 100_000).unwrap();
            ordered.next_action().unwrap()
        };
        ordered.note_init_fetched(DashTrackRole::Primary, &init_url);
        while let DashAction::FetchSegment { number, .. } = ordered.next_action().unwrap() {
            ordered.note_segment_fetched(DashTrackRole::Primary, number);
        }
        let err = ordered
            .schedule_manifest_at(&url, &w1, (jumped_start + 10) as i64 * 1_000)
            .unwrap_err();
        assert!(
            matches!(err, DashClientError::MissingSegment { number: 4 }),
            "expected MissingSegment {{ number: 4 }}, got {err:?}"
        );
    }
}

#[test]
fn period_eviction_settles_retry_on_either_track_even_after_a_layer_change() {
    let url = Url::parse("http://example.test/live.mpd").unwrap();
    let mpd = |id: &str| {
        format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" minBufferTime="PT1S" profiles="urn:mpeg:dash:profile:isoff-live:2011">
        <Period id="{id}">
            <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate duration="1" startNumber="7" media="video-$Number$.m4s"/>
                <Representation id="high" bandwidth="1000"/>
                <Representation id="low" bandwidth="100"/>
            </AdaptationSet>
            <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate duration="1" startNumber="7" media="audio-$Number$.m4s"/>
                <Representation id="a" bandwidth="64"/>
            </AdaptationSet>
        </Period>
    </MPD>"#
        )
    };
    for failed in [DashTrackRole::Primary, DashTrackRole::Audio] {
        for ordered in [true, false] {
            let mut engine = DashPullEngine::new(
                DashPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            )
            .with_require_complete(ordered);
            engine.schedule_manifest_at(&url, &mpd("p0"), 0).unwrap();
            while let DashAction::FetchSegment { role, number, .. } = engine.next_action().unwrap()
            {
                if role == failed {
                    engine.schedule_missing_segment(role, number).unwrap();
                    break;
                }
                engine.note_segment_fetched(role, number);
            }
            assert!(engine.has_pending_retry());
            if failed == DashTrackRole::Audio {
                // The driver may return partway through the 200ms delay to apply a layer switch.
                let wait = engine.next_action().unwrap();
                assert!(
                    matches!(wait, DashAction::WaitThenReload { delay, .. } if delay == MISSING_RETRY_DELAY)
                );
                engine.enqueue_front(DashAction::WaitThenReload {
                    delay: Duration::from_millis(73),
                    url: url.clone(),
                });
            }
            assert!(engine.set_preferred_layer(Some("low".into())).unwrap());
            if failed == DashTrackRole::Audio {
                assert!(matches!(engine.next_action().unwrap(),
                    DashAction::WaitThenReload { delay, .. } if delay == Duration::from_millis(73)));
            }
            let transition = engine.schedule_manifest_at(&url, &mpd("p1"), 0);
            if ordered {
                assert!(matches!(
                    transition,
                    Err(DashClientError::MissingSegment { number: 7 })
                ));
                assert!(engine.has_pending_retry());
            } else {
                transition.unwrap();
                // A primary 404 also strands the not-yet-requested audio segment.
                assert_eq!(
                    engine.segments_skipped(),
                    if failed == DashTrackRole::Primary {
                        2
                    } else {
                        1
                    }
                );
                assert!(!engine.has_pending_retry());
                assert!(engine.track_mut(failed).unwrap().awaiting_video_keyframe);
                assert!(matches!(
                    engine.next_action().unwrap(),
                    DashAction::FetchSegment { number: 7, .. }
                ));
            }
        }
    }
}
