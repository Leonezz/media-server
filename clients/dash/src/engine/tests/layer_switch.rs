use super::*;

#[test]
fn preferred_layer_matches_ids_across_sets_before_any_base_url_alias() {
    let url = Url::parse("https://example.org/vod.mpd").unwrap();
    let mpd = r#"<MPD profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT3S">
      <Period><SegmentTemplate duration="1" media="$RepresentationID$-$Number$.m4s"/>
        <AdaptationSet contentType="video"><Representation id="legacy" bandwidth="100"/></AdaptationSet>
        <AdaptationSet contentType="video"><Representation id="other" bandwidth="300">
          <BaseURL>players/main/</BaseURL>
        </Representation></AdaptationSet>
        <AdaptationSet contentType="video"><Representation id="main" bandwidth="200"/></AdaptationSet>
      </Period></MPD>"#;
    for alias in ["players/main/", "layers/main/", "main"] {
        let xml = mpd.replace("players/main/", alias);
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("main".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine.schedule_manifest_at(&url, &xml, 0).unwrap();
        take_segment(&mut engine, "/main-1.m4s");
        assert!(engine.set_preferred_layer(None).unwrap());
        take_segment(&mut engine, "/legacy-2.m4s");
        assert!(engine.set_preferred_layer(Some("main".into())).unwrap());
        take_segment(&mut engine, "/main-3.m4s");
        assert_eq!(engine.next_action().unwrap(), DashAction::Finished);
    }
}

#[test]
fn preferred_layer_only_matches_complete_layer_path_segments() {
    let url = Url::parse("https://example.org/vod.mpd").unwrap();
    for (base, expected) in [
        ("players/main/", "/legacy-1.m4s"),
        ("layers/mainland/", "/legacy-1.m4s"),
        ("https://layers/main/", "/legacy-1.m4s"),
        ("//layers/main/", "/legacy-1.m4s"),
        ("other/?next=/layers/main/", "/legacy-1.m4s"),
        ("other/#/layers/main/", "/legacy-1.m4s"),
        ("main", "/other-1.m4s"),
        ("layers/main/", "/layers/main/other-1.m4s"),
        (
            "https://cdn.example.org/live/layers/main/instances/2/",
            "/live/layers/main/instances/2/other-1.m4s",
        ),
    ] {
        let xml = format!(
            r#"<MPD profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT1S">
              <Period><SegmentTemplate duration="1" media="$RepresentationID$-$Number$.m4s"/>
                <AdaptationSet contentType="video"><Representation id="legacy" bandwidth="100"/></AdaptationSet>
                <AdaptationSet contentType="video"><Representation id="other" bandwidth="300">
                  <BaseURL>{base}</BaseURL>
                </Representation></AdaptationSet>
              </Period></MPD>"#
        );
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("main".into()),
            Default::default(),
        );
        engine.schedule_manifest_at(&url, &xml, 0).unwrap();
        take_segment(&mut engine, expected);
    }
}

#[test]
fn automatic_selection_skips_unsupported_templates_and_rejected_switches_keep_the_queue() {
    let url = Url::parse("https://example.org/vod.mpd").unwrap();
    let xml = r#"<MPD profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period>
        <AdaptationSet contentType="video">
          <Representation id="file" bandwidth="500"><BaseURL>file.mp4</BaseURL></Representation>
          <Representation id="one" bandwidth="400"><SegmentTemplate media="one.m4s"/></Representation>
        </AdaptationSet>
        <AdaptationSet contentType="video">
          <SegmentTemplate duration="1"/>
          <Representation id="missing" bandwidth="300"/>
          <Representation id="main" bandwidth="200"><SegmentTemplate media="main-$Number$.m4s"/></Representation>
        </AdaptationSet>
      </Period></MPD>"#;
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine.schedule_manifest_at(&url, xml, 0).unwrap();
    take_segment(&mut engine, "/main-1.m4s");
    let queue = engine.queue.clone();
    for (id, code) in [
        ("file", "dash.missing_template"),
        ("one", "dash.unsupported_single_segment"),
        ("missing", "dash.missing_media_url"),
    ] {
        let error = engine.set_preferred_layer(Some(id.into())).unwrap_err();
        assert_eq!(error.diagnostic().unwrap().code(), code);
        assert_eq!(engine.queue, queue);
        assert!(engine.preferred_layer.is_none());
    }
    take_segment(&mut engine, "/main-2.m4s");
    assert_eq!(engine.next_action().unwrap(), DashAction::Finished);
}

#[test]
fn an_untimed_live_window_can_wait_but_cannot_finish_as_empty_static_media() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let xml = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0"><AdaptationSet contentType="video">
        <Representation id="zero" bandwidth="200"><SegmentTemplate duration="0" media="zero-$Number$.m4s"/></Representation>
        <Representation id="main" bandwidth="100"><SegmentTemplate media="v-$Number$.m4s"/></Representation>
      </AdaptationSet></Period></MPD>"#;
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine.schedule_manifest_at(&url, xml, 0).unwrap();
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    let final_mpd = xml.replace(
        r#"type="dynamic""#,
        r#"type="static" mediaPresentationDuration="PT1S""#,
    );
    assert!(matches!(
        engine.schedule_manifest_at(&url, &final_mpd, 0),
        Err(DashClientError::UnsupportedSingleSegment)
    ));
    assert!(!engine.static_seen);
    let published = final_mpd.replace(r#"media="v-"#, r#"duration="1" media="v-"#);
    engine.schedule_manifest_at(&url, &published, 0).unwrap();
    take_segment(&mut engine, "/v-1.m4s");
    assert_eq!(engine.next_action().unwrap(), DashAction::Finished);
}

