use super::*;

#[test]
fn dash_engine_dynamic_number_template_advances_across_wall_clock() {
    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let url = Url::parse("http://127.0.0.1:8000/live/manifest.mpd?token=t1").unwrap();
    // availabilityStartTime = 2026-01-01T00:00:00Z = 1_767_225_600_000 ms
    let ast_ms = parse_rfc3339_ms("2026-01-01T00:00:00Z").unwrap();
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="p0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1500000" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    // At AST + 6.5s: segments 1 ([0,2s)), 2 ([2,4s)), 3 ([4,6s)) are complete; initial sync picks last 2 (#2, #3).
    let a0 = {
        engine
            .schedule_manifest_at(&url, mpd, ast_ms + 6_500)
            .unwrap();
        engine.next_action().unwrap()
    };
    let init_url = Url::parse("http://127.0.0.1:8000/live/init.mp4?token=t1").unwrap();
    assert_eq!(
        a0,
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            url: init_url.clone(),
        }
    );
    engine.note_init_fetched(DashTrackRole::Primary, &init_url);

    let s2 = engine.next_action().unwrap();
    let debug = format!("{a0:?} {a0:#?} {s2:?} {s2:#?}");
    assert!(
        !debug.contains("token=t1") && !debug.contains("/live/"),
        "{debug}"
    );
    assert!(debug.contains("number: 2"));
    assert_eq!(
        s2,
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/live/seg_2.m4s?token=t1").unwrap(),
            number: 2,
            chunked: false,
        }
    );
    engine
        .note_segment_fetched(DashTrackRole::Primary, 2)
        .unwrap();

    let s3 = engine.next_action().unwrap();
    assert_eq!(
        s3,
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/live/seg_3.m4s?token=t1").unwrap(),
            number: 3,
            chunked: false,
        }
    );
    engine
        .note_segment_fetched(DashTrackRole::Primary, 3)
        .unwrap();
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));

    // At AST + 10.5s: segments #4 and #5 are now available!
    let s4 = {
        engine
            .schedule_manifest_at(&url, mpd, ast_ms + 10_500)
            .unwrap();
        engine.next_action().unwrap()
    };
    assert_eq!(
        s4,
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/live/seg_4.m4s?token=t1").unwrap(),
            number: 4,
            chunked: false,
        }
    );
    engine
        .note_segment_fetched(DashTrackRole::Primary, 4)
        .unwrap();
    let s5 = engine.next_action().unwrap();
    assert_eq!(
        s5,
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/live/seg_5.m4s?token=t1").unwrap(),
            number: 5,
            chunked: false,
        }
    );
}

