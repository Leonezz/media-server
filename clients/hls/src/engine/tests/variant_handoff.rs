//! Exercise the real demuxer across rendition changes. Every fixture fragment
//! contains 25 samples per track at 20ms intervals, starting at DTS zero.
use std::time::Instant;

use client_utils::{sink::SequencedMediaFrame, tap::NoopTap};
use media_core::MediaFrame;

use super::{
    fixtures::{Fmp4TrackFixture, build_av_fmp4_fixtures},
    *,
};
use HlsTrackRole::{Audio, Primary};

const MASTER: &str = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"A\",DEFAULT=YES,URI=\"a/index.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"B\",DEFAULT=YES,URI=\"b/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=500,AUDIO=\"a\"
layers/split/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=600,AUDIO=\"b\"
layers/second/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=700
layers/muxed/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800
layers/high/index.m3u8
";

fn playlist(entries: &str) -> String {
    format!(
        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
         #EXT-X-MAP:URI=\"init.mp4\"\n{entries}"
    )
}

const TEN: &str = "#EXTINF:1,\n10.m4s\n";
const VOD: &str = "#EXTINF:1,\n10.m4s\n#EXTINF:1,\n11.m4s\n#EXTINF:1,\n12.m4s\n#EXT-X-ENDLIST\n";

struct Playback {
    engine: HlsPullEngine,
    muxed: Fmp4TrackFixture,
    video: Fmp4TrackFixture,
    audio: Fmp4TrackFixture,
    out: Vec<SequencedMediaFrame>,
}

