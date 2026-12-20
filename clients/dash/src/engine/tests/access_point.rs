//! Decode real fragments to prove the proposed switch point before committing it.
use super::*;

pub(super) fn layer_fragments(
    pto_ms: u64,
    boundaries: &[u64],
    dependent: &[u64],
) -> (Bytes, Vec<Bytes>) {
    use mp4_adapter::live::FragmentMode;

    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

    let pframe = NalUnit::decode_exact(Bytes::from_static(&[0x41, 0x9A, 0x24, 0x6C])).unwrap();
    let max_end_ms = pto_ms + boundaries.last().unwrap();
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
        config: Box::new(VideoConfig::from(avcc)),
        layer_id: None,
    })
    .unwrap();
    let mut init = None;
    let mut frame_frags = Vec::new();
    let mut t = 0u64;
    while t < max_end_ms {
        let key = t < pto_ms || !dependent.contains(&(t - pto_ms));
        for ch in mux
            .push_frame_traced(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(t * 1_000_000),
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
    let segments = boundaries
        .windows(2)
        .map(|pair| {
            let start = ((pto_ms + pair[0]) / 50) as usize;
            let end = ((pto_ms + pair[1]) / 50) as usize;
            Bytes::from(frame_frags[start..end].concat())
        })
        .collect();
    (init.unwrap(), segments)
}

#[derive(Clone, Copy)]
enum SwitchBoundary {
    Decodable,
    Dependent,
    AlignedDependent,
    DuringRetry,
    FinalManifest,
}

fn overlapping_switch(low_pto: u64, high_pto: u64, boundary: SwitchBoundary, ordered: bool) {
    use client_utils::tap::NoopTap;

    let dependent = !matches!(boundary, SwitchBoundary::Decodable);
    let url = Url::parse("https://example.org/live.mpd").unwrap();
    let (low_init, low) = layer_fragments(low_pto, &[0, 200, 300, 500], &[]);
    let aligned = matches!(boundary, SwitchBoundary::AlignedDependent);
    let high_start = if aligned { 200 } else { 100 };
    let (high_init, high) = layer_fragments(
        high_pto,
        &[0, high_start, 300, 500],
        if dependent {
            &[150, 200, 250, 350, 400, 450]
        } else {
            &[]
        },
    );
    let first_duration = high_start * 90;
    let second_duration = (300 - high_start) * 90;
    let high_pto = high_pto * 90;
    let mpd = format!(
        r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.5S">
      <Period id="p0" duration="PT0.5S">
        <AdaptationSet contentType="video" segmentAlignment="false">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" presentationTimeOffset="{low_pto}" initialization="low-init.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="{low_pto}" d="200"/><S d="100"/><S d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="1500">
            <SegmentTemplate timescale="90000" startNumber="10" presentationTimeOffset="{high_pto}" initialization="high-init.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="{high_pto}" d="{first_duration}"/><S d="{second_duration}"/><S d="18000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#
    );
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(ordered);
    if matches!(boundary, SwitchBoundary::FinalManifest) {
        // The active layer publishes its final two segments only in the
        // refreshed, now static MPD.
        let live = mpd
            .replace("static", "dynamic")
            .replace(r#"<S d="100"/><S d="200"/>"#, "");
        e.schedule_manifest_at(&url, &live, 0).unwrap();
    } else {
        e.schedule_manifest_at(&url, &mpd, 0).unwrap();
    }
    let mut tap = NoopTap;
    let mut delivered = Vec::new();
    let mut fetch = |e: &mut DashPullEngine, path: &str, bytes: &[u8]| {
        let action = e.next_action().unwrap();
        let (role, url, number) = match action {
            DashAction::FetchInit { role, url } => (role, url, None),
            DashAction::FetchSegment {
                role, url, number, ..
            } => (role, url, Some(number)),
            other => panic!("expected {path}, got {other:?}"),
        };
        assert_eq!(url.path(), path);
        let mut input = e.track_input(role, false);
        for piece in bytes.chunks(71) {
            input
                .push(piece, Instant::now(), &mut tap, &mut delivered)
                .unwrap();
        }
        if let Some(number) = number {
            e.note_segment_fetched(role, number).unwrap();
        } else {
            e.note_init_fetched(role, &url);
        }
        delivered.len()
    };
    fetch(&mut e, "/low-init.mp4", &low_init);
    let before = fetch(&mut e, "/low-1.m4s", &low[0]);
    if matches!(boundary, SwitchBoundary::DuringRetry) {
        let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
            panic!("expected the next low segment");
        };
        e.schedule_missing_segment(role, number).unwrap();
    }
    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    match boundary {
        SwitchBoundary::DuringRetry => {
            assert!(matches!(
                e.next_action().unwrap(),
                DashAction::WaitThenReload { .. }
            ));
            e.schedule_manifest_at(&url, &mpd, 0).unwrap();
        }
        SwitchBoundary::FinalManifest => {
            assert!(matches!(
                e.next_action().unwrap(),
                DashAction::FetchManifest(_)
            ));
            e.schedule_manifest_at(&url, &mpd, 0).unwrap();
        }
        _ => {}
    }
    fetch(&mut e, "/high-init.mp4", &high_init);
    let after = fetch(&mut e, "/high-11.m4s", &high[1]);
    if dependent {
        // A trimmed IDR or an aligned segment starting mid-GOP both require
        // low for [200, 300) before the next random access point.
        assert_eq!(before, after, "no leaked candidate config or P-frames");
        assert_eq!(e.preferred_layer.as_deref(), Some("low"));
        fetch(&mut e, "/low-2.m4s", &low[1]);
        fetch(&mut e, "/high-init.mp4", &high_init);
    }
    fetch(&mut e, "/high-12.m4s", &high[2]);
    assert_eq!(e.next_action().unwrap(), DashAction::Finished);
    e.finish_eof().unwrap();
    assert_eq!(e.segments_skipped(), 0);
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));
    let dts_ms: Vec<_> = delivered
        .iter()
        .filter(|item| matches!(item.frame, MediaFrame::Video { .. }))
        .map(|item| item.frame.get_decode_timestamp_ns() / 1_000_000)
        .collect();
    assert_eq!(
        dts_ms,
        (0..10).map(|n| low_pto + n * 50).collect::<Vec<_>>()
    );
}

