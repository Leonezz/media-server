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

#[test]
fn eviction_settles_the_whole_period_including_unavailable_and_deferred_segments() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    for (size, explicit) in [(10, false), (3, true)] {
        for ordered in [false, true] {
            for anonymous in [false, true] {
                let mut xml = live_periods(size, true, 60, explicit);
                let mut next = live_periods(size, false, 60, explicit);
                if explicit {
                    xml=xml.replacen("duration=\"1\"","timescale=\"1\"",1)
                        .replacen("availabilityTimeComplete=\"false\"/>",r#"availabilityTimeComplete="false"><SegmentTimeline><S t="0" d="1" r="2"/></SegmentTimeline></SegmentTemplate>"#,1);
                }
                if anonymous {
                    xml = xml.replace("id=\"p0\" ", "").replace("id=\"p1\" ", "");
                    next = next.replace("id=\"p1\" ", "");
                }
                let mut engine =
                    DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                        .with_require_complete(ordered);
                engine.schedule_manifest_at(&url, &xml, 2800).unwrap();
                take_segment(&mut engine, "/p0-1.m4s");
                take_segment(&mut engine, "/p0-2.m4s");
                let result = engine.schedule_manifest_at(&url, &next, (size as i64 + 3) * 1000);
                if ordered {
                    assert!(matches!(
                        result,
                        Err(DashClientError::MissingSegment { number: 3 })
                    ));
                } else {
                    result.unwrap();
                    assert_eq!(engine.segments_skipped(), size - 2);
                    assert!(engine.primary.schedule.awaiting_video_keyframe);
                    take_segment(&mut engine, "/p1-1.m4s");
                    engine
                        .schedule_manifest_at(&url, &next, (size as i64 + 3) * 1000)
                        .unwrap();
                    assert_eq!(engine.segments_skipped(), size - 2);
                }
            }
        }
    }
}

#[test]
fn period_transition_waits_for_the_declared_timeline_and_works_without_ast() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = live_periods(3,true,60,false)
        .replacen("duration=\"1\"","timescale=\"1\" presentationTimeOffset=\"5\"",1)
        .replacen("availabilityTimeComplete=\"true\"/>",r#"availabilityTimeComplete="true"><SegmentTimeline><S t="5" d="1" r="1"/></SegmentTimeline></SegmentTemplate>"#,1);
    for ast in [true, false] {
        let mpd = if ast {
            xml.clone()
        } else {
            xml.replace("availabilityStartTime=\"1970-01-01T00:00:00Z\"", "")
        };
        let mut engine =
            DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                .with_require_complete(true);
        engine.schedule_manifest_at(&url, &mpd, 2100).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        take_segment(&mut engine, "/p0-2.m4s");
        engine.schedule_manifest_at(&url, &mpd, 4500).unwrap();
        assert!(matches!(
            engine.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));
        engine
            .schedule_manifest_at(&url, &mpd.replace(" r=\"1\"", " r=\"2\""), 4500)
            .unwrap();
        take_segment(&mut engine, "/p0-3.m4s");
        take_segment(&mut engine, "/p1-1.m4s");
    }
}

#[test]
fn open_repeat_counts_a_short_last_segment_only_at_the_period_end() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = live_periods(3,true,60,false)
        .replacen("duration=\"1\"","timescale=\"1\"",1)
        .replacen("availabilityTimeComplete=\"true\"/>",r#"availabilityTimeComplete="true"><SegmentTimeline><S t="0" d="2" r="-1"/></SegmentTimeline></SegmentTemplate>"#,1);
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
    take_segment(&mut engine, "/p0-1.m4s");
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    engine.schedule_manifest_at(&url, &xml, 4500).unwrap();
    take_segment(&mut engine, "/p0-2.m4s");
    take_segment(&mut engine, "/p1-1.m4s");
}

#[test]
fn first_live_media_joins_current_period_even_after_an_empty_manifest() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    for saw_empty in [false, true] {
        for ordered in [false, true] {
            for depth in [4, 60] {
                let mut engine =
                    DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                        .with_require_complete(ordered);
                if saw_empty {
                    engine
                        .schedule_manifest_at(&url, &live_periods(2, true, depth, false), 500)
                        .unwrap();
                    assert!(matches!(
                        engine.next_action().unwrap(),
                        DashAction::WaitThenReload { .. }
                    ));
                }
                engine
                    .schedule_manifest_at(&url, &live_periods(2, !saw_empty, depth, false), 17500)
                    .unwrap();
                take_segment(&mut engine, "/p1-14.m4s");
                take_segment(&mut engine, "/p1-15.m4s");
                assert_eq!(engine.segments_skipped(), 0);
            }
        }
    }
}

