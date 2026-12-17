use super::*;

#[test]
fn a_distinct_predecessor_disambiguates_periods_that_reuse_local_timestamps() {
    let period = |name, repeat| {
        timeline_period(
            r#"duration="PT3S""#,
            name,
            1,
            &format!(r#"<S t="0" d="1" r="{repeat}"/>"#),
        )
    };
    let mut e = engine(true);
    refresh(&mut e, 5000, AST, &(period("first", 2) + &period("s", 1))).unwrap();
    take_segment(&mut e, "/s-1.m4s");
    take_segment(&mut e, "/s-2.m4s");
    let next = period("s", 2);
    refresh(&mut e, 9000, AST, &format!("{next}{next}")).unwrap();
    for number in [3, 1, 2, 3] {
        take_segment(&mut e, &format!("/s-{number}.m4s"));
    }
    expect_reload(&mut e);
    assert_eq!(e.segments_skipped(), 0);
}

#[test]
fn anonymous_sliding_window_matches_the_media_time_of_overlapping_numbers() {
    let period = |t, r| {
        timeline_period(
            r#"duration="PT3S""#,
            "s",
            1,
            &format!(r#"<S t="{t}" d="1" r="{r}"/>"#),
        )
        .replace("$Number$", "$Time$")
    };
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 5000, AST, &(period(0, 2) + &period(10, 1))).unwrap();
        take_segment(&mut e, "/s-10.m4s");
        take_segment(&mut e, "/s-11.m4s");
        // The new successor has as many segments as the old active Period.
        refresh(&mut e, 9000, AST, &(period(10, 2) + &period(20, 2))).unwrap();
        for time in [12, 20, 21, 22] {
            take_segment(&mut e, &format!("/s-{time}.m4s"));
        }
        expect_reload(&mut e);
        assert_eq!(e.segments_skipped(), 0);
    }
}

