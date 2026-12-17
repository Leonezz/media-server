use super::*;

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
    for stale in [
        mpd.replace("high-$Number$", "http://[/$Number$"),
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
          <SegmentTemplate timescale="1000" startNumber="1" media="a-$Number$.m4s">
            <SegmentTimeline/>
          </SegmentTemplate>
          <Representation id="a" bandwidth="128"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mpd_a_ready = mpd_a_empty.replace(
        "<SegmentTimeline/>",
        r#"<SegmentTimeline><S t="0" d="1000" r="2"/></SegmentTimeline>"#,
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

    // 3. Without AST, pre-announced `p1` with video `<S>` but empty audio `<SegmentTimeline/>`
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
          <SegmentTemplate timescale="1000" startNumber="1" media="a1-$Number$.m4s">
            <SegmentTimeline/>
          </SegmentTemplate>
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
fn representation_switch_translates_media_time_across_start_number_timescale_pto_and_overlapping_gops()
 {
    use client_utils::tap::NoopTap;
    use mp4_adapter::live::FragmentMode;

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

    // 3. Non-aligned GOP boundaries (`low`: [0..200ms), [200..400ms); `high`: [0..100ms), [100..300ms), [300..500ms)):
    //    `SegmentContinuation::resume` via `MediaProgress` filters overlapping samples <= 150ms!
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

    let build_intra_segments = |ranges_ms: &[(u64, u64)]| -> (Bytes, Vec<Bytes>) {
        let max_end_ms = ranges_ms.iter().map(|&(_, e)| e).max().unwrap_or(0);
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 0,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame_traced(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
        let mut init = None;
        let mut frame_frags = Vec::new();
        let mut t = 0u64;
        while t < max_end_ms {
            for ch in mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(t * 1_000_000),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr.clone()],
                    },
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frame_frags.push(ch.bytes);
                }
            }
            t += 50;
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frame_frags.push(ch.bytes);
            }
        }
        let segs = ranges_ms
            .iter()
            .map(|&(start_ms, end_ms)| {
                let s_idx = (start_ms / 50) as usize;
                let e_idx = (end_ms / 50) as usize;
                let mut combined = Vec::new();
                for frag in &frame_frags[s_idx..e_idx] {
                    combined.extend_from_slice(frag);
                }
                Bytes::from(combined)
            })
            .collect();
        (init.unwrap(), segs)
    };

    // Build `low` ([0..200ms), [200..400ms)) and `high` ([0..100ms), [100..300ms), [300..500ms)).
    // Note: flush_traced emits the final fragment, so add a trailing flush trigger or separate mux per rep:
    let (low_init, low_segs) = build_intra_segments(&[(0, 200), (200, 400)]);
    let (high_init, high_segs) = build_intra_segments(&[(0, 100), (100, 300), (300, 500)]);
    // Verify low_segs[0] has frames at 0, 50, 100, 150ms (since frame at 200ms flushed 150ms!):
    assert!(!low_segs[0].is_empty() && !high_segs[1].is_empty());

    let overlap_mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.5S">
      <Period id="p0" duration="PT0.5S">
        <AdaptationSet contentType="video" segmentAlignment="false">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="low-init.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="10" initialization="high-init.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="100"/><S d="200" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let mut eo = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    eo.schedule_manifest_at(&url, overlap_mpd, 0).unwrap();
    let mut tap = NoopTap;
    let mut delivered = Vec::new();
    let now = Instant::now();

    // Fetch low-init + low-1 ([0..200ms): frames 0, 50, 100, 150ms).
    let DashAction::FetchInit { role, url: u } = eo.next_action().unwrap() else {
        panic!()
    };
    eo.track_input(role, false)
        .push(&low_init, now, &mut tap, &mut delivered)
        .unwrap();
    eo.note_init_fetched(role, &u);

    let DashAction::FetchSegment {
        role,
        url: seg_u,
        number,
        ..
    } = eo.next_action().unwrap()
    else {
        panic!()
    };
    assert_eq!(seg_u.path(), "/low-1.m4s");
    eo.track_input(role, false)
        .push(&low_segs[0], now, &mut tap, &mut delivered)
        .unwrap();
    eo.note_segment_fetched(role, number);

    // Switch to `high`: consumed_media_end is 200ms, so `high-10` [0..100ms) is skipped and
    // overlapping `high-11` [100..300ms) is selected, followed by `high-12` [300..500ms)!
    assert!(eo.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchInit { role, url: hi_u } = eo.next_action().unwrap() else {
        panic!()
    };
    assert_eq!(hi_u.path(), "/high-init.mp4");
    eo.track_input(role, false)
        .push(&high_init, now, &mut tap, &mut delivered)
        .unwrap();
    eo.note_init_fetched(role, &hi_u);

    for (expected_path, seg_idx) in [("/high-11.m4s", 1usize), ("/high-12.m4s", 2usize)] {
        let DashAction::FetchSegment {
            role,
            url: su,
            number,
            ..
        } = eo.next_action().unwrap()
        else {
            panic!()
        };
        assert_eq!(su.path(), expected_path);
        eo.track_input(role, false)
            .push(&high_segs[seg_idx], now, &mut tap, &mut delivered)
            .unwrap();
        eo.note_segment_fetched(role, number);
    }
    assert_eq!(eo.next_action().unwrap(), DashAction::Finished);
    eo.finish_eof().unwrap();

    // Verify strictly increasing video decode timestamps (100ms & 150ms from high-11 were deduplicated!).
    let video_dts_ms: Vec<u64> = delivered
        .iter()
        .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
        .map(|f| f.frame.get_decode_timestamp_ns() / 1_000_000)
        .collect();
    assert_eq!(
        video_dts_ms,
        vec![0, 50, 100, 150, 200, 250, 300, 350, 400, 450]
    );
}

#[test]
fn live_switch_defers_empty_or_lagging_candidate_and_preserves_paired_audio_step() {
    let url = Url::parse("https://example.org/live.mpd").unwrap();

    // 1. Live mode (`require_complete == false`): candidate `high` lags behind `low` (`high` only
    //    has [0..1s), while `low` has [0..2s) and `low-2` is playable). `try_pending_layer` MUST
    //    defer `high` and keep `low-2` playing, then switch once `high` publishes [2..3s)!
    let mpd_initial = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" initialization="low.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" initialization="high.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mpd_high_lagging = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" initialization="low.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" initialization="high.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mpd_high_caught_up = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" initialization="low.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" initialization="high.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="2"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    ); // DeliveryPolicy::Live (`require_complete == false`)
    e.schedule_manifest_at(&url, mpd_initial, 2500).unwrap();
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
    e.schedule_manifest_at(&url, mpd_high_lagging, 2600)
        .unwrap();
    assert_eq!(e.preferred_layer.as_deref(), Some("low"));
    take_segment(&mut e, "/low-2.m4s");
    assert!(matches!(
        e.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));

    // Next natural reload returns `mpd_high_caught_up`: deferred `high` switch now commits cleanly!
    e.schedule_manifest_at(&url, mpd_high_caught_up, 3600)
        .unwrap();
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
    take_segment(&mut e, "/high-3.m4s");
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