#[test]
fn switching_representation_requires_random_access_in_both_policies() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = live_periods(10, true, 60, false);
    for ordered in [true, false] {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        engine.set_preferred_layer(Some("high".into())).unwrap();
        engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
        assert!(engine.primary.schedule.awaiting_video_keyframe);
        assert_eq!(engine.primary.schedule.next_expected_number, Some(2));
    }
}

#[test]
fn invalid_switch_keeps_the_current_decode_boundary_and_declared_tail() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let xml = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static"
        profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
        <Period duration="PT3S">
          <AdaptationSet contentType="video">
            <Representation id="low" bandwidth="100">
              <SegmentTemplate duration="1" startNumber="1" media="low-$Number$.m4s"/>
            </Representation>
            <Representation id="high" bandwidth="1000">
              <SegmentTemplate duration="1" startNumber="10" media="http://[/$Number$.m4s"/>
            </Representation>
          </AdaptationSet>
        </Period>
    </MPD>"#;

    for ordered in [false, true] {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, xml, 0).unwrap();
        assert!(engine.primary.schedule.awaiting_video_keyframe);
        take_segment(&mut engine, "/low-1.m4s");
        engine.primary.schedule.awaiting_video_keyframe = false;
        let err = engine.set_preferred_layer(Some("high".into())).unwrap_err();
        assert!(matches!(err, DashClientError::Url(_)));
        assert_eq!(engine.preferred_layer.as_deref(), Some("low"));
        assert!(!engine.primary.schedule.awaiting_video_keyframe);
        assert_eq!(engine.segments_skipped(), 0);
        take_segment(&mut engine, "/low-2.m4s");
        take_segment(&mut engine, "/low-3.m4s");
        assert!(engine.outstanding().next().is_none());
        assert_eq!(engine.next_action().unwrap(), DashAction::Finished);
    }
}

#[test]
fn calendar_offsets_reject_the_first_manifest_before_selecting_media() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let xml = live_periods(3, true, 60, false);
    for (attribute, invalid) in [
        (
            "MPD@mediaPresentationDuration",
            xml.replace("<MPD ", r#"<MPD mediaPresentationDuration="P1Y" "#),
        ),
        (
            "MPD@minimumUpdatePeriod",
            xml.replace("<MPD ", r#"<MPD minimumUpdatePeriod="P1M" "#),
        ),
        ("MPD@timeShiftBufferDepth", xml.replace("PT60S", "P1MT10S")),
        ("Period@start", xml.replace("PT3S", "P1Y2M")),
        (
            "Period@duration",
            xml.replace(r#"id="p1""#, r#"id="p1" duration="P1M""#),
        ),
    ] {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        );
        let error = engine
            .schedule_manifest_at(&url, &invalid, 2500)
            .unwrap_err();
        assert!(
            matches!(error, DashClientError::CalendarDuration { attribute: field } if field == attribute)
        );
        assert_eq!(engine.manifests_fetched(), 1);
        assert!(engine.manifest_url().is_none() && engine.last_mpd.is_none());
        assert!(engine.primary.schedule.representation.is_none());
        assert_eq!(engine.next_action().unwrap(), DashAction::Finished);

        engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
        assert_eq!(
            engine.primary.schedule.representation.as_deref(),
            Some("low")
        );
        take_segment(&mut engine, "/p0-1.m4s");
    }
}

#[test]
fn calendar_period_boundary_does_not_consume_a_pending_live_switch() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let xml = live_periods(3, true, 60, false)
        .replace("-$Number$", "-$RepresentationID$-$Number$")
        .replace(
            r#"minBufferTime="PT1S""#,
            r#"minBufferTime="P1Y" suggestedPresentationDelay="P1M" minimumUpdatePeriod="P0Y0MT1M""#,
        );
    for ordered in [false, true] {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
        // Calendar-valued hints are not media offsets. PT1M is a minute.
        assert_eq!(engine.reload_delay, Duration::from_secs(60));
        take_segment(&mut engine, "/p0-low-1.m4s");
        assert!(engine.set_preferred_layer(Some("high".into())).unwrap());
        assert_eq!(
            engine.next_action().unwrap(),
            DashAction::FetchManifest(url.clone())
        );
        let queue = engine.queue.clone();
        let generation = engine.period_generation;
        let previous = engine.last_mpd.clone();
        let invalid = xml.replace("PT3S", "P1MT3S");
        assert!(matches!(
            engine.schedule_manifest_at(&url, &invalid, 4500),
            Err(DashClientError::CalendarDuration {
                attribute: "Period@start"
            })
        ));
        assert_eq!(engine.queue, queue);
        assert_eq!(engine.last_mpd, previous);
        assert_eq!(engine.period_generation, generation);
        assert_eq!(engine.active_period_id.as_deref(), Some("p0"));
        assert_eq!(engine.preferred_layer.as_deref(), Some("low"));
        assert_eq!(engine.primary.schedule.next_expected_number, Some(2));
        assert_eq!(engine.segments_skipped(), 0);

        // The same pending request can still commit at the retained cursor.
        engine.schedule_manifest_at(&url, &xml, 4500).unwrap();
        assert_eq!(engine.preferred_layer.as_deref(), Some("high"));
        take_segment(&mut engine, "/p0-high-2.m4s");
        take_segment(&mut engine, "/p0-high-3.m4s");
        take_segment(&mut engine, "/p1-high-1.m4s");
        assert_eq!(engine.segments_skipped(), 0);
    }
}