impl Playback {
    fn start(ordered: bool, primary: &str, audio: Option<&str>) -> Self {
        let first = if audio.is_some() { "split" } else { "muxed" };
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some(first.into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        let master = Url::parse("https://example.org/master.m3u8").unwrap();
        engine
            .schedule_playlist_for(Primary, &master, MASTER)
            .unwrap();
        for body in [Some(primary), audio].into_iter().flatten() {
            let HlsAction::FetchPlaylist { role, url } = engine.next_action() else {
                panic!("expected initial playlist");
            };
            engine
                .schedule_playlist_for(role, &url, &playlist(body))
                .unwrap();
        }
        let (muxed, video, audio) = build_av_fmp4_fixtures();
        Self {
            engine,
            muxed,
            video,
            audio,
            out: Vec::new(),
        }
    }

    fn media(&mut self, action: HlsAction) {
        let (role, url, request, fragments) = match &action {
            HlsAction::FetchInit { role, init } => (*role, &init.url, MediaRequest::Init, None),
            HlsAction::FetchSegment { role, url, msn, .. } => {
                let i = (*msn as usize - 10) * 2;
                (*role, url, MediaRequest::Media(*msn), Some(i..i + 2))
            }
            HlsAction::FetchPart {
                role,
                url,
                msn,
                part,
                ..
            } => {
                let i = (*msn as usize - 10) * 2 + *part as usize;
                let count = if url.path().ends_with("whole.part") {
                    2
                } else {
                    1
                };
                (*role, url, MediaRequest::Media(*msn), Some(i..i + count))
            }
            _ => panic!("expected media, got {action:?}"),
        };
        let (init, chunks) = if role == Audio {
            &self.audio
        } else if url.path().contains("/split/") || url.path().contains("/second/") {
            &self.video
        } else {
            &self.muxed
        };
        let payload = match fragments {
            Some(range) => chunks[range].concat(),
            None => init.to_vec(),
        };
        self.engine
            .track_input(role, request)
            .push(&payload, Instant::now(), &mut NoopTap, &mut self.out)
            .unwrap();
        match action {
            HlsAction::FetchInit { init, .. } => self.engine.note_init_fetched(role, init),
            HlsAction::FetchSegment { msn, .. } => self.engine.note_segment_fetched(role, msn),
            HlsAction::FetchPart { msn, part, .. } => {
                self.engine.note_part_fetched(role, msn, part)
            }
            _ => unreachable!(),
        }
    }

    fn consume(&mut self, count: usize) {
        for _ in 0..count {
            let action = self.engine.next_action();
            self.media(action);
        }
    }

    fn start_primary(&mut self) {
        for role in [Some(Primary), self.engine.audio.as_ref().map(|_| Audio)]
            .into_iter()
            .flatten()
        {
            let action = self.engine.next_action();
            assert!(matches!(action, HlsAction::FetchInit { role: got, .. } if got == role));
            self.media(action);
        }
        let action = self.engine.next_action();
        assert!(matches!(
            action,
            HlsAction::FetchSegment {
                role: Primary,
                msn: 10,
                ..
            }
        ));
        self.media(action);
    }

    fn finish(&mut self, mut manifest: impl FnMut(HlsTrackRole, &Url) -> String) {
        for _ in 0..32 {
            match self.engine.next_action() {
                HlsAction::Finished => return self.engine.finish_eof().unwrap(),
                HlsAction::FetchPlaylist { role, url }
                | HlsAction::WaitThenReload { role, url, .. } => {
                    self.engine
                        .schedule_playlist_for(role, &url, &manifest(role, &url))
                        .unwrap();
                }
                action => self.media(action),
            }
        }
        panic!("no progress after 32 actions");
    }

    fn assert_contiguous(&self, count: u64) {
        let expected: Vec<_> = (0..count).map(|i| i * 20_000_000).collect();
        for audio in [false, true] {
            let dts: Vec<_> = self
                .out
                .iter()
                .filter(|item| match item.frame {
                    MediaFrame::Video { .. } => !audio,
                    MediaFrame::Audio { .. } => audio,
                    _ => false,
                })
                .map(|item| item.frame.get_decode_timestamp_ns())
                .collect();
            let track = if audio { "audio" } else { "video" };
            assert_eq!(dts.len(), expected.len(), "wrong {track} sample count");
            assert_eq!(dts, expected, "{track} duplication or loss");
        }
    }
}

#[test]
fn split_vod_interleaves_segments_and_parts_by_duration() {
    let parts = (10..13)
        .map(|msn| {
            format!(
                "#EXT-X-PART:DURATION=0.5,URI=\"{msn}.0\",INDEPENDENT=YES\n\
             #EXT-X-PART:DURATION=0.5,URI=\"{msn}.1\",INDEPENDENT=YES\n\
             #EXTINF:1,\n{msn}.m4s\n"
            )
        })
        .collect::<String>();
    let mut p = Playback::start(
        true,
        VOD,
        Some(&format!(
            "#EXT-X-PART-INF:PART-TARGET=0.5\n{parts}#EXT-X-ENDLIST\n"
        )),
    );
    p.consume(2); // both initialization segments
    for msn in 10..13 {
        let segment = p.engine.next_action();
        assert!(
            matches!(segment, HlsAction::FetchSegment { role: Primary, msn: n, .. } if n == msn)
        );
        p.media(segment);
        for part in [0, 1] {
            let piece = p.engine.next_action();
            assert!(
                matches!(piece, HlsAction::FetchPart { role: Audio, msn: n, part: i, .. } if n == msn && i == part)
            );
            p.media(piece);
        }
    }
    assert_eq!(p.engine.next_action(), HlsAction::Finished);
    p.assert_contiguous(150);
}

#[test]
fn split_vod_recording_keeps_preroll_across_gops_in_the_first_segment() {
    use mp4_adapter::{live::Fmp4StreamDemuxEngine, mux::Fmp4Muxer};
    let mut p = Playback::start(true, VOD, Some(VOD));
    p.finish(|_, _| panic!("static presentation must not reload"));
    p.assert_contiguous(150);
    let mut bytes = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut bytes, Default::default());
    for item in p.out {
        let mut frame = item.frame;
        if let MediaFrame::Video { frame_info, .. } = &mut frame {
            // Simulate one audio packet of preroll relative to the first picture.
            frame_info.timestamp = codec_common::MediaFrameTimestamp::with_timestamp_nano(
                frame_info.timestamp.dts() + 20_000_000,
            );
        }
        mux.write_frame(&frame).unwrap();
    }
    let stats = mux.finish().unwrap();
    assert_eq!((stats.video_frames, stats.audio_frames), (150, 150));
    let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    demux.push_bytes(&bytes, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    for audio in [true, false] {
        let dts: Vec<_> = frames
            .iter()
            .filter(|frame| match frame {
                MediaFrame::Video { .. } => !audio,
                MediaFrame::Audio { .. } => audio,
                _ => false,
            })
            .map(MediaFrame::get_decode_timestamp_ns)
            .collect();
        let origin = if audio { 0 } else { 20_000_000 };
        assert_eq!(dts.len(), 150);
        for (index, timestamp) in dts.into_iter().enumerate() {
            assert_eq!(timestamp, origin + index as u64 * 20_000_000);
        }
    }
}

#[test]
fn lagging_external_audio_waits_for_a_real_reload_before_switching() {
    for target in ["muxed", "second"] {
        let mut p = Playback::start(true, VOD, Some(TEN));
        p.start_primary();
        p.consume(1); // audio 10
        let url = match p.engine.next_action() {
            HlsAction::WaitThenReload {
                role: Audio, url, ..
            }
            | HlsAction::FetchPlaylist { role: Audio, url } => url,
            other => panic!("expected audio refresh, got {other:?}"),
        };
        p.engine
            .schedule_playlist_for(Audio, &url, &playlist(TEN))
            .unwrap();
        p.consume(1); // video 11
        assert!(p.engine.set_preferred_layer(Some(target.into())));
        for body in [TEN, TEN, VOD] {
            let HlsAction::WaitThenReload {
                role: Audio,
                delay,
                url,
            } = p.engine.next_action()
            else {
                panic!("the exhausted audio snapshot must yield to the driver");
            };
            assert!(!delay.is_zero());
            p.engine
                .schedule_playlist_for(Audio, &url, &playlist(body))
                .unwrap();
        }
        p.finish(|_, _| playlist(VOD));
        assert!(p.engine.media_url().unwrap().path().contains(target));
        p.assert_contiguous(150);
    }
}

#[test]
fn rejected_or_cancelled_switch_keeps_the_entire_old_audio_plan() {
    for cancel in [false, true] {
        let mut p = Playback::start(true, VOD, Some(VOD));
        p.start_primary();
        assert!(p.engine.set_preferred_layer(Some("muxed".into())));
        p.consume(1); // audio 10
        if cancel {
            assert!(p.engine.set_preferred_layer(Some("split".into())));
        }
        let mut probes = 0;
        p.finish(|_, url| {
            assert!(url.path().contains("/muxed/") && !cancel);
            probes += 1;
            playlist(&format!("{TEN}#EXT-X-ENDLIST\n"))
        });
        assert_eq!(probes, usize::from(!cancel));
        p.assert_contiguous(150);
    }
}

#[test]
fn temporary_candidate_lag_cannot_starve_playable_media() {
    let mut p = Playback::start(true, VOD, None);
    p.consume(2);
    p.engine.set_preferred_layer(Some("high".into()));
    let mut probes = 0;
    p.finish(|_, url| {
        assert!(url.path().contains("/high/"));
        probes += 1;
        assert!(
            probes <= 2,
            "candidate re-probed without advancing the cursor"
        );
        playlist(TEN)
    });
    assert_eq!(probes, 2);
    p.assert_contiguous(150);
}

#[test]
fn a_new_audio_group_must_cover_the_handoff_before_committing_either_track() {
    for split in [true, false] {
        let mut p = Playback::start(true, VOD, split.then_some(VOD));
        p.start_primary();
        let active = p.engine.media_url().unwrap().clone();
        assert!(p.engine.set_preferred_layer(Some("second".into())));
        p.finish(|role, _| match role {
            Primary => playlist(VOD),
            Audio => playlist(&format!("{TEN}#EXT-X-ENDLIST\n")),
        });
        assert_eq!(p.engine.media_url(), Some(&active));
        p.assert_contiguous(150);
    }
}

#[test]
fn promoted_audio_tail_updates_the_watermark_before_muxing() {
    let mut p = Playback::start(true, TEN, Some(TEN));
    p.consume(4); // both tracks through 10
    let url = p.engine.audio.as_ref().unwrap().media_url.clone().unwrap();
    let half = format!("{TEN}#EXT-X-PART:DURATION=0.5,URI=\"11.0\",INDEPENDENT=YES\n");
    p.engine
        .schedule_playlist_for(Audio, &url, &playlist(&half))
        .unwrap();
    p.consume(1);
    let promoted = format!("{TEN}#EXTINF:1,\n11.m4s\n");
    p.engine
        .schedule_playlist_for(Audio, &url, &playlist(&promoted))
        .unwrap();
    p.consume(1);
    assert!(p.engine.set_preferred_layer(Some("muxed".into())));
    p.finish(|_, _| playlist(VOD));
    p.assert_contiguous(150);
}

#[test]
fn live_switch_maps_progress_by_time_when_part_boundaries_change() {
    let long = "#EXT-X-PART:DURATION=1,URI=\"whole.part\",INDEPENDENT=YES\n";
    let short = "#EXT-X-PART:DURATION=0.5,URI=\"10.0\",INDEPENDENT=YES\n";
    let halves = format!("{short}#EXT-X-PART:DURATION=0.5,URI=\"10.1\",INDEPENDENT=YES\n");
    for (before, after) in [
        (long, halves.as_str()),
        (short, long),
        (short, halves.as_str()),
    ] {
        for target in ["high", "second"] {
            let mut p = Playback::start(false, before, None);
            p.consume(2); // init, part 0
            assert!(p.engine.set_preferred_layer(Some(target.into())));
            p.finish(|_, _| playlist(&format!("{after}{VOD}")));
            assert_eq!(p.engine.primary.playback.elapsed, Duration::from_secs(3));
            if let Some(audio) = &p.engine.audio {
                assert_eq!(audio.playback.elapsed, Duration::from_secs(3));
            }
            p.assert_contiguous(150);
        }
    }
}

#[test]
fn delta_map_after_skip_is_applied_to_the_first_trailing_part() {
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
    let full = playlist(&format!(
        "{TEN}#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:1,\n11.m4s\n"
    ));
    engine.schedule_playlist_for(Primary, &url, &full).unwrap();
    for msn in [10, 11] {
        let HlsAction::FetchInit { init, .. } = engine.next_action() else {
            panic!()
        };
        engine.note_init_fetched(Primary, init);
        assert!(matches!(engine.next_action(), HlsAction::FetchSegment { msn: m, .. } if m == msn));
        engine.note_segment_fetched(Primary, msn);
    }
    let delta = playlist(
        "#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXT-X-MAP:URI=\"c.mp4\"\n#EXT-X-PART:DURATION=0.5,URI=\"12.0\",INDEPENDENT=YES\n",
    );
    engine.schedule_playlist_for(Primary, &url, &delta).unwrap();
    assert!(
        matches!(engine.next_action(), HlsAction::FetchInit { init, .. } if init.url.path() == "/c.mp4")
    );
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPart {
            msn: 12,
            part: 0,
            ..
        }
    ));
}

