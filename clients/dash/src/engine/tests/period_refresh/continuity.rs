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