#[test]
fn calendar_reload_keeps_the_previous_schedule() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    let xml = live_periods(3, true, 60, false);
    engine.schedule_manifest_at(&url, &xml, 2500).unwrap();
    let prior = engine.reload_delay;
    let invalid = xml.replace("<MPD ", r#"<MPD minimumUpdatePeriod="P1M" "#);
    assert!(matches!(
        engine.schedule_manifest_at(&url, &invalid, 3000),
        Err(DashClientError::CalendarDuration {
            attribute: "MPD@minimumUpdatePeriod"
        })
    ));
    assert_eq!(engine.reload_delay, prior);
    assert_eq!(
        engine.last_mpd.as_ref().unwrap().1.minimum_update_period,
        None
    );
}

#[test]
fn manifest_reload_must_fit_a_timer() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    let xml = live_periods(3, true, 60, false).replace(
        "<MPD ",
        r#"<MPD minimumUpdatePeriod="PT18446744073709551615S" "#,
    );
    assert!(matches!(
        engine.schedule_manifest_at(&url, &xml, 2500),
        Err(DashClientError::InvalidManifest(_))
    ));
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
                assert!(engine.primary.schedule.awaiting_video_keyframe);
                take_segment(&mut engine, if clipped { "/p1-3.m4s" } else { "/p1-1.m4s" });
                engine.schedule_manifest_at(&url, &next, 6500).unwrap();
                assert_eq!(engine.segments_skipped(), if clipped { 2 } else { 1 });
            }
        }
    }
}

#[test]
fn direct_utc_drives_both_tracks_even_when_the_local_clock_is_outside_the_live_window() {
    use crate::engine::timeline::DirectUtc;

    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
        availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT4S">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate startNumber="1" timescale="90000" media="v-$Number$.m4s">
            <SegmentTimeline><S t="0" d="90000" r="11"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4">
          <SegmentTemplate startNumber="1" timescale="48000" media="a-$Number$.m4s">
            <SegmentTimeline><S t="0" d="48000" r="11"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="100"/>
        </AdaptationSet>
      </Period>
      <UTCTiming schemeIdUri="urn:mpeg:dash:utc:http-xsdate:2014" value="https://example.invalid/time"/>
      <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="invalid"/>
      <UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="2026-01-01T08:00:10.500+08:00"/>
    </MPD>"#;
    let now = parse_rfc3339_ms("2026-01-01T00:00:10.500Z").unwrap();
    let local_mpd = mpd.replace("2026-01-01T08:00:10.500+08:00", "");
    for mode in [DashPullMode::StandardSegments, DashPullMode::AutoLowLatency] {
        let planned = |xml, time| {
            let mut engine = DashPullEngine::new(mode, None, Fmp4StreamDemuxConfig::default());
            engine.schedule_manifest_at(&url, xml, time).unwrap();
            engine.queue
        };
        let expected = planned(&local_mpd, now);
        for wanted in [DashTrackRole::Primary, DashTrackRole::Audio] {
            assert!(
                expected.iter().any(|action| matches!(
                    action, DashAction::FetchSegment { role, .. } if *role == wanted
                )),
                "{expected:?}"
            );
        }
        for local in [now - 12_000, now + 12_000] {
            assert_eq!(planned(mpd, local), expected);
        }
    }
    let live = dash_formats::parser::parse_mpd(mpd).unwrap();
    let (anchor, first) = DirectUtc::project(None, &live, now - 8_000);
    assert_eq!(first, now);
    let (_, cached) = DirectUtc::project(anchor, &live, now - 7_000);
    assert_eq!(cached, now + 1_000);
    let mut vod = live;
    vod.mpd_type = MpdType::Static;
    let (reset, local) = DirectUtc::project(anchor, &vod, now - 5_000);
    assert!(reset.is_none());
    assert_eq!(local, now - 5_000);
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
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z" minimumUpdatePeriod="PT1S">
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
            live.note_segment_fetched(DashTrackRole::Primary, number)
                .unwrap();
        }
        assert!(live.primary.schedule.consumed_segments.len() <= 3);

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
            live.primary.schedule.consumed_segments.len() <= 3,
            "consumed_segments size ({}) must remain bounded by window size",
            live.primary.schedule.consumed_segments.len()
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
            ordered
                .note_segment_fetched(DashTrackRole::Primary, number)
                .unwrap();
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
                engine.note_segment_fetched(role, number).unwrap();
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
                assert!(
                    engine
                        .track_mut(failed)
                        .unwrap()
                        .schedule
                        .awaiting_video_keyframe
                );
                assert!(matches!(
                    engine.next_action().unwrap(),
                    DashAction::FetchSegment { number: 7, .. }
                ));
            }
        }
    }
}