#[test]
fn publishing_an_announced_successor_does_not_reset_an_active_anonymous_period() {
    let current = |r| {
        timeline_period(
            r#"start="PT0S" duration="PT10S""#,
            "p0",
            1,
            &format!(r#"<S t="0" d="1" r="{r}"/>"#),
        )
    };
    let next = timeline_period(r#"start="PT10S""#, "p1", 1, r#"<S t="0" d="1"/>"#);
    let announcement = next
        .replace(r#"<SegmentTimeline><S t="0" d="1"/></SegmentTimeline>"#, "")
        .replace(r#"timescale="1""#, r#"timescale="1" duration="1""#);
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 2500, AST, &(current(1) + &announcement)).unwrap();
        take_segment(&mut e, "/p0-1.m4s");
        take_segment(&mut e, "/p0-2.m4s");
        refresh(&mut e, 3500, AST, &(current(2) + &next)).unwrap();
        take_segment(&mut e, "/p0-3.m4s");
        expect_reload(&mut e);
        assert_eq!(e.segments_skipped(), 0);
    }
}

#[test]
fn an_announced_period_published_as_a_timeline_is_not_an_evicted_period() {
    let first = timeline_period(
        r#"start="PT0S" duration="PT2S""#,
        "p0",
        1,
        r#"<S t="0" d="1" r="1"/>"#,
    );
    let announced = timeline_period(r#"start="PT2S""#, "p1", 1, "")
        .replace("<SegmentTimeline></SegmentTimeline>", "")
        .replace(r#"timescale="1""#, r#"timescale="1" duration="1""#);
    let published = timeline_period(r#"start="PT2S""#, "p1", 1, r#"<S t="0" d="1"/>"#);
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 1500, AST, &format!("{first}{announced}")).unwrap();
        take_segment(&mut e, "/p0-1.m4s");
        take_segment(&mut e, "/p0-2.m4s");
        refresh(&mut e, 3500, AST, &published).unwrap();
        take_segment(&mut e, "/p1-1.m4s");
        assert_eq!(e.segments_skipped(), 0);
        assert_eq!(e.evicted_period_offset_secs, Some(2.0));
    }
}

#[test]
fn preflight_charges_only_the_new_period_after_a_long_period_slides_out() {
    let mut e = engine(true);
    let first = timeline_period(
        r#"id="p0" duration="PT5000S""#,
        "p0",
        1,
        r#"<S t="0" d="5000"/>"#,
    );
    let next = timeline_period(r#"id="p1""#, "p1", 1, r#"<S t="0" d="1" r="-1"/>"#);
    refresh(&mut e, 5_000_000, AST, &first).unwrap();
    take_segment(&mut e, "/p0-1.m4s");
    refresh(&mut e, 5_003_500, AST, &next).unwrap();
    for n in 1..=3 {
        take_segment(&mut e, &format!("/p1-{n}.m4s"));
    }
    expect_reload(&mut e);
}

#[test]
fn rebasing_availability_start_preserves_wall_time_and_settles_evicted_repeats() {
    let rebased = r#"availabilityStartTime="1970-01-01T00:00:10Z""#;
    let first = timeline_period(
        r#"start="PT10S" duration="PT10S""#,
        "s",
        1,
        r#"<S t="0" d="1" r="1"/>"#,
    );
    let continued = timeline_period(
        r#"start="PT0S" duration="PT10S""#,
        "s",
        1,
        r#"<S t="0" d="1" r="2"/>"#,
    );
    let mut e = engine(true);
    refresh(&mut e, 12_500, AST, &first).unwrap();
    take_segment(&mut e, "/s-1.m4s");
    take_segment(&mut e, "/s-2.m4s");
    refresh(&mut e, 13_500, rebased, &continued).unwrap();
    take_segment(&mut e, "/s-3.m4s");
    expect_reload(&mut e);

    let open = |id| {
        timeline_period(
            &format!(r#"id="{id}" start="PT0S""#),
            id,
            1,
            r#"<S t="0" d="1" r="-1"/>"#,
        )
    };
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 2500, AST, &open("p0")).unwrap();
        take_segment(&mut e, "/p0-1.m4s");
        take_segment(&mut e, "/p0-2.m4s");
        let result = refresh(&mut e, 12_500, rebased, &open("p1"));
        if ordered {
            assert!(matches!(
                result,
                Err(DashClientError::MissingSegment { number: 3 })
            ));
        } else {
            result.unwrap();
            assert_eq!(e.segments_skipped(), 8);
            take_segment(&mut e, "/p1-1.m4s");
        }
    }
}

#[test]
fn sliding_open_repeat_is_independent_of_duration_before_the_visible_window() {
    let attrs = r#"id="p0" start="PT0S""#;
    let before = timeline_period(
        attrs,
        "s",
        1,
        r#"<S t="0" d="2" r="10"/><S t="22" d="1" r="-1"/>"#,
    );
    let slid = timeline_period(attrs, "s", 12, r#"<S t="22" d="1" r="-1"/>"#);
    let mut warm = engine(true);
    refresh(&mut warm, 22_500, AST, &before).unwrap();
    take_segment(&mut warm, "/s-10.m4s");
    take_segment(&mut warm, "/s-11.m4s");
    for mut e in [warm, engine(true)] {
        refresh(&mut e, 23_500, AST, &slid).unwrap();
        take_segment(&mut e, "/s-12.m4s");
        expect_reload(&mut e);
    }
    let mut slow = engine(true);
    refresh(&mut slow, 21_500, AST, &slid).unwrap();
    expect_reload(&mut slow);
}

#[test]
fn anonymous_sliding_window_tsbd_and_predecessor_guards_reject_newly_appended_equal_length_period()
{
    // Issue #15:
    // 1. All anonymous Periods have identical `duration="PT3S"` and `media="seg-$Number$.m4s"`,
    //    `P0` evicts leaving `[P1 (3 segs), P2 (3 segs)]` where `P2` has >= segments as `P1`'s
    //    previous snapshot (2 segs)! With `AST` + `timeShiftBufferDepth="PT4S"` at `t = 8.5s`,
    //    `P0` (`[0..3s)`) ended before `8.5 - 4.0 = 4.5s`, so `P1` MUST match `idx = 0` (NOT `P2`)!
    let p_two = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="1"/>"#);
    let p_three = timeline_period(r#"duration="PT3S""#, "seg", 1, r#"<S t="0" d="1" r="2"/>"#);

    // [0, 3) is out of the window at its exact lower bound as well as just after.
    for (now, depth) in [(8500, "4"), (9000, "6"), (9001, "6"), (9200, "6.2")] {
        let clock = format!(r#"{AST} timeShiftBufferDepth="PT{depth}S""#);
        let mut e = engine(true);
        refresh(&mut e, 5000, &clock, &format!("{p_three}{p_two}")).unwrap();
        take_segment(&mut e, "/seg-1.m4s");
        take_segment(&mut e, "/seg-2.m4s");
        assert_eq!(e.active_period_idx, 1);
        refresh(&mut e, now, &clock, &format!("{p_three}{p_three}")).unwrap();
        assert_eq!(e.active_period_idx, 0, "wall clock {now} ms");
        for n in [3, 1, 2, 3] {
            take_segment(&mut e, &format!("/seg-{n}.m4s"));
        }
        assert_eq!(e.active_period_idx, 1);
        assert_eq!(e.segments_skipped(), 0);
    }

    // 2. Without `timeShiftBufferDepth`, `same_predecessor` disambiguates `P0` vs `P1` via
    //    `startNumber` / timeline coverage (`P0` had slid to `startNumber=2..=3`, whereas `P1` has `1..=3`)
    //    and audio track parity!
    let p0_slid = timeline_period(r#"duration="PT3S""#, "seg", 2, r#"<S t="1" d="1" r="1"/>"#);
    let mut e2 = engine(true);
    refresh(&mut e2, 4_500, AST, &format!("{p0_slid}{p_two}")).unwrap();
    take_segment(&mut e2, "/seg-1.m4s");
    take_segment(&mut e2, "/seg-2.m4s");
    refresh(&mut e2, 8_500, AST, &format!("{p_three}{p_three}")).unwrap();
    assert_eq!(e2.active_period_idx, 0);
    for n in [3, 1, 2, 3] {
        take_segment(&mut e2, &format!("/seg-{n}.m4s"));
    }
}

#[test]
fn ast_multi_period_open_duration_finite_timeline_closes_on_published_successor_without_miscomputing_start()
 {
    // Issue #16: Dynamic MPD WITH `@availabilityStartTime` and `timeShiftBufferDepth="PT3S"`,
    // where `p0` omits `@duration` (`start="PT0S"`, finite `<SegmentTimeline>` with `availabilityTimeComplete="false"`)
    // and `p1` omits `@start` (`duration="PT4S"`).
    // - While `p1` has `<SegmentTimeline/>`, `p0` stays open (deferring active CTE segment `p0-2` in Standard mode).
    // - Once `p1` publishes `<S t="0" d="1000" r="1"/>` at `now = 10_500ms`, `p0` closes (emitting `p0-2`),
    //   advances to `p1`, AND `p1`'s start time is `None` (NOT falsely `0.0s`, which at `10.5s` with `PT3S` TSBD
    //   would have clipped `p1`'s `[0..2000ms)` segments out of existence!).
    let clock = r#"availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT3S""#;
    let build = |p1_entries: &str| {
        format!(
            r#"<Period id="p0" start="PT0S">
              <AdaptationSet contentType="video">
                <SegmentTemplate timescale="1000" startNumber="1" media="p0-$Number$.m4s" availabilityTimeComplete="false">
                  <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
                </SegmentTemplate>
                <Representation id="v" bandwidth="1000"/>
              </AdaptationSet>
            </Period>
            <Period id="p1" duration="PT4S">
              <AdaptationSet contentType="video">
                <SegmentTemplate timescale="1000" startNumber="1" media="p1-$Number$.m4s">
                  <SegmentTimeline>{p1_entries}</SegmentTimeline>
                </SegmentTemplate>
                <Representation id="v" bandwidth="1000"/>
              </AdaptationSet>
            </Period>"#
        )
    };

    let mut e = engine(true);
    refresh(&mut e, 2_000, clock, &build("")).unwrap();
    // `p0` is still open -> in StandardSegments mode `p0-2` is deferred as active trailing CTE.
    take_segment(&mut e, "/p0-1.m4s");
    expect_reload(&mut e);
    assert_eq!(e.active_period_id.as_deref(), Some("p0"));

    // At `now = 10_500ms`, `p1` publishes segments `1, 2`.
    refresh(
        &mut e,
        10_500,
        clock,
        &build(r#"<S t="0" d="1000" r="1"/>"#),
    )
    .unwrap();
    take_segment(&mut e, "/p0-2.m4s");
    take_segment(&mut e, "/p1-1.m4s");
    take_segment(&mut e, "/p1-2.m4s");
    assert_eq!(e.active_period_id.as_deref(), Some("p1"));
}

#[test]
fn multi_period_replace_accounts_for_skipped_intermediate_periods_gaps_and_full_evicted_offset() {
    // Issue #17:
    // 1. `[p0 (2s, 2 segs), p1 (3s, 3 segs)]`: engine consumes all of `p0` (`p0-1`, `p0-2`),
    //    then BOTH `p0` and unentered `p1` evict, leaving `[p2]`!
    let p0 = r#"<Period duration="PT2S">
      <AdaptationSet contentType="video">
        <SegmentTemplate timescale="1" startNumber="1" media="p0-$Number$.m4s">
          <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
        </SegmentTemplate>
        <Representation id="v" bandwidth="500"/>
      </AdaptationSet>
      <AdaptationSet contentType="audio">
        <SegmentTemplate timescale="1" startNumber="1" media="a0-$Number$.m4s">
          <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
        </SegmentTemplate>
        <Representation id="a" bandwidth="64"/>
      </AdaptationSet>
    </Period>"#;
    let p1 = r#"<Period duration="PT3S">
      <AdaptationSet contentType="video">
        <SegmentTemplate timescale="1" startNumber="10" media="p1-$Number$.m4s">
          <SegmentTimeline><S t="0" d="1" r="2"/></SegmentTimeline>
        </SegmentTemplate>
        <Representation id="v" bandwidth="500"/>
      </AdaptationSet>
      <AdaptationSet contentType="audio">
        <SegmentTemplate timescale="1" startNumber="10" media="a1-$Number$.m4s">
          <SegmentTimeline><S t="0" d="1" r="2"/></SegmentTimeline>
        </SegmentTemplate>
        <Representation id="a" bandwidth="64"/>
      </AdaptationSet>
    </Period>"#;
    // `p2` omits `@start` and uses fixed `duration="1"` so its expansion depends on `evicted_period_offset_secs == 5.0`!
    let p2 = r#"<Period duration="PT2S">
      <AdaptationSet contentType="video">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" media="p2-$Number$.m4s"/>
        <Representation id="v" bandwidth="500"/>
      </AdaptationSet>
      <AdaptationSet contentType="audio">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" media="a2-$Number$.m4s"/>
        <Representation id="a" bandwidth="64"/>
      </AdaptationSet>
    </Period>"#;

    for ordered in [true, false] {
        let mut e = engine(ordered);
        // At t = 1.5s, `p0` is active (before `p1` at 2.0s); consume all 2 video + 2 audio segments of `p0`.
        refresh(&mut e, 1_500, AST, &format!("{p0}{p1}")).unwrap();
        for n in 1..=2 {
            take_segment(&mut e, &format!("/p0-{n}.m4s"));
            take_segment(&mut e, &format!("/a0-{n}.m4s"));
        }
        e.primary.schedule.awaiting_video_keyframe = false;
        e.audio.as_mut().unwrap().schedule.awaiting_video_keyframe = false;

        // Reload at t = 6.2s after BOTH `p0` (2s) and `p1` (3s) evicted (`evicted_period_offset_secs` MUST be 5.0s,
        // so at t = 6.2s only 1 segment `[5..6s)` of `p2` is complete, NOT 2 segments!).
        let res = refresh(&mut e, 6_200, AST, p2);
        if ordered {
            assert!(
                matches!(res, Err(DashClientError::MissingSegment { number: 10 })),
                "Ordered must fail when intermediate Period p1 was skipped, got {res:?}"
            );
        } else {
            res.unwrap();
            // `p1` had 3 video + 3 audio = 6 skipped segments!
            assert_eq!(e.segments_skipped(), 6);
            assert_eq!(e.evicted_period_offset_secs, Some(5.0));
            assert!(e.primary.schedule.awaiting_video_keyframe);
            assert!(e.audio.as_ref().unwrap().schedule.awaiting_video_keyframe);
            take_segment(&mut e, "/p2-1.m4s");
            take_segment(&mut e, "/a2-1.m4s");
            expect_reload(&mut e);
        }
    }

    // 2. Unannounced Period gap: `[p0 (id="p0", start=PT0S, dur=PT2S)]` consumed completely,
    //    then next MPD jumps to `[p_gap (id="p2", start=PT6S, dur=PT2S)]` (4s gap `[2s..6s)`)!
    let g0 = timeline_period(
        r#"id="p0" start="PT0S" duration="PT2S""#,
        "g0",
        1,
        r#"<S t="0" d="1" r="1"/>"#,
    );
    let g2 = timeline_period(
        r#"id="p2" start="PT6S" duration="PT2S""#,
        "g2",
        1,
        r#"<S t="0" d="1" r="1"/>"#,
    );
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 2_500, AST, &g0).unwrap();
        take_segment(&mut e, "/g0-1.m4s");
        take_segment(&mut e, "/g0-2.m4s");
        let res = refresh(&mut e, 8_500, AST, &g2);
        if ordered {
            assert!(matches!(res, Err(DashClientError::MissingSegment { .. })));
        } else {
            res.unwrap();
            assert!(e.segments_skipped() >= 4);
            assert_eq!(e.evicted_period_offset_secs, Some(6.0));
            take_segment(&mut e, "/g2-1.m4s");
            take_segment(&mut e, "/g2-2.m4s");
        }
    }
}