#[test]
fn missing_future_audio_does_not_erase_the_last_delivered_samples() {
    let mut p = Playback::start(true, TEN, Some(VOD));
    p.consume(5); // P10, A10 and A11
    let HlsAction::FetchSegment {
        role: Audio,
        msn: 12,
        ..
    } = p.engine.next_action()
    else {
        panic!()
    };
    // The driver borrows TrackInput before it knows whether the request succeeded.
    let _ = p.engine.track_input(Audio, MediaRequest::Media(12));
    p.engine.schedule_missing_segment(Audio, 12).unwrap();
    assert!(p.engine.set_preferred_layer(Some("muxed".into())));
    p.finish(|_, _| playlist(VOD));
    p.assert_contiguous(150);
}

#[test]
fn part_positions_cannot_be_transferred_across_a_discontinuity() {
    let parts = "#EXT-X-PART:DURATION=0.5,URI=\"10.0\",INDEPENDENT=YES\n\
        #EXT-X-PART:DURATION=0.5,URI=\"10.1\",INDEPENDENT=YES\n";
    let body = format!("{parts}{VOD}");
    let other_timeline = playlist(&format!("#EXT-X-DISCONTINUITY-SEQUENCE:1\n{body}"));
    for ordered in [true, false] {
        let mut p = Playback::start(ordered, &body, None);
        p.consume(2);
        assert!(p.engine.set_preferred_layer(Some("high".into())));
        let HlsAction::FetchPlaylist { role, url } = p.engine.next_action() else {
            panic!()
        };
        p.engine
            .schedule_playlist_for(role, &url, &other_timeline)
            .unwrap();
        if ordered {
            assert!(
                matches!(p.engine.next_action(), HlsAction::FetchPart { part: 1, url, .. } if url.path().contains("/muxed/"))
            );
        } else {
            p.consume(1); // new init
            assert!(
                matches!(p.engine.next_action(), HlsAction::FetchPart { part: 0, url, .. } if url.path().contains("/high/"))
            );
        }
    }
}

#[test]
fn an_unresolved_delta_is_not_a_playable_candidate() {
    let mut p = Playback::start(true, VOD, None);
    p.consume(2);
    p.engine.set_preferred_layer(Some("high".into()));
    let HlsAction::FetchPlaylist { role, url } = p.engine.next_action() else {
        panic!()
    };
    let delta = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
                 #EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXTINF:1,\n11.m4s\n";
    p.engine.schedule_playlist_for(role, &url, delta).unwrap();
    assert!(p.engine.media_url().unwrap().path().contains("/muxed/"));
    assert!(
        matches!(p.engine.next_action(), HlsAction::FetchSegment { msn: 11, url, .. } if url.path().contains("/muxed/"))
    );
}

#[test]
fn repeated_map_uris_commit_the_position_of_the_dispatched_init() {
    let mut p = Playback::start(
        true,
        &format!(
            "{TEN}#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:1,\n11.m4s\n\
                    #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n12.m4s\n#EXT-X-ENDLIST\n"
        ),
        None,
    );
    for msn in 10..=12 {
        p.consume(2);
        assert_eq!(p.engine.primary.committed_init_msn, Some(msn));
    }
    p.assert_contiguous(150);
}

#[test]
fn cancelling_while_inspecting_new_audio_preserves_the_active_plan() {
    let mut p = Playback::start(true, VOD, Some(VOD));
    p.start_primary();
    p.engine.set_preferred_layer(Some("second".into()));
    p.consume(1); // audio 10
    let HlsAction::FetchPlaylist { role: Primary, url } = p.engine.next_action() else {
        panic!()
    };
    p.engine
        .schedule_playlist_for(Primary, &url, &playlist(VOD))
        .unwrap();
    assert!(
        matches!(p.engine.next_action(), HlsAction::FetchPlaylist { role: Audio, url } if url.path() == "/b/index.m3u8")
    );
    p.engine.set_preferred_layer(Some("split".into()));
    p.finish(|_, _| panic!("cancellation must not re-fetch either active playlist"));
    p.assert_contiguous(150);
}