#[test]
fn dash_engine_expands_negative_repeat_timeline_and_multi_period() {
    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let url = Url::parse("http://127.0.0.1:8000/vod/manifest.mpd").unwrap();
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10S">
  <Period id="p0" start="PT0S" duration="PT6S">
    <BaseURL>p0/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="1000" r="-1"/>
          <S t="4000" d="2000" r="0"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
  <Period id="p1" start="PT6S" duration="PT4S">
    <BaseURL>p1/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="0" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    // Period 0: <S t="0" d="1000" r="-1"/> repeats up to next @t=4000 -> 4 segments (0,1000,2000,3000), plus 1 segment at 4000 = 5 segments.
    let mut action = {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    let mut fetched_urls = Vec::new();
    while action != DashAction::Finished {
        match action {
            DashAction::FetchInit { role, url: u } => {
                fetched_urls.push(u.path().to_owned());
                engine.note_init_fetched(role, &u);
            }
            DashAction::FetchSegment {
                role,
                url: u,
                number,
                ..
            } => {
                fetched_urls.push(u.path().to_owned());
                engine.note_segment_fetched(role, number).unwrap();
            }
            other => panic!("unexpected action in static multi-period MPD: {other:?}"),
        }
        action = engine.next_action().unwrap();
    }

    assert_eq!(
        fetched_urls,
        vec![
            "/vod/p0/init.mp4",
            "/vod/p0/seg_1_0.m4s",
            "/vod/p0/seg_2_1000.m4s",
            "/vod/p0/seg_3_2000.m4s",
            "/vod/p0/seg_4_3000.m4s",
            "/vod/p0/seg_5_4000.m4s",
            "/vod/p1/init.mp4",
            "/vod/p1/seg_1.m4s",
            "/vod/p1/seg_2.m4s",
        ]
    );
}

#[test]
fn dash_segment_timeline_enforces_cumulative_budget_checked_arithmetic_and_o1_dynamic_clipping() {
    let url = Url::parse("http://127.0.0.1:8000/dash/manifest.mpd").unwrap();

    // 1. Multi-entry cumulative overflow (10 <S> entries x 1,001 segments = 10,010 > 4,096 budget).
    let mut ten_entries = String::new();
    for i in 0..10u64 {
        let t = i * 1_001_000;
        ten_entries.push_str(&format!("<S t=\"{t}\" d=\"1000\" r=\"1000\"/>\n"));
    }
    let multi_entry_mpd = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10010S">
  <Period id="0" duration="PT10010S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          {ten_entries}
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
    );
    let mut eng1 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let err1 = eng1
        .schedule_manifest_at(&url, &multi_entry_mpd, 0)
        .unwrap_err();
    assert!(
        matches!(
            err1,
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ),
        "expected ManifestBudgetExceeded, got {err1:?}"
    );

    // Cross-AdaptationSet cumulative budget (Video 2,500 + Audio 2,500 = 5,000 > 4,096).
    let cross_aset_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT2500S">
  <Period id="0" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="v_init.mp4" media="v_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="2499"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="a_init.mp4" media="a_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="2499"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a0" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let mut eng_cross = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        eng_cross
            .schedule_manifest_at(&url, cross_aset_mpd, 0)
            .unwrap_err(),
        DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS
        }
    ));

    // 2. Negative `@r` (`r="-1"`) exceeding budget on huge static Period -> explicit ManifestBudgetExceeded!
    let huge_neg_r_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10000S">
  <Period id="0" duration="PT10000S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let mut eng2 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        eng2.schedule_manifest_at(&url, huge_neg_r_mpd, 0)
            .unwrap_err(),
        DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS
        }
    ));

    // Negative `@r` (`r="-1"`) in dynamic MPD after 10 hours uptime with `timeShiftBufferDepth="PT10S"` clips in O(1)!
    let ast_ms = parse_rfc3339_ms("2026-01-01T00:00:00Z").unwrap();
    let dyn_neg_r_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="2000" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let mut eng_dyn_neg = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let act = {
        eng_dyn_neg
            .schedule_manifest_at(&url, dyn_neg_r_mpd, ast_ms + 36_000_000)
            .unwrap();
        eng_dyn_neg.next_action().unwrap()
    };
    assert!(matches!(act, DashAction::FetchInit { .. }));
    eng_dyn_neg.note_init_fetched(
        DashTrackRole::Primary,
        &Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap(),
    );
    // 10 hours / 2s = 18,000 segments; initial live sync picks last 2 (#17999, #18000)!
    assert!(matches!(
        eng_dyn_neg.next_action().unwrap(),
        DashAction::FetchSegment { number: 17_999, .. }
    ));
    assert!(matches!(
        eng_dyn_neg.next_action().unwrap(),
        DashAction::FetchSegment { number: 18_000, .. }
    ));

    // 3. Near-`u64::MAX` `@t` / `@d` / `startNumber` boundary arithmetic -> explicit error without panic or wrap!
    for overflow_s in [
        format!("<S t=\"{}\" d=\"100\" r=\"1\"/>", u64::MAX - 50),
        format!("<S t=\"0\" d=\"{}\" r=\"2\"/>", u64::MAX / 2 + 10),
        "<S t=\"0\" d=\"0\" r=\"1\"/>".to_owned(),
    ] {
        let overflow_mpd = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>{overflow_s}</SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        );
        let mut eng_ovf = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        assert!(matches!(
            eng_ovf
                .schedule_manifest_at(&url, &overflow_mpd, 0)
                .unwrap_err(),
            DashClientError::InvalidManifest(_)
        ));
    }

    // 4. Normal dynamic window refresh after hours of uptime (`r = 500_000`, `timeShiftBufferDepth = PT10S`) -> O(window) success!
    let uptime_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="2000" r="500000"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let mut eng_uptime = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let init_act = {
        eng_uptime
            .schedule_manifest_at(&url, uptime_mpd, 0)
            .unwrap();
        eng_uptime.next_action().unwrap()
    };
    assert!(matches!(init_act, DashAction::FetchInit { .. }));
    eng_uptime.note_init_fetched(
        DashTrackRole::Primary,
        &Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap(),
    );
    // Out of 500,001 total segments (1..=500,001), only the 5 segments in PT10S were expanded,
    // and live join selects the last 2 (#500,000 and #500,001)!
    assert_eq!(
        eng_uptime.next_action().unwrap(),
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/dash/seg_500000_999998000.m4s").unwrap(),
            number: 500_000,
            chunked: false,
        }
    );
    assert_eq!(
        eng_uptime.next_action().unwrap(),
        DashAction::FetchSegment {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/dash/seg_500001_1000000000.m4s").unwrap(),
            number: 500_001,
            chunked: false,
        }
    );
    assert!(matches!(
        eng_uptime.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
}

#[test]
fn static_mpd_layer_switch_enforces_same_cross_period_cumulative_budget() {
    let url = Url::parse("http://127.0.0.1:8000/dash/multi_period.mpd").unwrap();
    // Two 2500s Periods:
    // - `low`: 1250 x 2s segments per Period = 2500 total (<= 4096)
    // - `high`: 2500 x 1s segments per Period = 5000 total (> 4096)
    let mpd_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT5000S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S">
  <Period id="p0" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <Representation id="low" bandwidth="500000" width="640" height="360">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="p0_low_init.mp4" media="p0_low_$Number$.m4s"/>
      </Representation>
      <Representation id="high" bandwidth="2000000" width="1280" height="720">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="p0_high_init.mp4" media="p0_high_$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <Representation id="low" bandwidth="500000" width="640" height="360">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="p1_low_init.mp4" media="p1_low_$Number$.m4s"/>
      </Representation>
      <Representation id="high" bandwidth="2000000" width="1280" height="720">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="p1_high_init.mp4" media="p1_high_$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    // 1. Direct initial selection of `high` rejects with `ManifestBudgetExceeded { limit: 4096 }`.
    let mut direct_high = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("high".into()),
        Fmp4StreamDemuxConfig::default(),
    );
    let direct_err = direct_high
        .schedule_manifest_at(&url, mpd_xml, 0)
        .unwrap_err();
    assert!(
        matches!(
            direct_err,
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ),
        "expected ManifestBudgetExceeded on direct high selection, got {direct_err:?}"
    );

    // 2. Selecting `low` initially succeeds (2500 <= 4096), and switching to `high` via
    //    `set_preferred_layer` MUST fail with the identical `ManifestBudgetExceeded` error
    //    without replacing the current layer or action queue!
    let mut switch_eng = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Fmp4StreamDemuxConfig::default(),
    );
    let first_low = {
        switch_eng.schedule_manifest_at(&url, mpd_xml, 0).unwrap();
        switch_eng.next_action().unwrap()
    };
    assert_eq!(
        first_low,
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/dash/p0_low_init.mp4").unwrap(),
        }
    );

    let switch_err = switch_eng
        .set_preferred_layer(Some("high".into()))
        .unwrap_err();
    assert!(
        matches!(
            switch_err,
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ),
        "expected ManifestBudgetExceeded on switch to high, got {switch_err:?}"
    );
    // Active layer and queued `low` actions remain intact after rejected candidate plan.
    assert_eq!(switch_eng.preferred_layer.as_deref(), Some("low"));
    assert!(matches!(
        switch_eng.next_action().unwrap(),
        DashAction::FetchSegment {
            number: 1,
            ref url,
            ..
        } if url.as_str().ends_with("p0_low_1.m4s")
    ));
}