#[test]
fn overlapping_samples_use_the_original_output_clock_across_pto_changes() {
    for ordered in [true, false] {
        for (low, high) in [(1000, 0), (0, 1000), (0, 0)] {
            overlapping_switch(low, high, SwitchBoundary::Decodable, ordered);
        }
    }
}

#[test]
fn overlapping_gop_keeps_the_active_decoder_until_the_next_safe_switch() {
    for ordered in [true, false] {
        overlapping_switch(0, 0, SwitchBoundary::Dependent, ordered);
    }
}

#[test]
fn an_aligned_segment_can_still_start_with_a_dependent_sample() {
    for ordered in [true, false] {
        overlapping_switch(1000, 0, SwitchBoundary::AlignedDependent, ordered);
    }
}

#[test]
fn overlapping_switch_during_retry_preserves_the_decoder_and_backoff() {
    for ordered in [true, false] {
        overlapping_switch(1000, 0, SwitchBoundary::DuringRetry, ordered);
    }
}

#[test]
fn rejected_switch_uses_the_final_manifest_to_resume_the_active_layer() {
    for ordered in [true, false] {
        overlapping_switch(1000, 0, SwitchBoundary::FinalManifest, ordered);
    }
}

#[test]
fn accepted_probe_is_included_in_reports_and_rejected_cte_chunks_stay_isolated() {
    let url = Url::parse("https://example.org/stream.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT2S" minBufferTime="PT1S">
      <Period id="p0" duration="PT2S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1"
          initialization="$RepresentationID$.mp4" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let (low_init, low_segs) = layer_fragments(0, &[0, 1000, 2000], &[]);
    let (high_init, high_segs) = layer_fragments(0, &[0, 1000, 2000], &[]);
    let now = Instant::now();
    let mut tap = client_utils::tap::NoopTap;
    let mut out = Vec::new();

    // 1. Accepted CTE probe stopped mid-segment is counted in report accessors.
    let mut e = DashPullEngine::new(
        DashPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    );
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&low_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&low_segs[0], now, &mut tap, &mut out)
        .unwrap();
    e.note_segment_fetched(role, number).unwrap();

    let boxes_before = e.boxes_received();
    let frames_before = e.frames_emitted();
    let bytes_before = e.bytes_received();
    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, true)
        .push(&high_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, .. } = e.next_action().unwrap() else {
        panic!()
    };
    {
        let mut input = e.track_input(role, true);
        if let Some(c) = input.chunk_counter.as_deref_mut() {
            *c = c.saturating_add(1);
        }
        input.push(&high_segs[1], now, &mut tap, &mut out).unwrap();
    }
    // Stopped mid-segment before note_segment_fetched: accepted probe stats MUST appear in report!
    assert_eq!(e.chunks_received(), 1);
    assert!(e.boxes_received() > boxes_before);
    assert!(e.frames_emitted() > frames_before);
    assert!(e.bytes_received() > bytes_before);
    assert!(e.file_info().is_some());

    // 2. Rejected CTE probe does NOT leak chunk counts into engine.chunks_received().
    let mut e2 = DashPullEngine::new(
        DashPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    );
    e2.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e2.next_action().unwrap() else {
        panic!()
    };
    e2.track_input(role, false)
        .push(&low_init, now, &mut tap, &mut out)
        .unwrap();
    e2.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = e2.next_action().unwrap() else {
        panic!()
    };
    e2.track_input(role, false)
        .push(&low_segs[0], now, &mut tap, &mut out)
        .unwrap();
    e2.note_segment_fetched(role, number).unwrap();

    assert!(e2.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchInit { role, url: init } = e2.next_action().unwrap() else {
        panic!()
    };
    e2.track_input(role, true)
        .push(&high_init, now, &mut tap, &mut out)
        .unwrap();
    e2.note_init_fetched(role, &init);
    {
        let mut input = e2.track_input(DashTrackRole::Primary, true);
        if let Some(c) = input.chunk_counter.as_deref_mut() {
            *c = c.saturating_add(3);
        }
    }
    e2.reject_probe_response(httpfmp4_client::segmented::SegmentKind::Media, None)
        .unwrap();
    assert_eq!(e2.chunks_received(), 0);
}

