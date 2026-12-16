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
        mpd.replace(r#"startNumber="1""#, r#"startNumber="5""#),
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