#[test]
fn multi_period_second_period_invalid_media_url_rejected_upfront_and_next_action_propagates_errors()
{
    let url = Url::parse("http://127.0.0.1:8000/dash/two_periods.mpd").unwrap();
    // Period 0 has valid URLs; Period 1 has an unparseable IPv6 host in `<BaseURL>`.
    let mpd_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
  <Period id="p0" duration="PT2S">
    <BaseURL>p0/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2S">
    <BaseURL>http://[::invalid_ipv6]/p1/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    // Upfront URL validation rejects Period 1's invalid `<BaseURL>` before mutating `manifest_url`!
    let err = engine
        .schedule_manifest_at(&url, mpd_xml, 0)
        .expect_err("Period 1 invalid BaseURL must be rejected upfront");
    assert!(
        matches!(err, DashClientError::Url(_)),
        "expected DashClientError::Url, got {err:?}"
    );
    assert!(engine.manifest_url().is_none());

    // Also verify `next_action()` propagates errors if Period 1 expansion exhausts `mpd_remaining_budget`.
    let valid_xml = mpd_xml.replace("http://[::invalid_ipv6]/p1/", "p1/");
    engine.schedule_manifest_at(&url, &valid_xml, 0).unwrap();
    let DashAction::FetchInit { role, url: init_u } = engine.next_action().unwrap() else {
        panic!("expected Period 0 FetchInit");
    };
    engine.note_init_fetched(role, &init_u);
    take_segment(&mut engine, "/dash/p0/seg_1.m4s");
    engine.mpd_remaining_budget = 0;
    assert!(matches!(
        engine.next_action(),
        Err(DashClientError::ManifestBudgetExceeded { .. })
    ));
}

