use super::*;

fn audiovisual(video_start: u64, video_repeat: u64, audio_entries: &str) -> String {
    let video = timeline_period(
        r#"id="p0" start="PT0S""#,
        "v",
        video_start + 1,
        &format!(r#"<S t="{video_start}" d="1" r="{video_repeat}"/>"#),
    );
    let timeline = timeline_xml(audio_entries);
    let audio = format!(
        r#"<AdaptationSet contentType="audio">
        <SegmentTemplate timescale="1000" media="a-$Number$.m4s">
          {timeline}
        </SegmentTemplate>
        <Representation id="a" bandwidth="128"/>
    </AdaptationSet></Period>"#
    );
    video.replace("</Period>", &audio)
}

#[test]
fn a_fixed_audio_announcement_does_not_prove_publication_without_ast() {
    let ready = audiovisual(0, 0, r#"<S t="0" d="1000"/>"#).replace(r#" start="PT0S""#, "");
    let announced = ready
        .replace("p0", "p1")
        .replace("v-$Number$", "next-video-$Number$")
        .replace("a-$Number$", "next-audio-$Number$")
        .replace(r#"timescale="1000""#, r#"timescale="1000" duration="1000""#)
        .replace(
            r#"<SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>"#,
            "",
        );
    let mut e = engine(true);
    refresh(&mut e, 0, "", &(ready + &announced)).unwrap();
    take_segment(&mut e, "/v-1.m4s");
    take_segment(&mut e, "/a-1.m4s");
    expect_reload(&mut e);
}

#[test]
fn two_visible_video_segments_can_start_far_from_the_period_origin() {
    let audio = r#"<S t="0" d="4000" r="4"/>"#;
    for ordered in [true, false] {
        for delayed in [true, false] {
            let mut e = engine(ordered);
            refresh(
                &mut e,
                20_500,
                AST,
                &audiovisual(18, 1, if delayed { "" } else { audio }),
            )
            .unwrap();
            take_segment(&mut e, "/v-19.m4s");
            if delayed {
                take_segment(&mut e, "/v-20.m4s");
                refresh(&mut e, 21_500, AST, &audiovisual(18, 2, audio)).unwrap();
                take_segment(&mut e, "/v-21.m4s");
            }
            take_segment(&mut e, "/a-5.m4s");
            if !delayed {
                take_segment(&mut e, "/v-20.m4s");
            }
            expect_reload(&mut e);
            assert_eq!(e.segments_skipped(), 0);
        }
    }
}

#[test]
fn first_audio_segment_contains_the_video_start_even_for_sub_50ms_segments() {
    for (entries, expected) in [
        (r#"<S t="0" d="20" r="55"/>"#, "/a-51.m4s"),
        (r#"<S t="0" d="1040" r="2"/>"#, "/a-1.m4s"),
    ] {
        for ordered in [true, false] {
            let mut e = engine(ordered);
            refresh(&mut e, 3200, AST, &audiovisual(0, 2, entries)).unwrap();
            take_segment(&mut e, "/v-2.m4s");
            take_segment(&mut e, expected);
        }
    }
}

#[test]
fn the_first_video_timestamp_anchors_tracks_announced_on_different_refreshes() {
    let audio = r#"<S t="0" d="4000" r="4"/>"#;
    let both = audiovisual(18, 1, audio);
    for video_first in [false, true] {
        let mut e = engine(true);
        if video_first {
            let only_video = timeline_period(
                r#"id="p0" start="PT0S""#,
                "v",
                19,
                r#"<S t="18" d="1" r="1"/>"#,
            );
            refresh(&mut e, 20_500, AST, &only_video).unwrap();
            take_segment(&mut e, "/v-19.m4s");
            take_segment(&mut e, "/v-20.m4s");
        } else {
            let empty_video = both.replace(&timeline_xml(r#"<S t="18" d="1" r="1"/>"#), "");
            refresh(&mut e, 20_500, AST, &empty_video).unwrap();
        }
        expect_reload(&mut e);
        refresh(&mut e, 21_000, AST, &both).unwrap();
        if !video_first {
            take_segment(&mut e, "/v-19.m4s");
        }
        take_segment(&mut e, "/a-5.m4s");
    }
}