#[test]
fn incremental_timeline_and_open_fixed_duration_eviction_settle_missing_tail() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();

    // 1. Incremental `<SegmentTimeline>` (`r >= 0`) where only 2s of a 10s Period were published
    //    (`covers_period == false`), both segments 1 & 2 were consumed (`outstanding() == None`),
    //    and `p0` is evicted before segments 3..=10 are ever published!
    let inc_p0 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT60S">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline>
              <S t="0" d="1000" r="1"/>
            </SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT10S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s">
            <SegmentTimeline>
              <S t="0" d="1000" r="0"/>
            </SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let inc_evicted = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT60S">
      <Period id="p1" start="PT10S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s">
            <SegmentTimeline>
              <S t="0" d="1000" r="1"/>
            </SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    for ordered in [true, false] {
        let mut engine =
            DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, inc_p0, 2500).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        take_segment(&mut engine, "/p0-2.m4s");
        let schedule = &engine.primary.schedule;
        assert!(!schedule.period_complete);
        assert_eq!(schedule.declared_through, Some(2));
        assert_eq!(
            schedule.extent.unwrap().settled_through(10.0).unwrap(),
            Some(3)
        );
        assert!(engine.primary.schedule.outstanding().is_none());

        let res = engine.schedule_manifest_at(&url, inc_evicted, 12_000);
        if ordered {
            assert!(
                matches!(res, Err(DashClientError::MissingSegment { number: 3 })),
                "expected MissingSegment {{ number: 3 }}, got {res:?}"
            );
        } else {
            res.unwrap();
            assert!(engine.segments_skipped() >= 1);
            assert!(engine.primary.schedule.awaiting_video_keyframe);
            take_segment(&mut engine, "/p1-1.m4s");
        }
    }

    // 2. Open-ended `p0` (`period_dur == None` in first MPD, fixed `duration="1"`), segments 1 & 2
    //    consumed at t = 2.5s, then `p0` evicts and new MPD starts with `<Period id="p1" start="PT10S">`.
    let open_p0 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT60S">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p0-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let evicted_to_p1 = live_periods(10, false, 60, false);

    for ordered in [true, false] {
        let mut engine =
            DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                .with_require_complete(ordered);
        engine.schedule_manifest_at(&url, open_p0, 2500).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        take_segment(&mut engine, "/p0-2.m4s");

        let res = engine.schedule_manifest_at(&url, &evicted_to_p1, 12_500);
        if ordered {
            assert!(
                matches!(res, Err(DashClientError::MissingSegment { number: 3 })),
                "expected MissingSegment {{ number: 3 }}, got {res:?}"
            );
        } else {
            res.unwrap();
            assert_eq!(engine.segments_skipped(), 8);
            assert!(engine.primary.schedule.awaiting_video_keyframe);
            take_segment(&mut engine, "/p1-1.m4s");
        }
    }
}