#[test]
fn live_edge_must_advertise_the_next_segment_before_ordered_handoff() {
    let mut p = Playback::start(true, TEN, None);
    p.consume(2);
    p.engine.set_preferred_layer(Some("high".into()));
    let HlsAction::FetchPlaylist { role, url } = p.engine.next_action() else {
        panic!()
    };
    p.engine
        .schedule_playlist_for(role, &url, &playlist(TEN))
        .unwrap();
    assert!(p.engine.media_url().unwrap().path().contains("/muxed/"));
    let HlsAction::WaitThenReload { url, delay, .. } = p.engine.next_action() else {
        panic!("rejected probe must preserve active RFC 8216 reload timer")
    };
    assert!(!delay.is_zero());
    assert!(url.path().contains("/muxed/"));
    p.engine
        .schedule_playlist_for(Primary, &url, &playlist(VOD))
        .unwrap();
    p.finish(|_, _| playlist(VOD));
    p.assert_contiguous(150);
}

#[test]
fn an_unavailable_candidate_can_be_selected_again_without_mutating_the_active_master() {
    let mut p = Playback::start(true, VOD, None);
    p.consume(2);
    assert!(!p.engine.abandon_variant_probe(Primary));
    for missing in [true, false] {
        assert!(p.engine.set_preferred_layer(Some("high".into())));
        let HlsAction::FetchPlaylist { role, url } = p.engine.next_action() else {
            panic!("expected a candidate request");
        };
        assert!(url.path().contains("/high/"));
        if missing {
            assert!(p.engine.abandon_variant_probe(role));
        } else {
            // A nested master is not a usable media candidate.
            p.engine.schedule_playlist_for(role, &url, MASTER).unwrap();
        }
        assert!(p.engine.media_url().unwrap().path().contains("/muxed/"));
        assert_eq!(p.engine.preferred_layer.as_deref(), Some("muxed"));
    }
    p.finish(|_, _| panic!("the active VOD plan is complete"));
    p.assert_contiguous(150);
}

#[test]
fn external_audio_switch_commits_when_active_audio_already_consumed_ahead_to_endlist_or_live_edge()
{
    let two_segs = "#EXTINF:1,\n10.m4s\n#EXTINF:1,\n11.m4s\n";

    // 1. VOD (#EXT-X-ENDLIST): Primary consumed MSN 10 (at cursor 11), while active Audio `a`
    //    already consumed all of [10, 11, 12] (at EOF cursor 13). Switching to `second` (audio `b`
    //    with [10, 11, 12] + #EXT-X-ENDLIST) must commit video at MSN 11 and finish contiguously!
    {
        let mut p = Playback::start(true, VOD, Some(VOD));
        // Drain audio 10 through 12 while keeping primary 11 and 12 queued.
        p.start_primary();
        let mut deferred_primary = Vec::new();
        while let Some(step) = p.engine.queue.pop_front() {
            if step.role() == Some(Primary) {
                deferred_primary.push(step);
            } else {
                p.engine.queue.push_front(step);
                let act = p.engine.next_action();
                p.media(act);
            }
        }
        p.engine.queue.extend(deferred_primary);
        assert!(p.engine.audio.as_ref().unwrap().has_exhausted_endlist());

        assert!(p.engine.set_preferred_layer(Some("second".into())));
        p.finish(|_, _| playlist(VOD));
        assert!(
            p.engine.media_url().unwrap().path().contains("/second/"),
            "VOD switch must commit to /second/, got {:?}",
            p.engine.media_url()
        );
        p.assert_contiguous(150);
    }

    // 2. Live edge (no #EXT-X-ENDLIST): Primary consumed MSN 10 (at cursor 11), while active Audio `a`
    //    already consumed [10, 11] (at live-edge cursor 12). Candidate `second` and `b` are both at [10, 11].
    //    Switch must commit immediately at Primary MSN 11, then reload `second` and `b` for MSN 12!
    {
        let mut p = Playback::start(true, two_segs, Some(two_segs));
        p.start_primary();
        let mut deferred_primary = Vec::new();
        while let Some(step) = p.engine.queue.pop_front() {
            if step.role() == Some(Primary) {
                deferred_primary.push(step);
            } else {
                p.engine.queue.push_front(step);
                let act = p.engine.next_action();
                p.media(act);
            }
        }
        p.engine.queue.extend(deferred_primary);
        assert_eq!(p.engine.audio.as_ref().unwrap().next_expected_msn, Some(12));

        assert!(p.engine.set_preferred_layer(Some("second".into())));
        // Probe Primary (`second`) and Audio (`b`) at live edge `two_segs` ([10, 11])!
        for expected_role in [Primary, Audio] {
            let HlsAction::FetchPlaylist { role, url } = p.engine.next_action() else {
                panic!("expected candidate probe for {expected_role:?}");
            };
            assert_eq!(role, expected_role);
            p.engine
                .schedule_playlist_for(role, &url, &playlist(two_segs))
                .unwrap();
        }
        assert!(
            p.engine.media_url().unwrap().path().contains("/second/"),
            "live-edge switch must commit to /second/ without waiting for MSN 12"
        );
        // Reloads now deliver MSN 12 + ENDLIST for both `second` and `b`.
        p.finish(|_, _| playlist(VOD));
        p.assert_contiguous(150);
    }
}

