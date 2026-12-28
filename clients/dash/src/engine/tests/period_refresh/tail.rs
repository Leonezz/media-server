use super::*;

const RATE: &str = r#"audioSamplingRate="48000""#;

#[test]
fn ac3_tail_rounding_is_strictly_less_than_one_sync_frame() {
    // 1536 samples at 48 kHz span 32 ticks in this millisecond timeline.
    audio_tail_rounding("ac-3", 48000, 32);
}

#[test]
fn mpeg_audio_tail_rounding_uses_the_version_specific_layer_iii_duration() {
    audio_tail_rounding("mp4a.6b", 48000, 24);
    audio_tail_rounding("mp4a.69", 24000, 24);
    audio_tail_rounding("mp4a.40.34", 24000, 24);
    audio_tail_rounding("mp4a.40.34", 44100, 27);
}

fn audio_tail_rounding(codec: &str, rate: u32, frame_ticks: u32) {
    for remaining in [frame_ticks - 1, frame_ticks] {
        let first = 1024 - remaining;
        let periods = format!(
            r#"<Period id="p0" start="PT0S" duration="PT1.024S">
                <AdaptationSet audioSamplingRate="{rate}">
                    <SegmentTemplate timescale="1000" media="old-$Number$.m4s">
                        <SegmentTimeline><S t="0" d="{first}"/></SegmentTimeline>
                    </SegmentTemplate>
                    <Representation id="a" bandwidth="320000" codecs="{codec}"/>
                </AdaptationSet>
            </Period>
            <Period id="p1" start="PT1.024S">
                <AdaptationSet>
                    <AudioChannelConfiguration schemeIdUri="tag:dolby.com,2014:dash:audio_channel_configuration:2011" value="F801"/>
                    <SegmentTemplate timescale="1000" media="new-$Number$.m4s">
                        <SegmentTimeline><S t="0" d="1024"/></SegmentTimeline>
                    </SegmentTemplate>
                    <Representation id="a" bandwidth="320000" codecs="ac-3"/>
                </AdaptationSet>
            </Period>"#
        );
        let mut e = engine(true);
        refresh(&mut e, 1000, AST, &periods).unwrap();
        take_segment(&mut e, "/old-1.m4s");
        refresh(&mut e, 1100, AST, &periods).unwrap();
        if remaining == frame_ticks {
            expect_reload(&mut e);
        } else {
            take_segment(&mut e, "/new-1.m4s");
        }
    }
}

fn late_aac_tail(remaining: u64, aset_rate: &str, rep_rate: &str, published: bool) {
    let successor = if published {
        r#"><SegmentTimeline><S t="0" d="49152"/></SegmentTimeline>"#
    } else {
        r#" duration="49152">"#
    };
    let periods = |tail: &str| {
        let first = 49152 - remaining;
        format!(
            r#"<Period id="p0" start="PT0S" duration="PT1.024S">
          <AdaptationSet contentType="audio" {aset_rate}>
            <SegmentTemplate timescale="48000" media="a0-$Number$.m4s">
              <SegmentTimeline><S t="0" d="{first}"/>{tail}</SegmentTimeline>
            </SegmentTemplate>
            <Representation id="a" bandwidth="128000" codecs="mp4a.40.2" {rep_rate}/>
          </AdaptationSet>
        </Period>
        <Period id="p1" start="PT1.024S">
          <AdaptationSet contentType="audio">
            <SegmentTemplate timescale="48000" media="a1-$Number$.m4s"{successor}</SegmentTemplate>
            <Representation id="a" bandwidth="128000" codecs="mp4a.40.2" audioSamplingRate="48000"/>
          </AdaptationSet>
        </Period>"#
        )
    };
    for ordered in [true, false] {
        let mut e = engine(ordered);
        refresh(&mut e, 1000, AST, &periods("")).unwrap();
        take_segment(&mut e, "/a0-1.m4s");
        refresh(&mut e, 1050, AST, &periods("")).unwrap();
        expect_reload(&mut e);
        let complete = periods(&format!(r#"<S d="{remaining}"/>"#));
        refresh(&mut e, 1100, AST, &complete).unwrap();
        take_segment(&mut e, "/a0-2.m4s");
        if !published {
            refresh(&mut e, 2100, AST, &complete).unwrap();
        }
        take_segment(&mut e, "/a1-1.m4s");
        assert_eq!(e.segments_skipped(), 0);
    }
}

#[test]
fn a_complete_aac_frame_or_more_is_not_treated_as_subframe_rounding() {
    for remaining in [1024, 2048] {
        late_aac_tail(remaining, "", RATE, false);
    }
}

#[test]
fn a_published_successor_does_not_turn_a_late_segment_into_rounding() {
    for remaining in [1024, 2048, 12288] {
        late_aac_tail(remaining, "", RATE, true);
    }
}

#[test]
fn adaptation_set_sampling_rate_limits_aac_rounding() {
    for remaining in [1024, 2048] {
        late_aac_tail(remaining, RATE, "", false);
    }
}

#[test]
fn an_aligned_aac_sample_clock_does_not_need_a_redundant_sampling_rate() {
    for remaining in [1024, 2048] {
        late_aac_tail(remaining, "", "", false);
    }
}

#[test]
fn representation_frame_rate_overrides_the_adaptation_set() {
    let first = timeline_period(
        r#"id="p0" start="PT0S" duration="PT1S""#,
        "v0",
        1,
        r#"<S t="0" d="960"/>"#,
    )
    .replace(r#"timescale="1""#, r#"timescale="1000""#)
    .replace(
        r#"contentType="video""#,
        r#"contentType="video" frameRate="25""#,
    );
    let next = timeline_period(r#"id="p1" start="PT1S""#, "v1", 1, r#"<S t="0" d="1"/>"#);
    for override_rate in [false, true] {
        let mut e = engine(true);
        let periods = if override_rate {
            first.replace(r#"id="v""#, r#"id="v" frameRate="20""#)
        } else {
            first.clone()
        } + &next;
        refresh(&mut e, 980, AST, &periods).unwrap();
        take_segment(&mut e, "/v0-1.m4s");
        refresh(&mut e, 1100, AST, &periods).unwrap();
        if override_rate {
            take_segment(&mut e, "/v1-1.m4s");
        } else {
            expect_reload(&mut e);
        }
    }
}