#[test]
fn sequence_timing_is_checked_on_the_effective_layer_before_any_requests() {
    use dash_formats::errors::DashFormatError;

    let url = Url::parse("https://example.org/vod.mpd").unwrap();
    for (timing, name) in [
        (r#"duration="2" k="2"/>"#, "SegmentTemplate@k"),
        (
            r#"duration="2" k="1" endSubNumber="0"/>"#,
            "SegmentTemplate@endSubNumber",
        ),
        (
            r#"duration="2" endNumber="3"/>"#,
            "SegmentTemplate@endNumber",
        ),
        (
            r#"><SegmentTimeline><S d="2" k="2"/></SegmentTimeline></SegmentTemplate>"#,
            "S@k",
        ),
        (
            r#"><SegmentTimeline><S d="2" n="3"/></SegmentTimeline></SegmentTemplate>"#,
            "S@n",
        ),
        (
            r#"><SegmentTimeline><Pattern id="7"><P d="2"/></Pattern><S p="7" pE="0"/></SegmentTimeline></SegmentTemplate>"#,
            "S@p",
        ),
        (
            r#"><SegmentTimeline><Pattern id="7"><P d="1" r="1"/></Pattern><S ssp="7"/></SegmentTimeline></SegmentTemplate>"#,
            "S@ssp",
        ),
    ] {
        let xml = format!(
            r#"<MPD profiles="p" minBufferTime="PT1S" mediaPresentationDuration="PT4S">
          <Period><SegmentTemplate media="$RepresentationID$-$Number$.m4s"/>
            <AdaptationSet contentType="video">
              <Representation id="low" bandwidth="100"><SegmentTemplate duration="1" k="1"/></Representation>
              <Representation id="high" bandwidth="200"><SegmentTemplate {timing}</Representation>
            </AdaptationSet>
          </Period></MPD>"#
        );
        let mut explicit = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("high".into()),
            Default::default(),
        )
        .with_require_complete(true);
        let error = explicit.schedule_manifest_at(&url, &xml, 0).unwrap_err();
        assert!(matches!(error, DashClientError::DashFormat(_)));
        let attribute = format!("{}=\"", name.split_once('@').unwrap().1);
        let start = xml.rfind(&attribute).unwrap() + attribute.len();
        assert!(
            matches!(
                yams_diagnostics::find_source::<DashFormatError>(&error),
                Some(DashFormatError::UnsupportedTimelineAttribute { name: field, byte_offset })
                    if *field == name && *byte_offset == Some(start)
            ),
            "{error:?}"
        );
        assert!(explicit.queue.is_empty() && explicit.last_mpd.is_none());

        for preferred in [None, Some("low".into())] {
            let mut e = DashPullEngine::new(
                DashPullMode::StandardSegments,
                preferred,
                Default::default(),
            )
            .with_require_complete(true);
            e.schedule_manifest_at(&url, &xml, 0).unwrap();
            take_segment(&mut e, "/low-1.m4s");
            let retained = e.queue.clone();
            assert!(matches!(
                e.set_preferred_layer(Some("high".into())),
                Err(DashClientError::DashFormat(_))
            ));
            assert_eq!(e.queue, retained);
            for n in 2..=4 {
                take_segment(&mut e, &format!("/low-{n}.m4s"));
            }
            assert_eq!(e.next_action().unwrap(), DashAction::Finished);
        }
    }
}

#[test]
fn auto_selection_checks_inherited_timing_across_sets_and_reload() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let xml = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0"><SegmentTemplate media="$RepresentationID$-$Number$.m4s">
        <SegmentTimeline><S d="2" k="2"/></SegmentTimeline>
      </SegmentTemplate>
      <AdaptationSet contentType="video"><Representation id="ssr" bandwidth="500"/></AdaptationSet>
      <AdaptationSet contentType="video">
        <Representation id="another-ssr" bandwidth="400"/>
        <Representation id="main" bandwidth="300">
          <SegmentTemplate><SegmentTimeline><S d="1" r="1"/></SegmentTimeline></SegmentTemplate>
        </Representation>
      </AdaptationSet>
      <AdaptationSet contentType="audio">
        <Representation id="ssr-audio" bandwidth="150"/>
        <Representation id="audio" bandwidth="100">
          <SegmentTemplate><SegmentTimeline><S d="1" r="1"/></SegmentTimeline></SegmentTemplate>
        </Representation>
      </AdaptationSet>
      </Period></MPD>"#;
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine.schedule_manifest_at(&url, xml, 2500).unwrap();
    take_segment(&mut engine, "/main-1.m4s");
    take_segment(&mut engine, "/audio-1.m4s");
    let next = xml.replace(r#"r="1""#, r#"r="2""#);
    engine.schedule_manifest_at(&url, &next, 3500).unwrap();
    for n in 2..=3 {
        take_segment(&mut engine, &format!("/main-{n}.m4s"));
        take_segment(&mut engine, &format!("/audio-{n}.m4s"));
    }
    assert_eq!(engine.segments_skipped(), 0);
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
}