#[test]
fn rejected_probe_preserves_blocking_ll_hls_query_and_queued_primary_parts_do_not_stall_on_audio_reload()
 {
    // 1. `reject_candidate` preserves `PendingReload::Immediate` `_HLS_msn` / `_HLS_part` query on Primary!
    let ll_live = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-PART-INF:PART-TARGET=0.5\n\
        #EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXT-X-PART:DURATION=0.5,URI=\"10.0\",INDEPENDENT=YES\n";
    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("muxed".into()),
        Default::default(),
    )
    .with_require_complete(true);
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    engine
        .schedule_playlist_for(Primary, &master, MASTER)
        .unwrap();
    let HlsAction::FetchPlaylist { url: muxed_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(Primary, &muxed_url, ll_live)
        .unwrap();
    let HlsAction::FetchInit { init, .. } = engine.next_action() else {
        panic!()
    };
    engine.note_init_fetched(Primary, init);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPart {
            msn: 10,
            part: 0,
            ..
        }
    ));
    engine.note_part_fetched(Primary, 10, 0);

    assert!(engine.set_preferred_layer(Some("high".into())));
    let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
        panic!()
    };
    // Candidate `high` has not produced `(10, 1)` yet, so probe is rejected.
    engine
        .schedule_playlist_for(Primary, &high_url, ll_live)
        .unwrap();
    let next = engine.next_action();
    let HlsAction::FetchPlaylist {
        role: Primary,
        url: reload_url,
    } = next
    else {
        panic!("expected preserved immediate blocking FetchPlaylist, got {next:?}");
    };
    assert!(reload_url.path().contains("/muxed/"));
    assert_eq!(reload_url.query(), Some("_HLS_msn=10&_HLS_part=1"));

    // 2. `next_switch_step` lets already-queued Primary parts of partial MSN 11 run before issuing
    //    an Audio `WaitThenReload` when `Audio` has consumed MSN 10 and not yet published MSN 11!
    let mut p = Playback::start(true, TEN, Some(TEN));
    p.consume(4); // Both Primary and Audio consume init + MSN 10 (`last_consumed_msn == Some(10)`).
    let p_url = p.engine.media_url().unwrap().clone();
    let a_url = p.engine.audio.as_ref().unwrap().media_url.clone().unwrap();
    let primary_11_parts = format!(
        "{TEN}#EXT-X-PART-INF:PART-TARGET=0.5\n\
         #EXT-X-PART:DURATION=0.5,URI=\"11.0\",INDEPENDENT=YES\n\
         #EXT-X-PART:DURATION=0.5,URI=\"11.1\"\n#EXTINF:1,\n11.m4s\n"
    );
    p.engine
        .schedule_playlist_for(Primary, &p_url, &playlist(&primary_11_parts))
        .unwrap();
    // Drain the promoted Audio reload (Audio still only has MSN 10, so `audio.pending_reload` becomes `Delayed`).
    assert!(matches!(
        p.engine.next_action(),
        HlsAction::WaitThenReload { role: Audio, .. }
    ));
    p.engine
        .schedule_playlist_for(Audio, &a_url, &playlist(TEN))
        .unwrap();

    // Primary consumes `(11, 0)`; `(11, 1)` remains queued at the front of `p.engine.queue`.
    p.consume(1);
    assert!(p.engine.set_preferred_layer(Some("muxed".into())));

    // Must pop queued Primary part `(11, 1)` immediately rather than blocking on `WaitThenReload { role: Audio }`!
    let act = p.engine.next_action();
    assert!(
        matches!(
            act,
            HlsAction::FetchPart {
                role: Primary,
                msn: 11,
                part: 1,
                ..
            }
        ),
        "queued Primary part (11, 1) must not stall behind Audio reload, got {act:?}"
    );
    p.media(act);

    // Only AFTER Primary finished its queued parts of MSN 11 does Audio reload to catch up!
    assert!(matches!(
        p.engine.next_action(),
        HlsAction::WaitThenReload { role: Audio, .. }
    ));
}

fn rewrite_moov_elst(init: &[u8], media_time: i64) -> tokio_util::bytes::Bytes {
    use mp4_formats::{
        boxes::{EditBox, EditListBox, EditListEntry, MovieBox},
        fourcc::FourCC,
        header::{BoxHeader, FullBoxHeader, encode_box},
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::{ByteReader, WireDecode};

    if media_time == 0 {
        return Bytes::copy_from_slice(init);
    }
    let mut reader = ByteReader::from_slice(init);
    let mut out = Vec::new();
    while reader.has_remaining() {
        let start = init.len() - reader.remaining();
        let hdr = BoxHeader::decode(&mut reader).unwrap();
        let body_len = hdr.payload_size.unwrap() as usize;
        let body = reader.read_bytes(body_len).unwrap();
        if hdr.box_type == FourCC::MOOV {
            let mut movie = MovieBox::decode_exact(body).unwrap();
            movie.tracks[0].edts = Some(EditBox {
                elst: Some(EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: vec![EditListEntry {
                        segment_duration: 0,
                        media_time,
                        media_rate_integer: 1,
                        media_rate_fraction: 0,
                    }],
                }),
            });
            out.extend_from_slice(&encode_box(FourCC::MOOV, &movie).unwrap());
        } else {
            let end = init.len() - reader.remaining();
            out.extend_from_slice(&init[start..end]);
        }
    }
    Bytes::from(out)
}

#[test]
fn hls_variant_switches_preserve_committed_preroll_and_progress_across_segment_boundaries() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const PFRAME: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(PFRAME)).unwrap();

    let build_variant = |video_preroll_ms: u64| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: true,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 20_000_000,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame_traced(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
        let opus_cfg = AudioConfig::Opus(OpusConfig::default());
        mux.push_frame_traced(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_cfg.audio_format().unwrap(),
            config: Box::new(opus_cfg),
        })
        .unwrap();

        let mut init = None;
        let mut frags = Vec::new();
        for step in 0..12u64 {
            let t_ms = step * 50;
            let key = step % 4 == 0;
            for ch in mux
                .push_frame_traced(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        t_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
            for ch in mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::new(
                            (t_ms + video_preroll_ms) * 1_000_000,
                            t_ms * 1_000_000,
                        ),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![if key { idr.clone() } else { pframe.clone() }],
                    },
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frags.push(ch.bytes);
            }
        }
        assert_eq!(frags.len(), 12);
        let init = if video_preroll_ms > 0 {
            rewrite_moov_elst(&init.unwrap(), (video_preroll_ms * 90) as i64)
        } else {
            init.unwrap()
        };
        let segs = [0..4, 4..8, 8..12]
            .into_iter()
            .map(|r| Bytes::from(frags[r].concat()))
            .collect();
        (init, segs)
    };

    let (low_init, low_segs) = build_variant(0);
    let (high_init, high_segs) = build_variant(100);

    // `Ordered` HLS playback: MSN 10 on `muxed` (0ms preroll) -> switch at MSN 11 to `high`
    // (100ms B-frame preroll) -> switch at MSN 12 back to `muxed` (0ms preroll, in-place `MOOV` re-init!).
    // Also exercise the reverse (`high` 100ms -> `muxed` 0ms -> `high` 100ms) where MSN 10 commits
    // `timeline_shift_ns > 0` and in-place `MOOV` re-init at MSN 11 MUST preserve that committed shift!
    for start_high in [false, true] {
        let initial_layer = if start_high { "high" } else { "muxed" };
        let mid_layer = if start_high { "muxed" } else { "high" };
        let mut engine = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            Some(initial_layer.into()),
            Default::default(),
        )
        .with_require_complete(true);
        let master = Url::parse("https://example.org/master.m3u8").unwrap();
        engine
            .schedule_playlist_for(Primary, &master, MASTER)
            .unwrap();
        let HlsAction::FetchPlaylist { role, url } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(role, &url, &playlist(VOD))
            .unwrap();

        let mut out = Vec::new();
        let now = Instant::now();
        let mut step_media = |engine: &mut HlsPullEngine| {
            loop {
                match engine.next_action() {
                    HlsAction::FetchPlaylist { role, url } => {
                        engine
                            .schedule_playlist_for(role, &url, &playlist(VOD))
                            .unwrap();
                    }
                    HlsAction::FetchInit { role, init } => {
                        let bytes = if init.url.path().contains("/high/") {
                            &high_init
                        } else {
                            &low_init
                        };
                        engine
                            .track_input(role, MediaRequest::Init)
                            .push(bytes, now, &mut NoopTap, &mut out)
                            .unwrap();
                        engine.note_init_fetched(role, init);
                    }
                    HlsAction::FetchSegment { role, url, msn, .. } => {
                        let idx = (msn - 10) as usize;
                        let bytes = if url.path().contains("/high/") {
                            &high_segs[idx]
                        } else {
                            &low_segs[idx]
                        };
                        engine
                            .track_input(role, MediaRequest::Media(msn))
                            .push(bytes, now, &mut NoopTap, &mut out)
                            .unwrap();
                        engine.note_segment_fetched(role, msn);
                        return msn;
                    }
                    other => panic!("unexpected action: {other:?}"),
                }
            }
        };

        assert_eq!(step_media(&mut engine), 10);
        assert!(engine.set_preferred_layer(Some(mid_layer.into())));
        assert_eq!(step_media(&mut engine), 11);
        assert!(engine.set_preferred_layer(Some(initial_layer.into())));
        assert_eq!(step_media(&mut engine), 12);
        assert_eq!(engine.next_action(), HlsAction::Finished);
        engine.finish_eof().unwrap();

        let video_times: Vec<(u64, u64)> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(|f| {
                (
                    f.frame.get_decode_timestamp_ns(),
                    f.frame.get_presentation_timestamp_ns(),
                )
            })
            .collect();
        assert_eq!(
            video_times.len(),
            12,
            "all 12 frames across MSN 10..=12 must be delivered without dropping leading IDRs (start_high={start_high})"
        );
        for pair in video_times.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "DTS must stay strictly monotonic across HLS segment-boundary switches (start_high={start_high}): {video_times:?}"
            );
        }
        for &(dts, pts) in &video_times {
            assert!(dts <= pts, "DTS ({dts}) exceeded PTS ({pts})");
        }
    }
}

