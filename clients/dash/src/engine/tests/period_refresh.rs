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