#[test]
fn explicit_unit_sequence_overrides_inherited_size_without_hiding_an_unsupported_video() {
    let url = Url::parse("https://example.org/vod.mpd").unwrap();
    let xml = r#"<MPD profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
        <Period><SegmentTemplate duration="1" media="$RepresentationID$-$Number$.m4s"/>
          <AdaptationSet contentType="video"><SegmentTemplate k="2"/>
            <Representation id="ssr" bandwidth="200"/>
            <Representation id="plain" bandwidth="100"><SegmentTemplate k="1"/></Representation>
          </AdaptationSet>
          <AdaptationSet contentType="audio"><Representation id="audio" bandwidth="100"/></AdaptationSet>
        </Period></MPD>"#;
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    let unavailable = xml.replace(r#"<SegmentTemplate k="1"/>"#, "");
    assert!(matches!(
        engine.schedule_manifest_at(&url, &unavailable, 0),
        Err(DashClientError::DashFormat(_))
    ));
    assert!(engine.queue.is_empty());
    engine.schedule_manifest_at(&url, xml, 0).unwrap();
    take_segment(&mut engine, "/plain-1.m4s");
    take_segment(&mut engine, "/audio-1.m4s");
}

#[test]
fn a_live_candidate_is_rechecked_against_the_reloaded_manifest() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate media="low-$Number$.m4s" initialization="low.mp4">
            <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate media="high-$Number$.m4s" startNumber="1">
            <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
    </MPD>"#;
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let invalid = mpd.replace("high-$Number$", "http://[/PRIVATE/$Number$");
    // There is no fallback to report if the retained queue cannot be rebuilt.
    let mut broken = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    broken.schedule_manifest_at(&url, mpd, 2500).unwrap();
    assert!(broken.set_preferred_layer(Some("high".into())).unwrap());
    let both_invalid = invalid.replace("low-", "http://[/");
    assert!(matches!(
        broken.schedule_manifest_at(&url, &both_invalid, 2600),
        Err(DashClientError::Url(_))
    ));
    assert!(!logs.contents().contains("segmented.layer_fallback"));

    for stale in [
        invalid,
        mpd.replace(
            r#"startNumber="1">
            <SegmentTimeline><S t="0" d="1" r="1"/>"#,
            r#"startNumber="1"><SegmentTimeline><S t="0" d="2" k="2"/>"#,
        ),
        mpd.replace(
            r#"startNumber="1">
            <SegmentTimeline><S t="0" d="1" r="1"/>"#,
            r#"startNumber="5"><SegmentTimeline><S t="4" d="1" r="1"/>"#,
        ),
        mpd.replace(
            r#"startNumber="1">
            <SegmentTimeline><S t="0" d="1" r="1"/>"#,
            r#"startNumber="1"><SegmentTimeline><S t="0" d="1"/>"#,
        ),
    ] {
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        e.schedule_manifest_at(&url, mpd, 2500).unwrap();
        let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
            panic!()
        };
        e.note_init_fetched(role, &init);
        take_segment(&mut e, "/low-1.m4s");
        assert!(e.set_preferred_layer(Some("high".into())).unwrap());
        assert_eq!(
            e.next_action().unwrap(),
            DashAction::FetchManifest(url.clone())
        );
        e.schedule_manifest_at(&url, &stale, 2600).unwrap();
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        take_segment(&mut e, "/low-2.m4s");
        assert_eq!(e.segments_skipped(), 0);
    }
    let output = logs.contents();
    assert_eq!(
        output.matches("segmented.layer_fallback").count(),
        4,
        "{output}"
    );
    assert_eq!(output.matches("code=\"dash.missing_segment\"").count(), 2);
    assert!(
        output.contains("dash.unsupported_timeline_attribute"),
        "{output}"
    );
    assert!(output.contains("dash.refresh") && output.contains("dash.invalid_url"));
    assert!(!output.contains("PRIVATE"));
}

#[test]
fn a_layer_only_present_in_a_later_period_does_not_restart_current_initialization() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S">
      <Period id="p0" duration="PT2S"><AdaptationSet contentType="video">
        <SegmentTemplate duration="1" initialization="p0.mp4" media="p0-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
      </AdaptationSet></Period>
      <Period id="p1" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate duration="1" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url } = e.next_action().unwrap() else {
        panic!()
    };
    e.note_init_fetched(role, &url);
    take_segment(&mut e, "/p0-1.m4s");
    e.set_preferred_layer(Some("high".into())).unwrap();
    take_segment(&mut e, "/p0-2.m4s");
    take_segment(&mut e, "/high-1.m4s");
    assert_eq!(e.next_action().unwrap(), DashAction::Finished);
}

#[test]
fn candidate_must_cover_the_ordered_cursor_before_replacing_the_queue() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    for kind in ["dynamic", "static"] {
        let mpd = format!(
            r#"<MPD type="{kind}" profiles="live" minBufferTime="PT1S">
          <Period id="p0"><AdaptationSet contentType="video">
            <Representation id="low" bandwidth="100">
              <SegmentTemplate startNumber="1" media="low-$Number$.m4s">
                <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
            <Representation id="high" bandwidth="200">
              <SegmentTemplate startNumber="5" media="high-$Number$.m4s">
                <SegmentTimeline><S t="4" d="1" r="1"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet></Period>
        </MPD>"#
        );
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        e.schedule_manifest_at(&url, &mpd, 6500).unwrap();
        take_segment(&mut e, "/low-1.m4s");
        let queue = e.queue.clone();
        assert!(matches!(
            e.set_preferred_layer(Some("high".into())),
            Err(DashClientError::MissingSegment { number: 2 })
        ));
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        assert_eq!(e.queue, queue);
        take_segment(&mut e, "/low-2.m4s");
    }
}

#[test]
fn static_retry_rejects_candidate_without_media_and_preserves_pending_segment() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="on-demand" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" duration="PT3S">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate duration="1" media="low-$Number$.m4s"/>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate duration="1" startNumber="1"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    for ordered in [true, false] {
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        e.schedule_manifest_at(&url, mpd, 0).unwrap();
        take_segment(&mut e, "/low-1.m4s");
        // The ordinary switch and a switch during backoff share the same preflight.
        assert!(matches!(
            e.set_preferred_layer(Some("high".into())),
            Err(DashClientError::InvalidManifest(_))
        ));
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        assert!(matches!(
            e.next_action().unwrap(),
            DashAction::FetchSegment { number: 2, .. }
        ));
        e.schedule_missing_segment(DashTrackRole::Primary, 2)
            .unwrap();
        let retry = e.queue.clone();
        assert!(matches!(
            e.set_preferred_layer(Some("high".into())),
            Err(DashClientError::InvalidManifest(_))
        ));
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        assert_eq!(e.queue, retry);
        assert!(matches!(
            e.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));
        e.schedule_manifest_at(&url, mpd, 0).unwrap();
        take_segment(&mut e, "/low-2.m4s");
        take_segment(&mut e, "/low-3.m4s");
        assert_eq!(e.next_action().unwrap(), DashAction::Finished);
    }
}