#[test]
fn real_fmp4_multi_period_delivery_and_multi_eviction_keep_monotonic_clock() {
    let url = Url::parse("https://example.org/multi.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT4S" minBufferTime="PT1S">
      <Period id="p0" start="PT0S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="2000" startNumber="1"
            initialization="p0.mp4" media="p0-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
      </Period>
      <Period id="p1" start="PT2S" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" duration="2000" startNumber="1"
            initialization="p1.mp4" media="p1-$Number$.m4s"/>
          <Representation id="low" bandwidth="100"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let (p0_init, p0_segs) = layer_fragments(0, &[0, 2000], &[]);
    let (p1_init, p1_segs) = layer_fragments(0, &[0, 2000], &[]);
    let now = Instant::now();
    let mut tap = client_utils::tap::NoopTap;
    let mut out = Vec::new();

    // 1. Real fMP4 delivery across Period 0 -> Period 1 (even if segment_intervals was pruned
    //    before note_segment_fetched so progress.max_timestamp() is the sole media evidence).
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&p0_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&p0_segs[0], now, &mut tap, &mut out)
        .unwrap();
    // Simulate sliding-window pruning of `segment_intervals` before response commit.
    e.primary.schedule.segment_intervals.clear();
    e.note_segment_fetched(role, number).unwrap();
    assert!(e.primary.schedule.consumed_media_end.is_none());
    assert!(e.primary.schedule.progress.max_timestamp().is_some());
    let p0_video_count = out
        .iter()
        .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
        .count();
    assert!(p0_video_count > 0);

    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    assert_eq!(init.path(), "/p1.mp4");
    e.track_input(role, false)
        .push(&p1_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&p1_segs[0], now, &mut tap, &mut out)
        .unwrap();
    e.note_segment_fetched(role, number).unwrap();

    let video_dts: Vec<u64> = out
        .iter()
        .filter_map(|f| match f.frame {
            MediaFrame::Video { .. } => Some(f.frame.get_decode_timestamp_ns()),
            _ => None,
        })
        .collect();
    assert!(video_dts.len() > p0_video_count);
    for pair in video_dts.windows(2) {
        assert!(
            pair[0] < pair[1],
            "non-monotonic video DTS across Period boundary: {} >= {}",
            pair[0],
            pair[1]
        );
    }
    assert!(video_dts[p0_video_count] >= 2_000_000_000);

    // 2. Multi-Period live eviction (p0=2s and p1=3s both evicted; p2 omits @start) advances
    //    anchor by the full 5s evicted span, not just p0's 2s active_duration.
    let dyn_mpd_1 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" duration="PT2S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="p0-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
      </AdaptationSet></Period>
      <Period id="p1" duration="PT3S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="3000" startNumber="1" media="p1-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let dyn_mpd_2 = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p2" duration="PT2S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="p2-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut ed = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    ed.schedule_manifest_at(&url, dyn_mpd_1, 2_500).unwrap();
    take_segment(&mut ed, "/p0-1.m4s");
    ed.schedule_manifest_at(&url, dyn_mpd_2, 7_500).unwrap();
    assert_eq!(ed.primary.schedule.timestamp_shift_ns, 5_000_000_000);
}

