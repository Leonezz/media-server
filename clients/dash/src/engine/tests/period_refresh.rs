//! Repeat a live MPD refresh with the same engine and acknowledge the scheduled prefix.
use super::*;

const AST: &str = r#"availabilityStartTime="1970-01-01T00:00:00Z""#;

fn engine(ordered: bool) -> DashPullEngine {
    DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_require_complete(ordered)
}

fn refresh(
    engine: &mut DashPullEngine,
    now_ms: i64,
    clock: &str,
    periods: &str,
) -> DashClientResult<()> {
    let mpd = format!(
        r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" {clock}>{periods}</MPD>"#
    );
    engine.schedule_manifest_at(
        &Url::parse("https://example.org/live.mpd").unwrap(),
        &mpd,
        now_ms,
    )
}

fn timeline_period(attrs: &str, prefix: &str, start_number: u64, entries: &str) -> String {
    format!(
        r#"<Period {attrs}>
          <AdaptationSet contentType="video">
            <SegmentTemplate timescale="1" startNumber="{start_number}" media="{prefix}-$Number$.m4s">
              <SegmentTimeline>{entries}</SegmentTimeline>
            </SegmentTemplate>
            <Representation id="v" bandwidth="500"/>
          </AdaptationSet>
        </Period>"#
    )
}

fn expect_reload(engine: &mut DashPullEngine) {
    assert!(matches!(
        engine.next_action().unwrap(),
        DashAction::WaitThenReload { .. }
    ));
}