#[test]
fn unanchored_timeline_preserves_base_t_across_layer_switch_and_sliding_start_number_keeps_pto() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();

    // 1. Unanchored `<S t="900000" d="90000" r="-1"/>` inside a `PT15S` Period (`first_t0 < dur_ticks`):
    //    `base_t` MUST be `900000` (NOT `0`), AND switching `low -> high` preserves `base_t = 900000`!
    let unanchored_15s = |start_num: u64, t0: u64| {
        format!(
            r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
              availabilityStartTime="1970-01-01T00:00:00Z">
              <Period id="p0" start="PT0S" duration="PT15S">
                <AdaptationSet contentType="video">
                  <SegmentTemplate timescale="90000" startNumber="{start_num}" media="$RepresentationID$-$Number$.m4s">
                    <SegmentTimeline><S t="{t0}" d="90000" r="-1"/></SegmentTimeline>
                  </SegmentTemplate>
                  <Representation id="low" bandwidth="100"/>
                  <Representation id="high" bandwidth="1000"/>
                </AdaptationSet>
              </Period>
            </MPD>"#
        )
    };
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e.schedule_manifest_at(&url, &unanchored_15s(1, 900_000), 2500)
        .unwrap();
    take_segment(&mut e, "/low-1.m4s");
    take_segment(&mut e, "/low-2.m4s");

    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(
        e.next_action().unwrap(),
        DashAction::FetchManifest(url.clone())
    );
    // Window slid to `startNumber=2, t=990000` while elapsed passed `first_t0`: pinned `base_t` stays `900000`!
    e.schedule_manifest_at(&url, &unanchored_15s(2, 990_000), 3500)
        .unwrap();
    take_segment(&mut e, "/high-3.m4s");

    // 2. Standard `pto = 0`-anchored sliding window (`startNumber = 12, t = 11000, d = 1000`) when
    //    client wall-clock `now_ms = 10_500` is slightly behind `first_t0`: `base_t` stays `0` (`pto`)!
    let slid_pto_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="12" media="v-$Number$.m4s">
            <SegmentTimeline><S t="11000" d="1000" r="-1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="500"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e2 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    e2.schedule_manifest_at(&url, slid_pto_mpd, 10_500).unwrap();
    assert!(matches!(
        e2.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    e2.schedule_manifest_at(&url, slid_pto_mpd, 12_500).unwrap();
    take_segment(&mut e2, "/v-12.m4s");
    assert!(matches!(
        e2.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
}

#[test]
fn multi_aset_live_join_aligns_audio_to_primary_pts_and_delayed_audio_startup() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();

    // 1. Fresh Ordered live startup: Primary joins at `v-1` (0.0s) when Audio has 0 segments;
    //    on next refresh Audio publishes `[a-1, a-2, a-3]` and MUST start at `a-1` (NOT `a-2`)!
    let mpd_a_empty = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="v-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a-$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mpd_a_ready = mpd_a_empty.replace(
        r#"media="a-$Number$.m4s"/>"#,
        r#"media="a-$Number$.m4s"><SegmentTimeline><S t="0" d="1000" r="2"/></SegmentTimeline></SegmentTemplate>"#,
    );
    let mut e1 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    e1.schedule_manifest_at(&url, mpd_a_empty, 0).unwrap();
    take_segment(&mut e1, "/v-1.m4s");
    take_segment(&mut e1, "/v-2.m4s");
    e1.schedule_manifest_at(&url, &mpd_a_ready, 0).unwrap();
    take_segment(&mut e1, "/a-1.m4s");
    take_segment(&mut e1, "/a-2.m4s");
    take_segment(&mut e1, "/a-3.m4s");

    // 2. Mid-stream live join at t = 20s with 1s Video (`v-1..=v-20` -> joins at `v-19` = 18.0s)
    //    and 4s Audio (`a-1..=a-5` -> MUST align to `a-5` [16..20s], NOT `a-4` [12..16s])!
    let asym_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="v-$Number$.m4s"/>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" duration="4000" startNumber="1" media="a-$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e2 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    e2.schedule_manifest_at(&url, asym_mpd, 20_500).unwrap();
    take_segment(&mut e2, "/v-19.m4s");
    take_segment(&mut e2, "/a-5.m4s");
    take_segment(&mut e2, "/v-20.m4s");

    // 3. Without AST, pre-announced p1 with video but no audio timeline
    //    does NOT prematurely close `p0` until `p1` audio also publishes!
    let no_ast_p1_half = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="v0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
      <Period id="p1">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="v1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a1-$Number$.m4s"/>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e3 = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    e3.schedule_manifest_at(&url, no_ast_p1_half, 0).unwrap();
    take_segment(&mut e3, "/v0-1.m4s");
    take_segment(&mut e3, "/a0-1.m4s");
    assert!(matches!(
        e3.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    assert_eq!(e3.active_period_id.as_deref(), Some("p0"));
}

#[test]
fn dynamic_set_preferred_layer_preflight_noop_and_retry_backoff_preservation() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let dyn_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="high" bandwidth="2000">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="v-high-init.mp4" media="v-high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="v-low-init.mp4" media="v-low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="bad" bandwidth="100">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="bad-init.mp4" media="http://[/$Number$.m4s">
              <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" initialization="a-init.mp4" media="a-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let mut e = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    e.schedule_manifest_at(&url, dyn_mpd, 0).unwrap();
    let DashAction::FetchInit {
        role: DashTrackRole::Primary,
        url: v_init,
    } = e.next_action().unwrap()
    else {
        panic!()
    };
    e.note_init_fetched(DashTrackRole::Primary, &v_init);

    // 1. Selecting `"high"` when `None` already resolved to `"high"` is a no-op: preserves
    //    `committed_init_url` AND queued `Audio` init + segments!
    let saved_queue = e.queue.clone();
    assert!(!e.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));
    assert_eq!(
        e.primary.schedule.committed_init_url.as_ref(),
        Some(&v_init)
    );
    assert_eq!(e.queue, saved_queue);

    // 2. Dynamic MPD preflight rejects invalid `"bad"` layer URL without mutating state or queue!
    assert!(matches!(
        e.set_preferred_layer(Some("bad".into())),
        Err(DashClientError::Url(_))
    ));
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));
    assert_eq!(
        e.primary.schedule.committed_init_url.as_ref(),
        Some(&v_init)
    );
    assert_eq!(e.queue, saved_queue);

    // 3. When `has_pending_retry()` is true and `WaitThenReload` was already popped (`queue` empty),
    //    switching to `"low"` enqueues `WaitThenReload` instead of a zero-delay `FetchManifest`!
    let DashAction::FetchInit {
        role: DashTrackRole::Audio,
        url: a_init,
    } = e.next_action().unwrap()
    else {
        panic!()
    };
    e.note_init_fetched(DashTrackRole::Audio, &a_init);
    let DashAction::FetchSegment {
        role: DashTrackRole::Primary,
        number: 1,
        ..
    } = e.next_action().unwrap()
    else {
        panic!()
    };
    e.schedule_missing_segment(DashTrackRole::Primary, 1)
        .unwrap();
    // Pop the WaitThenReload (as the driver does while sleeping).
    assert!(matches!(
        e.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
    assert!(e.queue.is_empty() && e.has_pending_retry());

    assert!(e.set_preferred_layer(Some("low".into())).unwrap());
    assert!(matches!(
        e.next_action().unwrap(),
        DashAction::WaitThenReload { delay, .. } if delay == MISSING_RETRY_DELAY
    ));
}

#[test]
fn switching_translates_segment_numbers_and_timescales() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();

    // 1. Different @startNumber (100 vs 1), @timescale (1000 vs 90000), and @presentationTimeOffset
    //    (2000 vs 360000) covering the exact same Period intervals [0, 1s), [1s, 2s), [2s, 3s):
    //    Ordered & Live both switch without MissingSegment, charge 0 skipped segments, and reset
    //    `declared_through` to the new representation so Ordered `finish_eof()` succeeds!
    let cross_scale_mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT3S">
      <Period id="p0" duration="PT3S">
        <AdaptationSet contentType="video" segmentAlignment="false">
          <Representation id="high_num" bandwidth="2000">
            <SegmentTemplate timescale="1000" startNumber="100" presentationTimeOffset="2000" media="hi-$Number$.m4s">
              <SegmentTimeline><S t="2000" d="1000" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="low_num" bandwidth="500">
            <SegmentTemplate timescale="90000" startNumber="1" presentationTimeOffset="360000" media="lo-$Number$.m4s">
              <SegmentTimeline><S t="360000" d="90000" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    for ordered in [true, false] {
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("high_num".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        e.schedule_manifest_at(&url, cross_scale_mpd, 0).unwrap();
        assert_eq!(e.primary.schedule.declared_through, Some(102));
        take_segment(&mut e, "/hi-100.m4s");

        // Switch down from `startNumber=100` (`declared_through=102`) to `startNumber=1`:
        assert!(e.set_preferred_layer(Some("low_num".into())).unwrap());
        assert_eq!(e.primary.schedule.declared_through, Some(3));
        assert_eq!(e.segments_skipped(), 0);
        take_segment(&mut e, "/lo-2.m4s");

        // Switch back up from `startNumber=1` to `startNumber=100` at media time 2.0s -> `hi-102`!
        assert!(e.set_preferred_layer(Some("high_num".into())).unwrap());
        assert_eq!(e.primary.schedule.declared_through, Some(102));
        assert_eq!(e.segments_skipped(), 0);
        take_segment(&mut e, "/hi-102.m4s");
        assert_eq!(e.next_action().unwrap(), DashAction::Finished);
        e.check_pending_segments().unwrap();
    }

    // 2. Unanchored timeline (`pto` omitted, `<S t="900000" d="90000"/>` at 90kHz) switching to
    //    `<S t="10000" d="1000"/>` at 1kHz scales `TrackExtent::origin` across timescales!
    let unanchored_cross_ts = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT10S">
        <AdaptationSet contentType="video">
          <Representation id="ts90k" bandwidth="500">
            <SegmentTemplate timescale="90000" startNumber="1" media="v90k-$Number$.m4s">
              <SegmentTimeline><S t="900000" d="90000" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="ts1k" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="10" media="v1k-$Number$.m4s">
              <SegmentTimeline><S t="10000" d="1000" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut eu = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("ts90k".into()),
        Default::default(),
    )
    .with_require_complete(true);
    eu.schedule_manifest_at(&url, unanchored_cross_ts, 3500)
        .unwrap();
    take_segment(&mut eu, "/v90k-2.m4s"); // [1.0s, 2.0s)
    assert!(eu.set_preferred_layer(Some("ts1k".into())).unwrap());
    assert_eq!(
        eu.next_action().unwrap(),
        DashAction::FetchManifest(url.clone())
    );
    let slid_cross_ts = unanchored_cross_ts.replace(
        r#"startNumber="10" media="v1k-$Number$.m4s">
              <SegmentTimeline><S t="10000" d="1000" r="2"/>"#,
        r#"startNumber="11" media="v1k-$Number$.m4s">
              <SegmentTimeline><S t="11000" d="1000" r="1"/>"#,
    );
    eu.schedule_manifest_at(&url, &slid_cross_ts, 3600).unwrap();
    take_segment(&mut eu, "/v1k-12.m4s"); // [2.0s, 3.0s)
    assert_eq!(eu.segments_skipped(), 0);
}