#[test]
fn period_segment_template_hierarchy_inheritance_and_zero_based_or_late_track_period_origin() {
    let url = Url::parse("https://example.org/dash/manifest.mpd").unwrap();

    // 1. Issue #14: 3-level `<SegmentTemplate>` inheritance (`Period -> AdaptationSet -> Representation`).
    let inherited_mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="p0" duration="PT2S">
        <SegmentTemplate timescale="90000" startNumber="10" initialization="$RepresentationID$-init.mp4">
          <SegmentTimeline><S t="0" d="90000" r="1"/></SegmentTimeline>
        </SegmentTemplate>
        <AdaptationSet contentType="video">
          <SegmentTemplate media="$RepresentationID$-$Number$.m4s"/>
          <Representation id="low" bandwidth="500"/>
          <Representation id="high" bandwidth="2000">
            <SegmentTemplate timescale="1" startNumber="1">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e_inh = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e_inh.schedule_manifest_at(&url, inherited_mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: low_i } = e_inh.next_action().unwrap() else {
        panic!()
    };
    assert_eq!(low_i.path(), "/dash/low-init.mp4");
    e_inh.note_init_fetched(role, &low_i);
    take_segment(&mut e_inh, "/dash/low-10.m4s");
    // Switch to `high`, which overrides `timescale=1, startNumber=1` while inheriting `initialization` & `media`!
    assert!(e_inh.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchInit { role, url: high_i } = e_inh.next_action().unwrap() else {
        panic!()
    };
    assert_eq!(high_i.path(), "/dash/high-init.mp4");
    e_inh.note_init_fetched(role, &high_i);
    take_segment(&mut e_inh, "/dash/high-2.m4s");
    assert_eq!(e_inh.next_action().unwrap(), DashAction::Finished);

    // 2. Issue #18.1: 0-based `startNumber="1"` sliding window where `seg_0` ([0..2100ms)) evicted,
    //    leaving `startNumber="1"` with `<S t="2100" d="2000" r="1"/>` inside `<Period duration="PT6.1S">`:
    //    MUST stay 0-anchored (`origin = 0`, NOT `2100`), settling at `seg_2` (6100ms) and advancing to `p1`!
    let zero_based_slid = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT6.1S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s">
            <SegmentTimeline><S t="2100" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT6.1S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="2000" startNumber="0" media="p1-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    // A much longer first GOP can be evicted, too. The retained timeline
    // still reaches exactly the same Period boundary in both cases.
    for (first, duration) in [(2100, 2000), (4100, 1000)] {
        let mpd = zero_based_slid.replace(
            r#"<S t="2100" d="2000" r="1"/>"#,
            &format!(r#"<S t="{first}" d="{duration}" r="1"/>"#),
        );
        let mut e = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
            .with_require_complete(true);
        e.schedule_manifest_at(&url, &mpd, 5_500).unwrap();
        take_segment(&mut e, "/dash/p0-1.m4s");
        take_segment(&mut e, "/dash/p0-2.m4s");
        e.schedule_manifest_at(&url, &mpd, 8_500).unwrap();
        take_segment(&mut e, "/dash/p1-0.m4s");
        assert_eq!(e.active_period_id.as_deref(), Some("p1"));
    }

    // 3. Issue #18.2: Multi-AdaptationSet Period with late-starting Video (`t="4000" d="1000"`, `startNumber="1"`)
    //    and early Audio (`t="0" d="1000" r="5"`, `startNumber="1"`) inside `<Period duration="PT6S">`:
    //    Both share `origin = 0` so live join at `v-1` (`4000ms`) selects `a-5` (`4000ms`, NOT `a-1` `0ms`!),
    //    and `settled_through(6.0)` closes Video at `v-2` (`6000ms`) and advances to `p1`!
    let late_video_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT6S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="v0-$Number$.m4s">
            <SegmentTimeline><S t="4000" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="5"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT6S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="v1-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="a1-$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e_lv = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    e_lv.schedule_manifest_at(&url, late_video_mpd, 5_800)
        .unwrap();
    take_segment(&mut e_lv, "/dash/v0-1.m4s");
    take_segment(&mut e_lv, "/dash/a0-5.m4s");
    take_segment(&mut e_lv, "/dash/v0-2.m4s");
    take_segment(&mut e_lv, "/dash/a0-6.m4s");
    e_lv.schedule_manifest_at(&url, late_video_mpd, 7_500)
        .unwrap();
    take_segment(&mut e_lv, "/dash/v1-1.m4s");
    take_segment(&mut e_lv, "/dash/a1-1.m4s");
    assert_eq!(e_lv.active_period_id.as_deref(), Some("p1"));
}