#[test]
fn overlapping_window_preserves_anonymous_period_and_consumed_prefix() {
    for attrs in [r#"start="PT0S" duration="PT60S""#, r#"start="PT0S""#, ""] {
        let before = timeline_period(attrs, "s", 1, r#"<S t="0" d="1" r="1"/>"#);
        let after = timeline_period(attrs, "s", 2, r#"<S t="1" d="1" r="1"/>"#);
        for ordered in [true, false] {
            let mut e = engine(ordered);
            refresh(&mut e, 2500, AST, &before).unwrap();
            take_segment(&mut e, "/s-1.m4s");
            take_segment(&mut e, "/s-2.m4s");
            refresh(&mut e, 3500, AST, &after).unwrap();
            take_segment(&mut e, "/s-3.m4s");
            expect_reload(&mut e);
            assert_eq!(e.segments_skipped(), 0);
        }
    }
}

#[test]
fn adjacent_anonymous_periods_can_reuse_numbers_under_distinct_representation_bases() {
    let period = |base: &str| {
        timeline_period(r#"duration="PT2S""#, "s", 1, r#"<S t="0" d="1" r="1"/>"#).replace(
            r#"bandwidth="500"/>"#,
            &format!(r#"bandwidth="500"><BaseURL>{base}/</BaseURL></Representation>"#),
        )
    };
    let first = period("first");
    let next = period("next");
    let mut e = engine(true);
    refresh(&mut e, 1500, AST, &format!("{first}{next}")).unwrap();
    take_segment(&mut e, "/first/s-1.m4s");
    take_segment(&mut e, "/first/s-2.m4s");
    refresh(&mut e, 2500, AST, &next).unwrap();
    take_segment(&mut e, "/next/s-1.m4s");
    take_segment(&mut e, "/next/s-2.m4s");
}

#[test]
fn fixed_period_without_ast_waits_for_publication_then_finishes_before_successor() {
    for duration in [1, 2] {
        let first = format!(
            r#"<Period id="p0" start="PT0S" duration="PT{duration}S">
              <AdaptationSet contentType="video">
                <SegmentTemplate timescale="1" duration="1" media="p0-$Number$.m4s"/>
                <Representation id="v" bandwidth="500"/>
              </AdaptationSet>
            </Period>"#
        );
        let second = format!(r#"id="p1" start="PT{duration}S""#);
        let announced = timeline_period(&second, "p1", 1, "");
        let published = timeline_period(&second, "p1", 1, r#"<S t="0" d="1" r="1"/>"#);
        let mut e = engine(true);
        refresh(&mut e, 1500, "", &format!("{first}{announced}")).unwrap();
        take_segment(&mut e, "/p0-1.m4s");
        expect_reload(&mut e);
        refresh(&mut e, 4500, "", &format!("{first}{published}")).unwrap();
        if duration == 2 {
            take_segment(&mut e, "/p0-2.m4s");
        }
        take_segment(&mut e, "/p1-1.m4s");
        take_segment(&mut e, "/p1-2.m4s");
        expect_reload(&mut e);
    }
}

#[test]
fn an_unselected_representation_does_not_close_the_current_period_without_ast() {
    let mpd = r#"<Period id="p0" start="PT0S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate duration="1" media="p0-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT2S">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate media="low-$Number$.m4s"><SegmentTimeline/></SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>"#;
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".to_string()),
        Default::default(),
    )
    .with_require_complete(true);
    refresh(&mut e, 1500, "", mpd).unwrap();
    take_segment(&mut e, "/p0-1.m4s");
    expect_reload(&mut e);
    let published = mpd.replace(
        "<SegmentTimeline/>",
        r#"<SegmentTimeline><S t="0" d="1"/></SegmentTimeline>"#,
    );
    refresh(&mut e, 3500, "", &published).unwrap();
    take_segment(&mut e, "/p0-2.m4s");
    take_segment(&mut e, "/low-1.m4s");
}

#[test]
fn open_repeat_keeps_its_anchor_when_elapsed_time_passes_first_timestamp() {
    let period = timeline_period(
        r#"id="p0" start="PT0S""#,
        "u",
        1,
        r#"<S t="10" d="1" r="-1"/>"#,
    );
    let mut e = engine(true);
    for (now, numbers) in [
        (2500, 1..=2),
        (9500, 3..=9),
        (10_500, 10..=10),
        (11_500, 11..=11),
    ] {
        refresh(&mut e, now, AST, &period).unwrap();
        for n in numbers {
            take_segment(&mut e, &format!("/u-{n}.m4s"));
        }
        expect_reload(&mut e);
    }
}

#[test]
fn sliding_open_repeat_preserves_the_period_origin_not_the_new_window_start() {
    let attrs = r#"id="p0" start="PT0S""#;
    let before = timeline_period(attrs, "s", 1, r#"<S t="10" d="1" r="-1"/>"#);
    let after = timeline_period(attrs, "s", 2, r#"<S t="11" d="1" r="-1"/>"#);
    let mut e = engine(true);
    refresh(&mut e, 2500, AST, &before).unwrap();
    take_segment(&mut e, "/s-1.m4s");
    take_segment(&mut e, "/s-2.m4s");
    refresh(&mut e, 3500, AST, &after).unwrap();
    take_segment(&mut e, "/s-3.m4s");
    expect_reload(&mut e);
}

#[test]
fn bounded_open_repeat_is_settled_once_without_an_extra_unpublished_segment() {
    let before = timeline_period(
        r#"id="p0" start="PT0S" duration="PT10S""#,
        "p0",
        1,
        r#"<S t="0" d="1" r="-1"/>"#,
    );
    let after = timeline_period(r#"id="p1" start="PT10S""#, "p1", 1, r#"<S t="0" d="1"/>"#);
    let mut e = engine(false);
    refresh(&mut e, 2500, AST, &before).unwrap();
    take_segment(&mut e, "/p0-1.m4s");
    take_segment(&mut e, "/p0-2.m4s");
    refresh(&mut e, 11_500, AST, &after).unwrap();
    assert_eq!(e.segments_skipped(), 8);
    take_segment(&mut e, "/p1-1.m4s");
}

#[test]
fn evicting_open_timeline_uses_successor_start_to_settle_the_unseen_tail() {
    let after = timeline_period(
        r#"id="p1" start="PT10S""#,
        "p1",
        1,
        r#"<S t="0" d="1" r="1"/>"#,
    );
    for repeats in [-1, 1] {
        let before = timeline_period(
            r#"id="p0" start="PT0S""#,
            "p0",
            1,
            &format!(r#"<S t="0" d="1" r="{repeats}"/>"#),
        );
        for ordered in [true, false] {
            let mut e = engine(ordered);
            refresh(&mut e, 2500, AST, &before).unwrap();
            take_segment(&mut e, "/p0-1.m4s");
            take_segment(&mut e, "/p0-2.m4s");
            let result = refresh(&mut e, 12_500, AST, &after);
            if ordered {
                assert!(matches!(
                    result,
                    Err(DashClientError::MissingSegment { number: 3 })
                ));
            } else {
                result.unwrap();
                // Only an open repeat declares the exact spacing of the unseen tail.
                let skipped = e.segments_skipped();
                if repeats == -1 {
                    assert_eq!(skipped, 8);
                } else {
                    assert!(skipped >= 1);
                }
                assert!(e.primary.schedule.awaiting_video_keyframe);
                take_segment(&mut e, "/p1-1.m4s");
                refresh(&mut e, 12_500, AST, &after).unwrap();
                take_segment(&mut e, "/p1-2.m4s");
                assert_eq!(e.segments_skipped(), skipped);
            }
        }
    }
}

#[test]
fn a_complete_aac_frame_or_more_is_not_treated_as_subframe_rounding() {
    // 1.024 s contains 48 AAC-LC frames at 48 kHz. Both one and two frames fit in 50 ms.
    for remaining in [2048, 1024] {
        let first = 49152 - remaining;
        let periods = |tail: &str| {
            format!(
                r#"<Period id="p0" start="PT0S" duration="PT1.024S">
              <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate timescale="48000" media="a0-$Number$.m4s">
                  <SegmentTimeline><S t="0" d="{first}"/>{tail}</SegmentTimeline>
                </SegmentTemplate>
                <Representation id="a" bandwidth="128000" codecs="mp4a.40.2" audioSamplingRate="48000"/>
              </AdaptationSet>
            </Period>
            <Period id="p1" start="PT1.024S">
              <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate timescale="48000" duration="49152" media="a1-$Number$.m4s"/>
                <Representation id="a" bandwidth="128000" codecs="mp4a.40.2" audioSamplingRate="48000"/>
              </AdaptationSet>
            </Period>"#
            )
        };
        let mut e = engine(true);
        refresh(&mut e, 1000, AST, &periods("")).unwrap();
        take_segment(&mut e, "/a0-1.m4s");
        refresh(&mut e, 1050, AST, &periods("")).unwrap();
        expect_reload(&mut e);
        let complete = periods(&format!(r#"<S d="{remaining}"/>"#));
        refresh(&mut e, 1100, AST, &complete).unwrap();
        take_segment(&mut e, "/a0-2.m4s");
        refresh(&mut e, 2100, AST, &complete).unwrap();
        take_segment(&mut e, "/a1-1.m4s");
        assert_eq!(e.segments_skipped(), 0);
    }
}

#[test]
fn anonymous_multi_period_sliding_window_never_matches_active_period_to_newly_appended_period() {
    // All Periods lack `@id` and `@start`, and share identical `media="seg-$Number$.m4s"`!
    let p0_done = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="2"/>"#);
    let p1_part = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="1"/>"#);
    let p1_full = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="2"/>"#);
    let p2_init = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="0"/>"#);

    let mut e = engine(true);
    let p1_empty = timeline_period(r#"duration="PT3S""#, "seg", 1, "");
    // Join P0 at t = 2.5s (`idx = 0`), then advance to P1 (`idx = 1`) at t = 4.5s and consume P1's 1..=2.
    refresh(&mut e, 2500, AST, &format!("{p0_done}{p1_empty}")).unwrap();
    for n in [2, 3] {
        take_segment(&mut e, &format!("/seg-{n}.m4s"));
    }
    refresh(&mut e, 4500, AST, &format!("{p0_done}{p1_part}")).unwrap();
    take_segment(&mut e, "/seg-1.m4s");
    take_segment(&mut e, "/seg-2.m4s");
    assert_eq!(e.active_period_idx, 1);

    // Now P0 slides out leaving [P1, P2] (where P2's MPD-relative offset is 3.0s, equal to P1's old MPD-relative offset!).
    // P1 MUST match `idx = 0` (NOT P2 at `idx = 1`), deliver P1's seg-3, and THEN enter P2 for seg-1!
    refresh(&mut e, 6500, AST, &format!("{p1_full}{p2_init}")).unwrap();
    assert_eq!(e.active_period_idx, 0);
    take_segment(&mut e, "/seg-3.m4s");
    take_segment(&mut e, "/seg-1.m4s");
    assert_eq!(e.active_period_idx, 1);
    assert_eq!(e.segments_skipped(), 0);
}

#[test]
fn anonymous_periods_without_start_or_duration_never_rewind_to_period_zero_on_switch_or_reload() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let static_mpd = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S">
      <Period>
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" media="p0-low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" media="p0-high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
      <Period>
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="100">
            <SegmentTemplate timescale="1" startNumber="1" media="p1-low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="500">
            <SegmentTemplate timescale="1" startNumber="1" media="p1-high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e.schedule_manifest_at(&url, static_mpd, 0).unwrap();
    take_segment(&mut e, "/p0-low-1.m4s");
    take_segment(&mut e, "/p1-low-1.m4s");
    assert_eq!(e.active_period_idx, 1);

    // Static switch while on Period 1 (`idx = 1`) must NOT rewind `active_period_idx` back to 0!
    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    assert_eq!(e.active_period_idx, 1);
    take_segment(&mut e, "/p1-high-2.m4s");
    assert_eq!(e.next_action().unwrap(), DashAction::Finished);
}

#[test]
fn anonymous_period_start_number_and_timeline_resets_advance_as_new_period() {
    // 1. `startNumber` reset (`5 -> 1`) on identical anonymous Period template.
    let p_a = timeline_period("", "seg", 5, r#"<S t="4" d="1" r="2"/>"#);
    let p_b = timeline_period("", "seg", 1, r#"<S t="0" d="1" r="1"/>"#);

    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 8000, AST, &p_a).unwrap();
        // Live join on 3 segments [5, 6, 7] picks [6, 7]; consume only 6, leaving 7 pending!
        take_segment(&mut e, "/seg-6.m4s");
        let res = refresh(&mut e, 10_000, AST, &p_b);
        if ordered {
            assert!(matches!(
                res,
                Err(DashClientError::MissingSegment { number: 7 })
            ));
        } else {
            res.unwrap();
            assert_eq!(e.segments_skipped(), 1);
            assert!(e.primary.schedule.awaiting_video_keyframe);
            take_segment(&mut e, "/seg-1.m4s");
            take_segment(&mut e, "/seg-2.m4s");
        }
    }

    // 2. `<SegmentTimeline>` `first_t` reset (`t="10" -> t="0"`) with `startNumber="1"` on both Periods.
    let t_a = timeline_period("", "seg", 1, r#"<S t="10" d="1" r="1"/>"#);
    let t_b = timeline_period("", "seg", 1, r#"<S t="0" d="1" r="1"/>"#);
    let mut e2 = engine(true);
    refresh(&mut e2, 13_000, AST, &t_a).unwrap();
    take_segment(&mut e2, "/seg-1.m4s");
    take_segment(&mut e2, "/seg-2.m4s");
    refresh(&mut e2, 15_000, AST, &t_b).unwrap();
    take_segment(&mut e2, "/seg-1.m4s");
    take_segment(&mut e2, "/seg-2.m4s");
}

#[test]
fn finite_timeline_splice_rounding_and_pruned_empty_timeline_advance_cleanly_across_periods() {
    // 1. Video without `@frameRate` (9967ms vs PT10S = 33ms remainder) + Opus / HE-AAC / omitted `@audioSamplingRate`.
    for (audio_ts, audio_s, rep_attrs) in [
        ("1000", r#"<S t="0" d="1992" r="4"/>"#, r#"codecs="opus""#),
        (
            "48000",
            r#"<S t="0" d="95232" r="3"/><S d="97536"/>"#,
            r#"codecs="mp4a.40.5" audioSamplingRate="48000""#,
        ),
        ("1000", r#"<S t="0" d="1996" r="4"/>"#, ""),
    ] {
        let mpd_periods = format!(
            r#"<Period id="p0" start="PT0S" duration="PT10S">
              <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate timescale="1000" startNumber="1" media="v0-$Number$.m4s">
                  <SegmentTimeline><S t="0" d="2000" r="3"/><S d="1967"/></SegmentTimeline>
                </SegmentTemplate>
                <Representation id="v" bandwidth="1000"/>
              </AdaptationSet>
              <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate timescale="{audio_ts}" startNumber="1" media="a0-$Number$.m4s">
                  <SegmentTimeline>{audio_s}</SegmentTimeline>
                </SegmentTemplate>
                <Representation id="a" bandwidth="128000" {rep_attrs}/>
              </AdaptationSet>
            </Period>
            <Period id="p1" start="PT10S">
              <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="v1-$Number$.m4s"/>
                <Representation id="v" bandwidth="1000"/>
              </AdaptationSet>
              <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="a1-$Number$.m4s"/>
                <Representation id="a" bandwidth="128000"/>
              </AdaptationSet>
            </Period>"#
        );
        let mut e = engine(true);
        refresh(&mut e, 9500, AST, &mpd_periods).unwrap();
        for n in [4, 5] {
            take_segment(&mut e, &format!("/v0-{n}.m4s"));
            take_segment(&mut e, &format!("/a0-{n}.m4s"));
        }
        refresh(&mut e, 12_500, AST, &mpd_periods).unwrap();
        take_segment(&mut e, "/v1-1.m4s");
        take_segment(&mut e, "/a1-1.m4s");
        assert_eq!(e.active_period_id.as_deref(), Some("p1"));
    }

    // 2. Short sub-50ms single-frame segments (`d = 1024` at `48000 Hz` = 21.33ms, omitted `@audioSamplingRate`)
    //    must NEVER swallow a missing 21.33ms segment (`remainder = 1024 >= min_d / 2 = 512`)!
    let short_segs = r#"<Period id="p0" start="PT0S" duration="PT0.064S">
          <AdaptationSet contentType="audio" mimeType="audio/mp4">
            <SegmentTemplate timescale="48000" startNumber="1" media="s0-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1024" r="1"/></SegmentTimeline>
            </SegmentTemplate>
            <Representation id="a" bandwidth="128000"/>
          </AdaptationSet>
        </Period>
        <Period id="p1" start="PT0.064S">
          <AdaptationSet contentType="audio" mimeType="audio/mp4">
            <SegmentTemplate timescale="48000" duration="48000" startNumber="1" media="s1-$Number$.m4s"/>
            <Representation id="a" bandwidth="128000"/>
          </AdaptationSet>
        </Period>"#;
    let mut short_eng = engine(true);
    refresh(&mut short_eng, 100, AST, short_segs).unwrap();
    take_segment(&mut short_eng, "/s0-1.m4s");
    take_segment(&mut short_eng, "/s0-2.m4s");
    expect_reload(&mut short_eng);
    assert_eq!(short_eng.active_period_id.as_deref(), Some("p0"));

    // 3. Multi-frame splice tail `<S t="0" d="1984" r="4"/>` (9920ms vs PT10S = 80ms < min_d / 2)
    //    advances cleanly once `p1` has published segments, AND pruned empty `<SegmentTimeline/>` advances!
    let p0_9920 = r#"<Period id="p0" start="PT0S" duration="PT10S">
          <AdaptationSet contentType="audio" mimeType="audio/mp4">
            <SegmentTemplate timescale="1000" startNumber="1" media="a0-$Number$.m4s">
              <SegmentTimeline><S t="0" d="1984" r="4"/></SegmentTimeline>
            </SegmentTemplate>
            <Representation id="a" bandwidth="128000"/>
          </AdaptationSet>
        </Period>
        <Period id="p1" start="PT10S">
          <AdaptationSet contentType="audio" mimeType="audio/mp4">
            <SegmentTemplate timescale="1000" startNumber="1" media="a1-$Number$.m4s">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
            <Representation id="a" bandwidth="128000"/>
          </AdaptationSet>
        </Period>"#;
    let mut e3 = engine(true);
    refresh(&mut e3, 9500, AST, p0_9920).unwrap();
    take_segment(&mut e3, "/a0-4.m4s");
    take_segment(&mut e3, "/a0-5.m4s");
    let pruned_p0 = p0_9920.replace(
        r#"<SegmentTimeline><S t="0" d="1984" r="4"/></SegmentTimeline>"#,
        "<SegmentTimeline/>",
    );
    refresh(&mut e3, 12_500, AST, &pruned_p0).unwrap();
    take_segment(&mut e3, "/a1-1.m4s");
    assert_eq!(e3.active_period_id.as_deref(), Some("p1"));
}