#[test]
fn live_switch_defers_empty_or_lagging_candidate_and_preserves_paired_audio_step() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();

    let layers = |low_repeat, high_repeat| {
        format!(
            r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" initialization="low.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="{low_repeat}"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" initialization="high.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="{high_repeat}"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#
        )
    };
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    ); // DeliveryPolicy::Live (`require_complete == false`)
    e.schedule_manifest_at(&url, &layers(1, 1), 2500).unwrap();
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.note_init_fetched(role, &init);
    take_segment(&mut e, "/low-1.m4s");

    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(
        e.next_action().unwrap(),
        DashAction::FetchManifest(url.clone())
    );

    // Reload returns `mpd_high_lagging`: `high` has 0 segments >= 1s while `low` has `low-2`!
    e.schedule_manifest_at(&url, &layers(1, 0), 2600).unwrap();
    assert_eq!(e.preferred_layer.as_deref(), Some("low"));
    take_segment(&mut e, "/low-2.m4s");
    assert!(matches!(
        e.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));

    // Both queues are now empty. This does not make the lagging high
    // representation a valid continuation or justify replacing the decoder.
    e.schedule_manifest_at(&url, &layers(1, 0), 3000).unwrap();
    assert_eq!(e.preferred_layer.as_deref(), Some("low"));
    assert!(matches!(
        e.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));

    // Only low advances. Keep using it until high reaches the *new* cursor.
    e.schedule_manifest_at(&url, &layers(2, 0), 3300).unwrap();
    take_segment(&mut e, "/low-3.m4s");
    e.schedule_manifest_at(&url, &layers(3, 3), 4100).unwrap();
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));
    let DashAction::FetchInit {
        role: DashTrackRole::Primary,
        url: hi_init,
    } = e.next_action().unwrap()
    else {
        panic!()
    };
    assert_eq!(hi_init.path(), "/high.mp4");
    e.note_init_fetched(DashTrackRole::Primary, &hi_init);
    take_segment(&mut e, "/high-4.m4s");
    assert_eq!(e.segments_skipped(), 0);

    // 2. Paired Audio preservation: after `v-low-1` finishes while `a-1` is still at the front of
    //    the queue ahead of `v-low-2`, `set_preferred_layer("high")` MUST NOT preempt `a-1`!
    let av_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" initialization="v-low.mp4" media="v-low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" initialization="v-high.mp4" media="v-high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1" startNumber="1" initialization="a.mp4" media="a-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="64"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut av = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    av.schedule_manifest_at(&url, av_mpd, 2500).unwrap();
    for _ in 0..2 {
        let DashAction::FetchInit { role, url: u } = av.next_action().unwrap() else {
            panic!()
        };
        av.note_init_fetched(role, &u);
    }
    take_segment(&mut av, "/v-low-1.m4s");
    // Now queue is `[FetchSegment(Audio, a-1), FetchSegment(Primary, v-low-2), FetchSegment(Audio, a-2)]`.
    assert!(av.set_preferred_layer(Some("high".into())).unwrap());
    // `a-1` MUST come BEFORE `FetchManifest`, which comes BEFORE `v-low-2`!
    take_segment(&mut av, "/a-1.m4s");
    assert_eq!(
        av.next_action().unwrap(),
        DashAction::FetchManifest(url.clone())
    );
    av.schedule_manifest_at(&url, av_mpd, 2600).unwrap();
    let DashAction::FetchInit {
        role: DashTrackRole::Primary,
        url: vh_init,
    } = av.next_action().unwrap()
    else {
        panic!()
    };
    assert_eq!(vh_init.path(), "/v-high.mp4");
    av.note_init_fetched(DashTrackRole::Primary, &vh_init);
    take_segment(&mut av, "/v-high-2.m4s");
    take_segment(&mut av, "/a-2.m4s");
}