#[test]
fn dynamic_mpd_without_ast_does_not_preexpand_unclosed_period_and_joins_latest_published_timeline()
{
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();

    // 1. Pre-announced `p1` without AST must NOT expand future segments of `p0` for fixed `@duration`
    //    or open `r="-1"` `<SegmentTimeline>`.
    let fixed_no_ast = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT60S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p0-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT60S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let open_r_no_ast = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT60S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="-1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT60S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    for xml in [fixed_no_ast, open_r_no_ast] {
        let mut engine =
            DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
                .with_require_complete(true);
        engine.schedule_manifest_at(&url, xml, 5000).unwrap();
        take_segment(&mut engine, "/p0-1.m4s");
        assert!(
            matches!(
                engine.next_action().unwrap(),
                DashAction::WaitThenReload { .. }
            ),
            "must wait on p0 instead of expanding 60 unproduced segments or jumping early to p1"
        );
        assert_eq!(engine.active_period_id.as_deref(), Some("p0"));
    }

    // 2. Without AST, initial live join selects `p1` once `p1` publishes `<SegmentTimeline>` entries,
    //    and continuing playback from an unbounded `p0` transitions to `p1` once `p1` has timeline entries!
    let p0_only_no_ast = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let p1_published_no_ast = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    // Continuing engine stays on `p0` while `p1`'s timeline is empty, then transitions once `p1` publishes!
    let mut cont = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    cont.schedule_manifest_at(&url, p0_only_no_ast, 0).unwrap();
    take_segment(&mut cont, "/p0-1.m4s");
    take_segment(&mut cont, "/p0-2.m4s");
    assert!(matches!(
        cont.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    assert_eq!(cont.active_period_id.as_deref(), Some("p0"));
    cont.schedule_manifest_at(&url, p1_published_no_ast, 0)
        .unwrap();
    take_segment(&mut cont, "/p1-1.m4s");
    take_segment(&mut cont, "/p1-2.m4s");

    // Fresh live join without AST joins `p1` directly!
    let mut fresh = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    fresh
        .schedule_manifest_at(&url, p1_published_no_ast, 0)
        .unwrap();
    take_segment(&mut fresh, "/p1-1.m4s");
    take_segment(&mut fresh, "/p1-2.m4s");
}

#[test]
fn segment_timeline_unanchored_pts_subframe_aac_boundary_and_non_final_mpd_duration() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();

    // 1. Un-anchored `<S t="900000" d="90000" r="-1"/>` (omitted `presentationTimeOffset`) in a PT3S Period.
    let unanchored_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT3S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="90000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="900000" d="90000" r="-1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT3S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="90000" duration="90000" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut eng1 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    // At t = 2.5s: 2 segments ([900000..1080000)) available, `covers_period == false`.
    eng1.schedule_manifest_at(&url, unanchored_mpd, 2500)
        .unwrap();
    take_segment(&mut eng1, "/p0-1.m4s");
    take_segment(&mut eng1, "/p0-2.m4s");
    assert!(matches!(
        eng1.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    // At t = 4.5s: 3rd segment of `p0` + 1st segment of `p1`!
    eng1.schedule_manifest_at(&url, unanchored_mpd, 4500)
        .unwrap();
    take_segment(&mut eng1, "/p0-3.m4s");
    take_segment(&mut eng1, "/p1-1.m4s");

    // 2. Sub-frame 48kHz AAC Period boundary: PT15S = 720,000 ticks, 703 x 1024-tick AAC frames = 719,872 ticks
    //    (128 ticks = 2.67ms short of 720,000 ticks). Audio `covers_period` must be `true` so `p0 -> p1` advances!
    let subframe_aac_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT15S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="90000" startNumber="1" media="v0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="450000" r="2"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4">
          <SegmentTemplate timescale="48000" startNumber="1" media="a0-$Number$.m4s">
            <SegmentTimeline>
              <S t="0" d="239616" r="1"/>
              <S d="240640"/>
            </SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT15S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="90000" duration="90000" startNumber="1" media="v1-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4">
          <SegmentTemplate timescale="48000" duration="48000" startNumber="1" media="a1-$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut eng2 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    // Join `p0` at t = 14.5s (before `p1` starts at PT15S), consume tail of `p0`, then reload at t = 16.5s!
    eng2.schedule_manifest_at(&url, subframe_aac_mpd, 14_500)
        .unwrap();
    take_segment(&mut eng2, "/v0-2.m4s");
    take_segment(&mut eng2, "/a0-2.m4s");
    take_segment(&mut eng2, "/v0-3.m4s");
    take_segment(&mut eng2, "/a0-3.m4s");
    assert_eq!(eng2.active_period_id.as_deref(), Some("p0"));
    eng2.schedule_manifest_at(&url, subframe_aac_mpd, 16_500)
        .unwrap();
    take_segment(&mut eng2, "/v1-1.m4s");
    take_segment(&mut eng2, "/a1-1.m4s");
    assert_eq!(eng2.active_period_id.as_deref(), Some("p1"));

    // 3. `mediaPresentationDuration` must ONLY bound the final Period, never an earlier Period without `@duration`!
    let mpd_dur_non_final = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S"
      mediaPresentationDuration="PT60S">
      <Period id="p0">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p0-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT2S" duration="PT2S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut eng3 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    eng3.schedule_manifest_at(&url, mpd_dur_non_final, 0)
        .unwrap();
    // `p0` is bounded by `p1@start = PT2S` (2 segments), NOT 60 segments! And if `p1@start` is also omitted:
    let mpd_dur_no_p1_start = mpd_dur_non_final.replace(" start=\"PT2S\" duration=\"PT2S\"", "");
    let mut eng4 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    eng4.schedule_manifest_at(&url, &mpd_dur_no_p1_start, 0)
        .unwrap();
    take_segment(&mut eng4, "/p0-1.m4s");
    // Immediately enters `p1` rather than expanding 60 segments for `p0`!
    take_segment(&mut eng4, "/p1-1.m4s");
}

#[test]
fn anonymous_periods_without_start_zero_segment_init_skip_and_static_retry_switch_validation() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();

    // 1. Consecutive anonymous Periods WITHOUT `id` and WITHOUT `@start` on eviction.
    let anon_p0 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period duration="PT3S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let anon_p1 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period>
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    for ordered in [true, false] {
        let mut eng = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
            .with_require_complete(ordered);
        eng.schedule_manifest_at(&url, anon_p0, 0).unwrap();
        take_segment(&mut eng, "/p0-1.m4s");
        take_segment(&mut eng, "/p0-2.m4s");
        let res = eng.schedule_manifest_at(&url, anon_p1, 0);
        if ordered {
            assert!(matches!(
                res,
                Err(DashClientError::MissingSegment { number: 3 })
            ));
        } else {
            res.unwrap();
            assert_eq!(eng.segments_skipped(), 1);
            assert!(eng.primary.schedule.awaiting_video_keyframe);
            take_segment(&mut eng, "/p1-1.m4s");
            take_segment(&mut eng, "/p1-2.m4s");
        }
    }

    // 2. Closed 0-segment Period `p0` with `initialization="p0_init.mp4"` must NOT leave a stray
    //    `FetchInit` blocking `schedule_mpd` from advancing to `p1`!
    let empty_closed_p0 = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="p0" duration="PT0S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" initialization="p0_init.mp4" media="p0-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" duration="PT2S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="p1_init.mp4" media="p1-$Number$.m4s"/>
          <Representation id="v0" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut eng_skip_init =
        DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    eng_skip_init
        .schedule_manifest_at(&url, empty_closed_p0, 0)
        .unwrap();
    let first_act = eng_skip_init.next_action().unwrap();
    assert_eq!(
        first_act,
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            url: Url::parse("https://example.org/p1_init.mp4").unwrap(),
        }
    );
    eng_skip_init.note_init_fetched(
        DashTrackRole::Primary,
        &Url::parse("https://example.org/p1_init.mp4").unwrap(),
    );
    take_segment(&mut eng_skip_init, "/p1-1.m4s");
    take_segment(&mut eng_skip_init, "/p1-2.m4s");
    assert_eq!(eng_skip_init.next_action().unwrap(), DashAction::Finished);

    // 3. Static MPD layer switch during `has_pending_retry()` validates target layer URLs and continuity
    //    without mutating active state on failure!
    let static_retry_mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static"
        profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
        <Period duration="PT3S">
          <AdaptationSet contentType="video">
            <Representation id="low" bandwidth="100">
              <SegmentTemplate duration="1" startNumber="1" initialization="low-init.mp4" media="low-$Number$.m4s"/>
            </Representation>
            <Representation id="bad_url" bandwidth="1000">
              <SegmentTemplate duration="1" startNumber="1" initialization="high-init.mp4" media="http://[/$Number$.m4s"/>
            </Representation>
            <Representation id="good_high" bandwidth="2000">
              <SegmentTemplate duration="1" startNumber="1" initialization="high-init.mp4" media="high-$Number$.m4s"/>
            </Representation>
          </AdaptationSet>
        </Period>
    </MPD>"#;
    let mut retry_eng = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    retry_eng
        .schedule_manifest_at(&url, static_retry_mpd, 0)
        .unwrap();
    let low_init = Url::parse("https://example.org/low-init.mp4").unwrap();
    assert_eq!(
        retry_eng.next_action().unwrap(),
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            url: low_init.clone(),
        }
    );
    retry_eng.note_init_fetched(DashTrackRole::Primary, &low_init);
    take_segment(&mut retry_eng, "/low-1.m4s");

    // Segment 2 fails once with 404 -> enters `has_pending_retry()` with `WaitThenReload` at queue front.
    assert!(matches!(
        retry_eng.next_action().unwrap(),
        DashAction::FetchSegment { number: 2, .. }
    ));
    retry_eng
        .schedule_missing_segment(DashTrackRole::Primary, 2)
        .unwrap();
    assert!(retry_eng.has_pending_retry());

    // Switching to `bad_url` during pending retry MUST fail with `DashClientError::Url` and preserve `low` + `committed_init_url`!
    let err = retry_eng
        .set_preferred_layer(Some("bad_url".into()))
        .unwrap_err();
    assert!(matches!(err, DashClientError::Url(_)));
    assert_eq!(retry_eng.preferred_layer.as_deref(), Some("low"));
    assert_eq!(
        retry_eng.primary.schedule.committed_init_url.as_ref(),
        Some(&low_init)
    );
    assert!(matches!(
        retry_eng.queue.front(),
        Some(DashAction::WaitThenReload { .. })
    ));

    // A valid switch keeps the old decoder and retry deadline until the
    // refreshed MPD confirms the candidate can take over.
    assert!(
        retry_eng
            .set_preferred_layer(Some("good_high".into()))
            .unwrap()
    );
    assert_eq!(retry_eng.preferred_layer.as_deref(), Some("low"));
    assert_eq!(
        retry_eng.primary.schedule.committed_init_url.as_ref(),
        Some(&low_init)
    );
    assert!(matches!(
        retry_eng.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    retry_eng
        .schedule_manifest_at(&url, static_retry_mpd, 0)
        .unwrap();
    assert_eq!(retry_eng.preferred_layer.as_deref(), Some("good_high"));
    assert!(retry_eng.primary.schedule.committed_init_url.is_none());
    assert!(
        matches!(retry_eng.next_action().unwrap(), DashAction::FetchInit {url, ..} if url.path() == "/high-init.mp4")
    );
    take_segment(&mut retry_eng, "/high-2.m4s");
}

#[test]
fn initial_join_and_period_transition_reject_dependent_video_in_ordered_and_wait_before_ast() {
    use client_utils::tap::NoopTap;
    use mp4_adapter::live::FragmentMode;

    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap();

    // Build init + keyframe fragment #0 + dependent (P-frame only!) fragment #1.
    let mut vmux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 20_000_000,
        ..Default::default()
    })
    .unwrap();
    vmux.push_frame_traced(&MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avcc)),
        layer_id: None,
    })
    .unwrap();
    let mut chunks = Vec::new();
    for (idx, is_key) in [(0u64, true), (1u64, false)] {
        chunks.extend(
            vmux.push_frame_traced(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(idx * 33_333_333),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                },
            })
            .unwrap()
            .into_chunks(),
        );
    }
    chunks.extend(vmux.flush_traced().unwrap());
    let v_init = chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let frags: Vec<Bytes> = chunks
        .into_iter()
        .filter(|c| !c.is_init)
        .map(|c| c.bytes)
        .collect();
    assert_eq!(frags.len(), 2);

    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let two_periods_mpd = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="p0" duration="PT1S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="v0_init.mp4" media="v0_$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="a0_init.mp4" media="a0_$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" duration="PT1S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="v1_init.mp4" media="v1_$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    // 1. Initial join in Ordered mode arms `Primary.awaiting_video_keyframe = true` (NOT `Audio`!)
    //    and rejects a dependent P-frame initial segment; after consuming a keyframe segment in `p0`,
    //    advancing into `p1` re-arms `Primary.awaiting_video_keyframe = true`!
    let mut eng = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    assert!(eng.primary.schedule.awaiting_video_keyframe);
    eng.schedule_manifest_at(&url, two_periods_mpd, 0).unwrap();
    assert!(!eng.audio.as_ref().unwrap().schedule.awaiting_video_keyframe);

    let now = Instant::now();
    let mut tap = NoopTap;
    let mut out = Vec::new();

    // Feed `v_init` and verify dependent `frags[1]` is rejected on initial join!
    let mut bad_eng = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    bad_eng
        .track_input(DashTrackRole::Primary, false)
        .push(&v_init, now, &mut tap, &mut out)
        .unwrap();
    assert!(
        bad_eng
            .track_input(DashTrackRole::Primary, false)
            .push(&frags[1], now, &mut tap, &mut out)
            .is_err()
    );

    // On `eng`, consume keyframe `frags[0]` in `p0` (clearing `awaiting_video_keyframe`), then advance to `p1`!
    loop {
        let act = eng.next_action().unwrap();
        match act {
            DashAction::FetchInit { role, url: u } => {
                if role == DashTrackRole::Primary {
                    eng.track_input(role, false)
                        .push(&v_init, now, &mut tap, &mut out)
                        .unwrap();
                }
                eng.note_init_fetched(role, &u);
                if u.path().ends_with("v1_init.mp4") {
                    break;
                }
            }
            DashAction::FetchSegment { role, number, .. } => {
                if role == DashTrackRole::Primary {
                    eng.track_input(role, false)
                        .push(&frags[0], now, &mut tap, &mut out)
                        .unwrap();
                    assert!(!eng.primary.schedule.awaiting_video_keyframe);
                }
                eng.note_segment_fetched(role, number).unwrap();
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert_eq!(eng.active_period_id.as_deref(), Some("p1"));
    assert!(
        eng.primary.schedule.awaiting_video_keyframe,
        "Period transition must re-arm awaiting_video_keyframe on Primary"
    );
    assert!(
        eng.track_input(DashTrackRole::Primary, false)
            .push(&frags[1], now, &mut tap, &mut out)
            .is_err()
    );

    // 2. Dynamic MPD before `availabilityStartTime` (`elapsed = -0.8s < 0.0`): does NOT emit
    //    `FetchInit` or expand finite `<SegmentTimeline>` segments prematurely, and bounds `WaitThenReload`!
    let ast_ms = parse_rfc3339_ms("2026-01-01T00:00:10Z").unwrap();
    let pre_ast_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="2026-01-01T00:00:10Z" minimumUpdatePeriod="PT10S">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="2"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut pre_eng = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    pre_eng
        .schedule_manifest_at(&url, pre_ast_mpd, ast_ms - 800)
        .unwrap();
    match pre_eng.next_action().unwrap() {
        DashAction::WaitThenReload { delay, .. } => {
            assert_eq!(delay, Duration::from_millis(800));
        }
        other => panic!("expected WaitThenReload before AST, got {other:?}"),
    }
    assert!(!pre_eng.primary.schedule.initial_sync_done);

    // Once wall-clock reaches `AST`, `FetchInit` and segments are emitted normally!
    pre_eng
        .schedule_manifest_at(&url, pre_ast_mpd, ast_ms + 3_000)
        .unwrap();
    assert!(matches!(
        pre_eng.next_action().unwrap(),
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            ..
        }
    ));
}

#[test]
fn missing_segment_without_file_info_preserves_keyframe_guard_and_manifest_validates_urls_before_mutating_state()
 {
    let url = Url::parse("https://cdn.example.org/dash/live.mpd?token=s3cr3t").unwrap();

    // 1. Issue #19.1: When `track.demux.file_info()` is `None` (e.g. self-initializing segments
    //    or 404 before `moov` is parsed), skipping a missing segment on `Primary` in Live mode
    //    MUST preserve `awaiting_video_keyframe = true`!
    let self_init_mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="p0" duration="PT2S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="seg-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e1 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    assert!(e1.file_info().is_none());
    e1.schedule_manifest_at(&url, self_init_mpd, 0).unwrap();
    let DashAction::FetchSegment {
        role: DashTrackRole::Primary,
        number: 1,
        ..
    } = e1.next_action().unwrap()
    else {
        panic!()
    };
    e1.schedule_missing_segment(DashTrackRole::Primary, 1)
        .unwrap();
    let _ = e1.next_action().unwrap();
    e1.schedule_manifest_at(&url, self_init_mpd, 0).unwrap();
    let DashAction::FetchSegment {
        role: DashTrackRole::Primary,
        number: 1,
        ..
    } = e1.next_action().unwrap()
    else {
        panic!()
    };
    e1.schedule_missing_segment(DashTrackRole::Primary, 1)
        .unwrap();
    assert_eq!(e1.segments_skipped(), 1);
    assert!(
        e1.primary.schedule.awaiting_video_keyframe,
        "Primary must keep awaiting_video_keyframe=true when file_info() is None"
    );

    // 2. Issue #19.2: `schedule_manifest_at` validates layer URLs (and CredentialScope) BEFORE
    //    mutating `manifest_url` or applying a destructive `PeriodRefresh`!
    let scope = client_utils::http::HttpClient::<client_utils::http::DefaultHttpBackend>::new(
        client_utils::http::HttpClientConfig::default(),
        &url,
    )
    .unwrap()
    .scope()
    .clone();
    let cross_origin_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <BaseURL>https://evil.example.net/hijack/</BaseURL>
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="init.mp4" media="seg-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut scoped = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_http_scope(scope);
    assert!(
        scoped
            .schedule_manifest_at(&url, cross_origin_mpd, 0)
            .is_err()
    );
    assert!(
        scoped.manifest_url().is_none(),
        "failed initial manifest must not latch manifest_url"
    );

    // Reload after valid Period `p0` attempting to replace into `p1` with an out-of-scope URL
    // must NOT mutate `active_period_id`, `segments_skipped`, or active queue!
    let valid_p0 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="p0-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let evil_p1 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p1" start="PT2S" duration="PT2S">
        <BaseURL>https://evil.example.net/p1/</BaseURL>
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="p1-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    scoped.schedule_manifest_at(&url, valid_p0, 2500).unwrap();
    take_segment(&mut scoped, "/dash/p0-1.m4s");
    // `p0-2` is still unconsumed in `scoped.queue`; `evil_p1` would evict `p0` and skip `p0-2` if applied!
    assert!(scoped.schedule_manifest_at(&url, evil_p1, 3500).is_err());
    assert_eq!(scoped.active_period_id.as_deref(), Some("p0"));
    assert_eq!(scoped.segments_skipped(), 0);
    take_segment(&mut scoped, "/dash/p0-2.m4s");
}