#[test]
fn hls_discontinuity_variant_switch_and_lagging_muxed_to_split_keep_epoch_clocks_aligned() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const PFRAME: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(PFRAME)).unwrap();

    let build_video_only = |video_preroll_ms: u64| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 20_000_000,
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
        let mut frags = Vec::new();
        for step in 0..8u64 {
            let t_ms = step * 50;
            let key = step % 4 == 0;
            for ch in mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::new(
                            (t_ms + video_preroll_ms) * 1_000_000,
                            t_ms * 1_000_000,
                        ),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![if key { idr.clone() } else { pframe.clone() }],
                    },
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frags.push(ch.bytes);
            }
        }
        let init = rewrite_moov_elst(&init.unwrap(), (video_preroll_ms * 90) as i64);
        let segs = [0..4, 4..8]
            .into_iter()
            .map(|r| Bytes::from(frags[r].concat()))
            .collect();
        (init, segs)
    };

    let build_audio_only = |audio_preroll_ms: u64| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: false,
            expect_audio: true,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 20_000_000,
            ..Default::default()
        })
        .unwrap();
        let opus_cfg = AudioConfig::Opus(OpusConfig::default());
        mux.push_frame_traced(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_cfg.audio_format().unwrap(),
            config: Box::new(opus_cfg),
        })
        .unwrap();
        let mut init = None;
        let mut frags = Vec::new();
        for step in 0..8u64 {
            let t_ms = step * 50;
            for ch in mux
                .push_frame_traced(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        t_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frags.push(ch.bytes);
            }
        }
        let init = rewrite_moov_elst(&init.unwrap(), (audio_preroll_ms * 48) as i64);
        let segs = [0..4, 4..8]
            .into_iter()
            .map(|r| Bytes::from(frags[r].concat()))
            .collect();
        (init, segs)
    };

    let build_muxed = |video_preroll_ms: u64| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: true,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 20_000_000,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame_traced(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
        let opus_cfg = AudioConfig::Opus(OpusConfig::default());
        mux.push_frame_traced(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_cfg.audio_format().unwrap(),
            config: Box::new(opus_cfg),
        })
        .unwrap();
        let mut init = None;
        let mut frags = Vec::new();
        for step in 0..8u64 {
            let t_ms = step * 50;
            let key = step % 4 == 0;
            for ch in mux
                .push_frame_traced(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        t_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
            for ch in mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::new(
                            (t_ms + video_preroll_ms) * 1_000_000,
                            t_ms * 1_000_000,
                        ),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![if key { idr.clone() } else { pframe.clone() }],
                    },
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frags.push(ch.bytes);
            }
        }
        let init = rewrite_moov_elst(&init.unwrap(), (video_preroll_ms * 90) as i64);
        let segs = [0..4, 4..8]
            .into_iter()
            .map(|r| Bytes::from(frags[r].concat()))
            .collect();
        (init, segs)
    };

    // 1. Variant switch (`high` 100ms -> `low` 50ms, shared audio group `a` 20ms) right at an
    //    `#EXT-X-DISCONTINUITY` boundary (`disc_seq = 0 -> 1`, fresh `tfdt = 0` clip in `disc_seq = 1`).
    //    `disc_seq = 0`'s `100ms` shift MUST NOT leak into `disc_seq = 1`, AND `low`'s `50ms` `elst`
    //    preroll in `disc_seq = 1` MUST be preserved and paired onto `audio`!
    let (v_100_init, v_100_segs) = build_video_only(100);
    let (v_50_init, v_50_segs) = build_video_only(50);
    let (v_0_init, v_0_segs) = build_video_only(0);
    let (a_20_init, a_20_segs) = build_audio_only(20);

    let shared_audio_master = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"A\",DEFAULT=YES,URI=\"a/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=500,AUDIO=\"a\"