#[test]
fn multi_period_transitions_keep_monotonic_presentation_clock() {
    let url = Url::parse("https://example.org/multi.mpd").unwrap();
    for (p0_pto, p1_pto, expected_p1_shift) in [
        (0u64, 0u64, 2_000_000_000i128),
        (5_000, 0, 7_000_000_000),
        (5_000, 7_000, 0),
    ] {
        let mpd = format!(
            r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT4S" minBufferTime="PT1S">
          <Period id="p0" start="PT0S" duration="PT2S">
            <AdaptationSet contentType="video">
              <SegmentTemplate timescale="1000" duration="2000" startNumber="1"
                presentationTimeOffset="{p0_pto}" initialization="p0.mp4" media="p0-$Number$.m4s"/>
              <Representation id="low" bandwidth="100"/>
            </AdaptationSet>
          </Period>
          <Period id="p1" start="PT2S" duration="PT2S">
            <AdaptationSet contentType="video">
              <SegmentTemplate timescale="1000" duration="2000" startNumber="1"
                presentationTimeOffset="{p1_pto}" initialization="p1.mp4" media="p1-$Number$.m4s"/>
              <Representation id="low" bandwidth="100"/>
            </AdaptationSet>
          </Period>
        </MPD>"#
        );
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        e.schedule_manifest_at(&url, &mpd, 0).unwrap();
        let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
            panic!()
        };
        e.note_init_fetched(role, &init);
        take_segment(&mut e, "/p0-1.m4s");
        let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
            panic!()
        };
        assert_eq!(init.path(), "/p1.mp4");
        e.note_init_fetched(role, &init);
        assert_eq!(
            e.primary.schedule.timestamp_shift_ns, expected_p1_shift,
            "p0_pto={p0_pto}, p1_pto={p1_pto}"
        );
    }
}