#[test]
fn superseding_an_accepted_probe_retains_stats_and_clipped_new_period_does_not_probe_stale_demux() {
    let url = Url::parse("https://example.org/stream.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" mediaPresentationDuration="PT3S" minBufferTime="PT1S">
      <Period id="p0" duration="PT3S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1"
          initialization="$RepresentationID$.mp4" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
        <Representation id="ultra" bandwidth="400"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let (low_init, low_segs) = layer_fragments(0, &[0, 1000, 2000, 3000], &[]);
    let (high_init, high_segs) = layer_fragments(0, &[0, 1000, 2000, 3000], &[]);
    let now = Instant::now();
    let mut tap = client_utils::tap::NoopTap;
    let mut out = Vec::new();

    // 1. Direct set_preferred_layer("ultra") after probe("high") is accepted (before EOF)
    //    adopts probe's demux stats, chunk count, and progress watermark rather than dropping them.
    let mut e = DashPullEngine::new(
        DashPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    );
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&low_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, false)
        .push(&low_segs[0], now, &mut tap, &mut out)
        .unwrap();
    e.note_segment_fetched(role, number).unwrap();

    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    let DashAction::FetchInit { role, url: init } = e.next_action().unwrap() else {
        panic!()
    };
    e.track_input(role, true)
        .push(&high_init, now, &mut tap, &mut out)
        .unwrap();
    e.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, .. } = e.next_action().unwrap() else {
        panic!()
    };
    {
        let mut input = e.track_input(role, true);
        if let Some(c) = input.chunk_counter.as_deref_mut() {
            *c = c.saturating_add(2);
        }
        input.push(&high_segs[1], now, &mut tap, &mut out).unwrap();
    }
    let boxes_with_accepted = e.boxes_received();
    let frames_with_accepted = e.frames_emitted();
    let bytes_with_accepted = e.bytes_received();
    assert_eq!(e.chunks_received(), 2);

    // Supersede mid-segment with "ultra": accepted "high" stats and progress must survive!
    assert!(e.set_preferred_layer(Some("ultra".into())).unwrap());
    assert_eq!(e.preferred_layer.as_deref(), Some("high"));
    assert_eq!(e.chunks_received(), 2);
    assert_eq!(e.boxes_received(), boxes_with_accepted);
    assert_eq!(e.frames_emitted(), frames_with_accepted);
    assert_eq!(e.bytes_received(), bytes_with_accepted);
    assert!(
        e.primary.schedule.progress.max_timestamp().unwrap() >= 1_000_000_000,
        "accepted probe progress watermark must be retained on primary"
    );

    // 2. Entering dynamic Period 1 on a clipped window (`startNumber=1`, `available=[5]`) after
    //    Period 0 decoded real video must commit "high" directly, NOT probe Period 0's stale demux.
    let p0_dyn = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" timeShiftBufferDepth="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S" duration="PT1S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1"
          initialization="$RepresentationID$-p0.mp4" media="$RepresentationID$-p0-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let p1_clipped_dyn = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" timeShiftBufferDepth="PT1S"
      availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p1" start="PT1S" duration="PT6S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1"
          initialization="$RepresentationID$-p1.mp4" media="$RepresentationID$-p1-$Number$.m4s"/>
        <Representation id="low" bandwidth="100"/>
        <Representation id="high" bandwidth="200"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let mut ec = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    ec.schedule_manifest_at(&url, p0_dyn, 1_500).unwrap();
    let DashAction::FetchInit { role, url: init } = ec.next_action().unwrap() else {
        panic!()
    };
    ec.track_input(role, false)
        .push(&low_init, now, &mut tap, &mut out)
        .unwrap();
    ec.note_init_fetched(role, &init);
    let DashAction::FetchSegment { role, number, .. } = ec.next_action().unwrap() else {
        panic!()
    };
    ec.track_input(role, false)
        .push(&low_segs[0], now, &mut tap, &mut out)
        .unwrap();
    ec.note_segment_fetched(role, number).unwrap();
    assert!(ec.primary.demux.file_info().is_some());

    ec.pending_layer = Some(switch::PendingLayer::AfterPrimary(Some("high".into())));
    // At t=6.5s, p1 is clipped to segment 5 (consumed_media_end = Some(4s)), with 0 p1 segments delivered.
    ec.schedule_manifest_at(&url, p1_clipped_dyn, 6_500)
        .unwrap();
    assert_eq!(ec.preferred_layer.as_deref(), Some("high"));
    assert!(
        ec.pending_layer.is_none(),
        "fresh Period entry must commit directly instead of probing Period 0's stale demux"
    );
}