layers/low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1500,AUDIO=\"a\"
layers/high/index.m3u8
";
    let disc_vod = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
                    #EXT-X-MAP:URI=\"init0.mp4\"\n#EXTINF:1,\n10.m4s\n\
                    #EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:1,\n11.m4s\n#EXT-X-ENDLIST\n";

    let mut disc_eng = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("high".into()),
        Default::default(),
    )
    .with_require_complete(true);
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    disc_eng
        .schedule_playlist_for(Primary, &master, shared_audio_master)
        .unwrap();
    for _ in 0..2 {
        let HlsAction::FetchPlaylist { role, url } = disc_eng.next_action() else {
            panic!()
        };
        disc_eng
            .schedule_playlist_for(role, &url, disc_vod)
            .unwrap();
    }

    let now = Instant::now();
    let mut disc_0_out = Vec::new();
    let mut disc_1_out = Vec::new();
    let mut switched = false;
    loop {
        match disc_eng.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchPlaylist { role, url } => {
                disc_eng
                    .schedule_playlist_for(role, &url, disc_vod)
                    .unwrap();
            }
            HlsAction::FetchInit { role, init } => {
                let bytes = match role {
                    Audio => &a_20_init,
                    Primary if init.url.path().contains("/high/") => &v_100_init,
                    Primary => &v_50_init,
                };
                let target = if init.discontinuity_sequence == 0 {
                    &mut disc_0_out
                } else {
                    &mut disc_1_out
                };
                disc_eng
                    .track_input(role, MediaRequest::Init)
                    .push(bytes, now, &mut NoopTap, target)
                    .unwrap();
                disc_eng.note_init_fetched(role, init);
            }
            HlsAction::FetchSegment { role, msn, .. } => {
                // Both MSN 10 (disc 0) and MSN 11 (disc 1) start a fresh clip at `tfdt = 0`!
                let bytes = match role {
                    Audio => &a_20_segs[0],
                    Primary if msn == 10 => &v_100_segs[0],
                    Primary => &v_50_segs[0],
                };
                let target = if msn == 10 {
                    &mut disc_0_out
                } else {
                    &mut disc_1_out
                };
                disc_eng
                    .track_input(role, MediaRequest::Media(msn))
                    .push(bytes, now, &mut NoopTap, target)
                    .unwrap();
                disc_eng.note_segment_fetched(role, msn);
                if msn == 10 && role == Audio && !switched {
                    switched = true;
                    assert!(disc_eng.set_preferred_layer(Some("low".into())));
                }
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    disc_eng.finish_eof().unwrap();

    let pts_ms = |frames: &[SequencedMediaFrame], want_video: bool| -> Vec<u64> {
        frames
            .iter()
            .filter(|f| {
                if want_video {
                    matches!(f.frame, MediaFrame::Video { .. })
                } else {
                    matches!(f.frame, MediaFrame::Audio { .. })
                }
            })
            .map(|f| f.frame.get_presentation_timestamp_ns() / 1_000_000)
            .collect()
    };
    let dts_ms = |frames: &[SequencedMediaFrame], want_video: bool| -> Vec<u64> {
        frames
            .iter()
            .filter(|f| {
                if want_video {
                    matches!(f.frame, MediaFrame::Video { .. })
                } else {
                    matches!(f.frame, MediaFrame::Audio { .. })
                }
            })
            .map(|f| f.frame.get_decode_timestamp_ns() / 1_000_000)
            .collect()
    };
    // `disc_seq = 0` used `max(100ms, 20ms) = 100ms` shift (`video` = `0..150 + 100 = 100..250ms` PTS,
    // `0..150ms` DTS; `audio` = `0..150 - 20 + 100 = 80..230ms`).
    assert_eq!(dts_ms(&disc_0_out, true), vec![0, 50, 100, 150]);
    assert_eq!(pts_ms(&disc_0_out, true), vec![100, 150, 200, 250]);
    assert_eq!(pts_ms(&disc_0_out, false), vec![80, 130, 180, 230]);
    // `disc_seq = 1` reset timelines BEFORE parsing `init1.mp4` and paired `max(50ms, 20ms) = 50ms`
    // (`video` = `0..150 + 50 = 50..200ms` PTS, `0..150ms` DTS; `audio` = `-20 + 50 = 30..180ms`,
    // NOT `80ms` leaked from `disc_seq = 0` and NOT `0ms`)!
    assert_eq!(dts_ms(&disc_1_out, true), vec![0, 50, 100, 150]);
    assert_eq!(pts_ms(&disc_1_out, true), vec![50, 100, 150, 200]);
    assert_eq!(pts_ms(&disc_1_out, false), vec![30, 80, 130, 180]);

    // 2. Live `muxed` (`100ms` preroll) -> `split` (`0ms` video + `20ms` external audio) when
    //    `split` video playlist still only lists MSN 10 (`primary.committed_init == None`) while
    //    external `audio` already lists MSN 11 and fetches its `#EXT-X-MAP` + MSN 11 first.
    let (mux_100_init, mux_100_segs) = build_muxed(100);
    let live_ten = playlist(TEN);
    let live_eleven = playlist("#EXTINF:1,\n10.m4s\n#EXTINF:1,\n11.m4s\n#EXT-X-ENDLIST\n");

    let mut live_eng = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("high".into()),
        Default::default(),
    );
    live_eng
        .schedule_playlist_for(Primary, &master, MASTER)
        .unwrap();
    let HlsAction::FetchPlaylist { role, url } = live_eng.next_action() else {
        panic!()
    };
    live_eng
        .schedule_playlist_for(role, &url, &live_ten)
        .unwrap();

    let mut live_out = Vec::new();
    let HlsAction::FetchInit { role, init } = live_eng.next_action() else {
        panic!()
    };
    live_eng
        .track_input(role, MediaRequest::Init)
        .push(&mux_100_init, now, &mut NoopTap, &mut live_out)
        .unwrap();
    live_eng.note_init_fetched(role, init);

    let HlsAction::FetchSegment { role, msn, .. } = live_eng.next_action() else {
        panic!()
    };
    assert_eq!((role, msn), (Primary, 10));
    live_eng
        .track_input(role, MediaRequest::Media(msn))
        .push(&mux_100_segs[0], now, &mut NoopTap, &mut live_out)
        .unwrap();
    live_eng.note_segment_fetched(role, msn);

    // Switch to `split`: `split` video playlist lags at MSN 10 (no actions queued, `primary.committed_init` is `None`),
    // while `a/index.m3u8` already has MSN 11!
    assert!(live_eng.set_preferred_layer(Some("split".into())));
    for _ in 0..2 {
        let HlsAction::FetchPlaylist { role, url } = live_eng.next_action() else {
            panic!()
        };
        let body = if role == Primary {
            &live_ten
        } else {
            &live_eleven
        };
        live_eng.schedule_playlist_for(role, &url, body).unwrap();
    }

    live_out.clear();
    loop {
        match live_eng.next_action() {
            HlsAction::Finished => break,
            HlsAction::WaitThenReload { role, url, .. }
            | HlsAction::FetchPlaylist { role, url } => {
                live_eng
                    .schedule_playlist_for(role, &url, &live_eleven)
                    .unwrap();
            }
            HlsAction::FetchInit { role, init } => {
                let bytes = if role == Audio { &a_20_init } else { &v_0_init };
                live_eng
                    .track_input(role, MediaRequest::Init)
                    .push(bytes, now, &mut NoopTap, &mut live_out)
                    .unwrap();
                live_eng.note_init_fetched(role, init);
            }
            HlsAction::FetchSegment { role, msn, .. } => {
                assert_eq!(msn, 11);
                let bytes = if role == Audio {
                    &a_20_segs[1]
                } else {
                    &v_0_segs[1]
                };
                live_eng
                    .track_input(role, MediaRequest::Media(msn))
                    .push(bytes, now, &mut NoopTap, &mut live_out)
                    .unwrap();
                live_eng.note_segment_fetched(role, msn);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    live_eng.finish_eof().unwrap();

    // Both `audio` (`200..350ms - 20ms elst + 100ms committed shift = 280..430ms`) and `split` video
    // (`200..350ms + 100ms committed shift = 300..450ms`) share the committed `100ms` presentation clock!
    assert_eq!(pts_ms(&live_out, false), vec![280, 330, 380, 430]);
    assert_eq!(pts_ms(&live_out, true), vec![300, 350, 400, 450]);
}

#[test]
fn first_gap_before_playable_audio_still_reserves_its_preroll() {
    for audio in [
        "#EXT-X-GAP\n#EXTINF:1,\n10.m4s\n#EXTINF:1,\n11.m4s\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"10.0\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"10.1\",INDEPENDENT=YES\n#EXTINF:1,\n10.m4s\n#EXT-X-ENDLIST\n",
    ] {
        let mut p = Playback::start(false, TEN, Some(audio));
        p.audio.0 = rewrite_moov_elst(&p.audio.0, 960);
        p.start_primary();
        let first_video = p
            .out
            .iter()
            .find(|item| matches!(item.frame, MediaFrame::Video { .. }))
            .unwrap();
        assert_eq!(first_video.frame.get_decode_timestamp_ns(), 20_000_000);
    }
}

#[test]
fn discontinuity_waits_for_the_other_live_snapshot_even_after_an_unchanged_reload() {
    let boundary =
        "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"new.mp4\"\n#EXTINF:1,\n11.m4s\n#EXT-X-ENDLIST\n";
    let longer = "#EXTINF:1.005333,\n10.m4s\n";
    for lagging in [Audio, Primary] {
        let ahead = format!("{TEN}{boundary}");
        let (v, a) = if lagging == Audio {
            (ahead.as_str(), longer)
        } else {
            (longer, ahead.as_str())
        };
        let mut p = Playback::start(true, v, Some(a));
        p.consume(4);
        p.out.clear();
        // Both tracks restart at tfdt=0. Only the new audio init has a 20ms trim.
        p.audio.0 = rewrite_moov_elst(&p.audio.0, 960);
        for chunks in [&mut p.video.1, &mut p.audio.1] {
            chunks.swap(0, 2);
            chunks.swap(1, 3);
        }
        let mut reloads = 0;
        p.finish(|role, _| {
            assert_eq!(role, lagging);
            reloads += 1;
            if reloads == 1 {
                playlist(longer)
            } else {
                playlist(&format!("{longer}{boundary}"))
            }
        });
        assert_eq!(reloads, 2);
        for (video, start) in [(true, 20_000_000), (false, 0)] {
            let timestamps: Vec<_> = p
                .out
                .iter()
                .filter(|item| {
                    matches!(
                        (&item.frame, video),
                        (MediaFrame::Video { .. }, true) | (MediaFrame::Audio { .. }, false)
                    )
                })
                .map(|item| item.frame.get_decode_timestamp_ns())
                .collect();
            assert_eq!(
                timestamps,
                (0..50).map(|n| start + n * 20_000_000).collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn subtitle_group_changes_only_on_committed_variant_and_can_restart_at_zero() {
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    let body = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s1",NAME="English",LANGUAGE="en",URI="text.m3u8?rendition=one"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s2",NAME="English",LANGUAGE="en",URI="text.m3u8?rendition=two"
#EXT-X-STREAM-INF:BANDWIDTH=500,SUBTITLES="s1"
layers/low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=700,SUBTITLES="s2"
layers/high/index.m3u8
"#;
    let mut engine = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_pull_subtitles(true);
    engine
        .schedule_playlist_for(Primary, &master, body)
        .unwrap();
    let HlsAction::FetchPlaylist { url, .. } = engine.next_action() else {
        panic!("low")
    };
    engine
        .schedule_playlist_for(Primary, &url, &playlist(VOD))
        .unwrap();
    let old = engine.take_pending_subtitle_playlist().unwrap();
    assert_eq!(old.query(), Some("rendition=one"));
    let subtitles = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n0.vtt\n#EXT-X-ENDLIST\n";
    engine.schedule_subtitle_playlist(&old, subtitles).unwrap();
    assert_eq!(engine.take_pending_subtitle_segment().unwrap().0, 0);
    engine.note_subtitle_segment_fetched(0);

    assert!(engine.set_preferred_layer(Some("high".into())));
    assert!(engine.take_pending_subtitle_playlist().is_none());
    assert!(engine.set_preferred_layer(Some("low".into())));
    engine.schedule_subtitle_playlist(&old, subtitles).unwrap();
    assert!(engine.take_pending_subtitle_segment().is_none());

    assert!(engine.set_preferred_layer(Some("high".into())));
    let HlsAction::FetchPlaylist { url, .. } = engine.next_action() else {
        panic!("candidate")
    };
    engine
        .schedule_playlist_for(Primary, &url, &playlist(VOD))
        .unwrap();
    let new = engine.take_pending_subtitle_playlist().unwrap();
    assert_eq!(new.query(), Some("rendition=two"));
    engine.schedule_subtitle_playlist(&new, subtitles).unwrap();
    assert_eq!(engine.take_pending_subtitle_segment().unwrap().0, 0);
}