#[test]
fn select_layer_at_end_of_exhausted_non_final_period_carries_into_next_period() {
    let url = Url::parse("https://example.org/multi.mpd").unwrap();
    for kind in ["static", "dynamic"] {
        let mpd = format!(
            r#"<MPD type="{kind}" profiles="live" minBufferTime="PT1S">
          <Period id="p0" start="PT0S" duration="PT1S"><AdaptationSet contentType="video">
            <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p0-$Number$.m4s"/>
            <Representation id="low" bandwidth="100"/>
            <Representation id="high" bandwidth="200"/>
          </AdaptationSet></Period>
          <Period id="p1" start="PT1S" duration="PT1S"><AdaptationSet contentType="video">
            <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p1-$Number$.m4s"/>
            <Representation id="low" bandwidth="100"/>
            <Representation id="high" bandwidth="200"/>
          </AdaptationSet></Period>
        </MPD>"#
        );
        let mut e = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        );
        e.schedule_manifest_at(&url, &mpd, 0).unwrap();
        take_segment(&mut e, "/low-p0-1.m4s");
        // For dynamic MPD, mark period_complete so can_advance is true.
        if kind == "dynamic" {
            e.primary.schedule.period_complete = true;
        }
        e.set_preferred_layer(Some("high".into())).unwrap();
        take_segment(&mut e, "/high-p1-1.m4s");
    }
}

#[test]
fn after_primary_retries_on_skip_period_advance_and_explicit_duplicate_command() {
    let url = Url::parse("https://example.org/retry.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" duration="PT3S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1"
          initialization="$RepresentationID$.mp4" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.note_init_fetched(role, &init);
    take_segment(&mut e, "/low-1.m4s");

    // 1. Explicit duplicate SelectLayer("high") while AfterPrimary is pending retries immediately.
    e.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));

    // 2. Missing-segment skip in static best-effort mode retries AfterPrimary immediately.
    let mut e2 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    e2.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e2.next_action().unwrap() else {
        panic!()
    };
    e2.note_init_fetched(role, &init);
    take_segment(&mut e2, "/low-1.m4s");
    e2.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    // First 404 schedules retry; second 404 skips segment 2 and triggers retry_layer_after_progress.
    e2.schedule_missing_segment(DashTrackRole::Primary, 2)
        .unwrap();
    e2.schedule_missing_segment(DashTrackRole::Primary, 2)
        .unwrap();
    assert_eq!(e2.preferred_layer.as_deref(), Some("high"));

    // 3. Static Period advance in next_action() retries AfterPrimary onto Period 1.
    let multi_static = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT2S" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p0-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
      <Period id="p1" start="PT1S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p1-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut e3 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    e3.schedule_manifest_at(&url, multi_static, 0).unwrap();
    take_segment(&mut e3, "/low-p0-1.m4s");
    e3.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    take_segment(&mut e3, "/high-p1-1.m4s");
    assert_eq!(e3.preferred_layer.as_deref(), Some("high"));

    // 4. Dynamic missing-segment skip preserves WaitThenReload backoff while promoting AfterPrimary.
    let dyn_mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" minimumUpdatePeriod="PT0.5S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" duration="PT3S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut e4 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    e4.schedule_manifest_at(&url, dyn_mpd, 3_500).unwrap();
    take_segment(&mut e4, "/low-2.m4s");
    e4.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    e4.schedule_missing_segment(DashTrackRole::Primary, 3)
        .unwrap();
    e4.schedule_missing_segment(DashTrackRole::Primary, 3)
        .unwrap();
    match e4.next_action().unwrap() {
        DashAction::WaitThenReload { delay, .. } => {
            assert!(delay >= MISSING_RETRY_DELAY);
        }
        other => panic!("expected WaitThenReload backoff after dynamic skip, got {other:?}"),
    }
    let dyn_mpd_next = dyn_mpd.replace("PT3S", "PT4S");
    e4.schedule_manifest_at(&url, &dyn_mpd_next, 4_500).unwrap();
    take_segment(&mut e4, "/high-4.m4s");
    assert_eq!(e4.preferred_layer.as_deref(), Some("high"));

    // 5. Dynamic anonymous Period clean replacement ((0, None) -> (0, None), 0 skipped) retries
    //    AfterPrimary directly on the freshly fetched MPD without a redundant FetchManifest.
    let anon_1 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period start="PT0S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-a-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let anon_2 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period start="PT1S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-b-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut e5 = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    e5.schedule_manifest_at(&url, anon_1, 1_500).unwrap();
    take_segment(&mut e5, "/low-a-1.m4s");
    e5.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    e5.schedule_manifest_at(&url, anon_2, 2_500).unwrap();
    assert_eq!(e5.segments_skipped(), 0);
    take_segment(&mut e5, "/high-b-1.m4s");
    assert_eq!(e5.preferred_layer.as_deref(), Some("high"));
}

#[test]
fn no_continuation_on_unexhausted_period_preserves_remaining_segments_before_switching() {
    let url = Url::parse("https://example.org/multi.mpd").unwrap();

    // 1. Static multi-Period: high ends at 1s in p0 while low still has low-p0-2 queued.
    let static_mpd = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT2S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
      <Period id="p1" start="PT2S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p1-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut es = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    es.schedule_manifest_at(&url, static_mpd, 0).unwrap();
    take_segment(&mut es, "/low-p0-1.m4s");
    assert!(!es.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(es.preferred_layer.as_deref(), Some("low"));
    take_segment(&mut es, "/low-p0-2.m4s");
    take_segment(&mut es, "/high-p1-1.m4s");
    assert_eq!(es.preferred_layer.as_deref(), Some("high"));

    // 2. Dynamic multi-Period (both Live and Ordered): reload with AwaitManifest("high") while
    //    p0 is period_complete and p1 is present must NOT drop low-p0-2 when high lags at 1s.
    let dyn_initial = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT2S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
    </MPD>"#;
    let dyn_with_p1 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT2S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
      <Period id="p1" start="PT2S" duration="PT1S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
    </MPD>"#;
    for ordered in [false, true] {
        let mut ed = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        ed.schedule_manifest_at(&url, dyn_initial, 1_500).unwrap();
        take_segment(&mut ed, "/low-p0-1.m4s");
        ed.apply_layer_control(Some("high".into())).unwrap();
        assert_eq!(
            ed.next_action().unwrap(),
            DashAction::FetchManifest(url.clone())
        );
        ed.schedule_manifest_at(&url, dyn_with_p1, 3_500).unwrap();
        // low-p0-2 MUST still be delivered first; only after Period 0 finishes may Period 1 reload into high!
        take_segment(&mut ed, "/low-p0-2.m4s");
        assert_eq!(
            ed.next_action().unwrap(),
            DashAction::FetchManifest(url.clone())
        );
        ed.schedule_manifest_at(&url, dyn_with_p1, 3_600).unwrap();
        take_segment(&mut ed, "/high-p1-1.m4s");
        assert_eq!(ed.preferred_layer.as_deref(), Some("high"));
    }
}

#[test]
fn multi_period_incremental_audio_first_evicted_final_static_and_audio_skip_preserve_clock_and_switch()
 {
    let url = Url::parse("https://example.org/multi.mpd").unwrap();

    // 1. Incremental Period 1 where external Audio publishes <SegmentTimeline> before Video:
    //    Audio must inherit `period_presentation_anchor_ns` (+2s, NOT 0), and Video publishing
    //    later (with PTO=5000ms) aligns to that same +2s anchor (-3s shift).
    let p0_av = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" media="v-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="64"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT2S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" presentationTimeOffset="5000" startNumber="1" media="v-p1-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" startNumber="1" media="a-p1-$Number$.m4s">
            <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="64"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut ea = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    ea.schedule_manifest_at(&url, p0_av, 2_500).unwrap();
    take_segment(&mut ea, "/v-p0-1.m4s");
    take_segment(&mut ea, "/a-p0-1.m4s");
    take_segment(&mut ea, "/a-p1-1.m4s");
    assert_eq!(
        ea.audio.as_ref().unwrap().schedule.timestamp_shift_ns,
        2_000_000_000
    );
    let p1_video_published = p0_av.replace(
        r#"media="v-p1-$Number$.m4s"/>"#,
        r#"media="v-p1-$Number$.m4s"><SegmentTimeline><S t="5000" d="2000"/></SegmentTimeline></SegmentTemplate>"#,
    );
    ea.schedule_manifest_at(&url, &p1_video_published, 3_500)
        .unwrap();
    assert_eq!(ea.primary.schedule.timestamp_shift_ns, -3_000_000_000);
    take_segment(&mut ea, "/v-p1-1.m4s");

    // 2. Dynamic -> Static final reload where predecessor `p_old` was evicted (`[p_old, p0]` at
    //    `active_period_idx = 1` -> static `[p0, p1]` at `refresh.index = 0`) keeps `AfterPrimary`.
    let dyn_old_and_p0 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p_old" start="PT0S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-old-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
      <Period id="p0" start="PT1S" duration="PT2S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
    </MPD>"#;
    let final_static_p0_p1 = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT2S"><AdaptationSet contentType="video">
        <Representation id="low" bandwidth="100">
          <SegmentTemplate timescale="1000" startNumber="1" media="low-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
        <Representation id="high" bandwidth="200">
          <SegmentTemplate timescale="1000" startNumber="1" media="high-p0-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation>
      </AdaptationSet></Period>
      <Period id="p1" start="PT2S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p1-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut ef = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    ef.schedule_manifest_at(&url, dyn_old_and_p0, 2_500)
        .unwrap();
    assert_eq!(ef.active_period_idx, 1);
    take_segment(&mut ef, "/low-p0-1.m4s");
    ef.apply_layer_control(Some("high".into())).unwrap();
    assert_eq!(
        ef.next_action().unwrap(),
        DashAction::FetchManifest(url.clone())
    );
    ef.schedule_manifest_at(&url, final_static_p0_p1, 3_500)
        .unwrap();
    take_segment(&mut ef, "/low-p0-2.m4s");
    take_segment(&mut ef, "/high-p1-1.m4s");
    assert_eq!(ef.preferred_layer.as_deref(), Some("high"));

    // 3. Static multi-Period with external Audio: skipping trailing missing Audio segment in
    //    Period 0 advances into Period 1 and immediately retries `AfterPrimary("high")`.
    let static_av = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT2S" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT1S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p0-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
          <Representation id="high" bandwidth="200"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="a-p0-$Number$.m4s"/>
          <Representation id="a" bandwidth="64"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT1S" duration="PT1S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="$RepresentationID$-p1-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
          <Representation id="high" bandwidth="200"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" media="a-p1-$Number$.m4s"/>
          <Representation id="a" bandwidth="64"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut es = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    es.schedule_manifest_at(&url, static_av, 0).unwrap();
    take_segment(&mut es, "/low-p0-1.m4s");
    // Audio segment a-p0-1 is still queued; SelectLayer("high") defers as AfterPrimary("high").
    assert!(!es.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchSegment { role, number, .. } = es.next_action().unwrap() else {
        panic!()
    };
    assert_eq!(role, DashTrackRole::Audio);
    es.schedule_missing_segment(DashTrackRole::Audio, number)
        .unwrap();
    es.schedule_missing_segment(DashTrackRole::Audio, number)
        .unwrap();
    take_segment(&mut es, "/high-p1-1.m4s");
    take_segment(&mut es, "/a-p1-1.m4s");
    assert_eq!(es.preferred_layer.as_deref(), Some("high"));
}
