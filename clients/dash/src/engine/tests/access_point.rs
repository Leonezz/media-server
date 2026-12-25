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

fn rewrite_moov_elst(init: &[u8], track_idx: usize, media_time: i64) -> Bytes {
    use mp4_formats::{
        boxes::{EditBox, EditListBox, EditListEntry, MovieBox},
        fourcc::FourCC,
        header::{BoxHeader, FullBoxHeader, encode_box},
    };
    use wire_codec::ByteReader;

    let mut reader = ByteReader::from_slice(init);
    let mut out = Vec::new();
    while reader.has_remaining() {
        let start = init.len() - reader.remaining();
        let hdr = BoxHeader::decode(&mut reader).unwrap();
        let body_len = hdr.payload_size.unwrap() as usize;
        let body = reader.read_bytes(body_len).unwrap();
        if hdr.box_type == FourCC::MOOV {
            let mut movie = MovieBox::decode_exact(body).unwrap();
            movie.tracks[track_idx].edts = Some(EditBox {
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

fn bframe_layer_fragments(boundaries: &[u64], dependent_pts_ms: &[u64]) -> (Bytes, Vec<Bytes>) {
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

    // Unedited track timeline has `PTS = DTS + 100ms` (2-frame B-frame preroll @ 50ms/frame);
    // attaching `elst.media_time = 9000` (100ms @ 90kHz) shifts edited `PTS` back to `[0, max_end)`
    // and edited `DTS` to `[-100ms, max_end - 100ms)`.
    let preroll_ms = 100u64;
    let max_end_ms = *boundaries.last().unwrap();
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
    let mut dts_ms = 0u64;
    while dts_ms < max_end_ms {
        let edited_pts_ms = dts_ms;
        let unedited_pts_ms = dts_ms + preroll_ms;
        let key = !dependent_pts_ms.contains(&edited_pts_ms);
        for ch in mux
            .push_frame_traced(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::new(unedited_pts_ms * 1_000_000, dts_ms * 1_000_000),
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
        dts_ms += 50;
    }
    for ch in mux.flush_traced().unwrap() {
        if ch.is_init {
            init = Some(ch.bytes);
        } else {
            frame_frags.push(ch.bytes);
        }
    }
    let init = rewrite_moov_elst(&init.unwrap(), 0, 9_000);
    let segments = boundaries
        .windows(2)
        .map(|pair| {
            let start = (pair[0] / 50) as usize;
            let end = (pair[1] / 50) as usize;
            Bytes::from(frame_frags[start..end].concat())
        })
        .collect();
    (init, segments)
}

#[test]
fn switching_to_higher_preroll_bframe_layer_drops_overlaps_and_survives_short_segments() {
    use client_utils::tap::NoopTap;

    let url = Url::parse("https://example.org/live.mpd").unwrap();
    // `low` has 0 B-frames (`[0, 200), [200, 250), [250, 400)`).
    let (low_init, low) = layer_fragments(0, &[0, 200, 250, 400], &[]);
    // `high` has 100ms `elst` B-frame preroll; segment 11 (`[100, 250)`) overlaps `[100, 200)` with
    // dependent P-frames at `100ms` & `150ms`, then carries ONLY 1 unseen frame: IDR at `PTS = 200ms`
    // (`edited DTS = 100ms <= low's last DTS 150ms`), followed by segment 12 (`[250, 400)`) starting
    // with dependent frames at `edited DTS = 150ms` (still `<= IDR's paced DTS`)!
    let (high_init, high) = bframe_layer_fragments(&[0, 100, 250, 400], &[100, 150, 250, 300, 350]);
    let mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.4S">
      <Period id="p0" duration="PT0.4S">
        <AdaptationSet contentType="video" segmentAlignment="false">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="low-init.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/><S d="50"/><S d="150"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="10" initialization="high-init.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="100"/><S d="150"/><S d="150"/></SegmentTimeline>
            </SegmentTemplate>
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
        let mut tap = NoopTap;
        let mut delivered = Vec::new();
        let mut fetch = |e: &mut DashPullEngine, path: &str, bytes: &[u8]| {
            let action = e.next_action().unwrap();
            let (role, u, number) = match action {
                DashAction::FetchInit { role, url } => (role, url, None),
                DashAction::FetchSegment {
                    role, url, number, ..
                } => (role, url, Some(number)),
                other => panic!("expected {path}, got {other:?}"),
            };
            assert_eq!(u.path(), path);
            let mut input = e.track_input(role, false);
            for piece in bytes.chunks(67) {
                input
                    .push(piece, Instant::now(), &mut tap, &mut delivered)
                    .unwrap();
            }
            if let Some(n) = number {
                e.note_segment_fetched(role, n).unwrap();
            } else {
                e.note_init_fetched(role, &u);
            }
        };

        fetch(&mut e, "/low-init.mp4", &low_init);
        fetch(&mut e, "/low-1.m4s", &low[0]);
        assert!(e.set_preferred_layer(Some("high".into())).unwrap());
        fetch(&mut e, "/high-init.mp4", &high_init);
        fetch(&mut e, "/high-11.m4s", &high[1]);
        assert_eq!(e.preferred_layer.as_deref(), Some("high"));
        fetch(&mut e, "/high-12.m4s", &high[2]);
        assert_eq!(e.next_action().unwrap(), DashAction::Finished);
        e.finish_eof().unwrap();

        let video_times: Vec<(u64, u64)> = delivered
            .iter()
            .filter(|item| matches!(item.frame, MediaFrame::Video { .. }))
            .map(|item| {
                (
                    item.frame.get_decode_timestamp_ns(),
                    item.frame.get_presentation_timestamp_ns(),
                )
            })
            .collect();
        let pts_ms: Vec<u64> = video_times
            .iter()
            .map(|&(_, pts)| pts / 1_000_000)
            .collect();
        assert_eq!(pts_ms, vec![0, 50, 100, 150, 200, 250, 300, 350]);
        for pair in video_times.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "DTS must remain strictly monotonic across higher-preroll switch: {video_times:?}"
            );
        }
        for &(dts, pts) in &video_times {
            assert!(dts <= pts, "DTS ({dts}) exceeded PTS ({pts})");
        }
    }
}

#[test]
fn muxed_audio_elst_does_not_weaken_dependent_video_dedup_during_probe() {
    use client_utils::tap::NoopTap;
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
    let opus_cfg = AudioConfig::Opus(OpusConfig::default());

    let build_muxed = |audio_preroll_ticks: i64, boundaries: &[u64], dependent: &[u64]| {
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
        mux.push_frame_traced(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_cfg.audio_format().unwrap(),
            config: Box::new(opus_cfg.clone()),
        })
        .unwrap();

        let mut init = None;
        let mut frags = Vec::new();
        let max_end = *boundaries.last().unwrap();
        let mut t = 0u64;
        while t < max_end {
            let key = !dependent.contains(&t);
            let mut unit = Vec::new();
            for ch in mux
                .push_frame_traced(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        t * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init = Some(ch.bytes);
                } else {
                    unit.extend_from_slice(&ch.bytes);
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
                    unit.extend_from_slice(&ch.bytes);
                }
            }
            frags.push(unit);
            t += 50;
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init = Some(ch.bytes);
            } else {
                frags.last_mut().unwrap().extend_from_slice(&ch.bytes);
            }
        }
        let init = if audio_preroll_ticks > 0 {
            rewrite_moov_elst(&init.unwrap(), 1, audio_preroll_ticks)
        } else {
            init.unwrap()
        };
        let segs: Vec<Bytes> = boundaries
            .windows(2)
            .map(|pair| {
                let s = (pair[0] / 50) as usize;
                let e = (pair[1] / 50) as usize;
                Bytes::from(frags[s..e].concat())
            })
            .collect();
        (init, segs)
    };

    let (low_init, low) = build_muxed(0, &[0, 200, 300], &[]);
    // `high` has 0 video preroll, 100ms (`4800` @ 48kHz) audio `elst`, an overlapping IDR at `100ms`,
    // and dependent P-frames at `150, 200, 250ms` -> `high-11` (`[100, 300)`) MUST be rejected!
    let (high_init, high) = build_muxed(4_800, &[0, 100, 300], &[150, 200, 250]);
    let url = Url::parse("https://example.org/muxed.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.3S">
      <Period id="p0" duration="PT0.3S">
        <AdaptationSet contentType="muxed" segmentAlignment="false">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="low-init.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/><S d="100"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="10" initialization="high-init.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="100"/><S d="200"/></SegmentTimeline>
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
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let mut tap = NoopTap;
    let mut delivered = Vec::new();
    let mut fetch = |e: &mut DashPullEngine, path: &str, bytes: &[u8]| {
        let action = e.next_action().unwrap();
        let (role, u, number) = match action {
            DashAction::FetchInit { role, url } => (role, url, None),
            DashAction::FetchSegment {
                role, url, number, ..
            } => (role, url, Some(number)),
            other => panic!("expected {path}, got {other:?}"),
        };
        assert_eq!(u.path(), path);
        let mut input = e.track_input(role, false);
        input
            .push(bytes, Instant::now(), &mut tap, &mut delivered)
            .unwrap();
        if let Some(n) = number {
            e.note_segment_fetched(role, n).unwrap();
        } else {
            e.note_init_fetched(role, &u);
        }
        delivered.len()
    };

    fetch(&mut e, "/low-init.mp4", &low_init);
    let before = fetch(&mut e, "/low-1.m4s", &low[0]);
    assert!(e.set_preferred_layer(Some("high".into())).unwrap());
    fetch(&mut e, "/high-init.mp4", &high_init);
    let after = fetch(&mut e, "/high-11.m4s", &high[1]);
    assert_eq!(
        before, after,
        "stale overlapping IDR at 100ms must not false-accept probe"
    );
    assert_eq!(e.preferred_layer.as_deref(), Some("low"));
    fetch(&mut e, "/low-2.m4s", &low[1]);
    assert_eq!(e.next_action().unwrap(), DashAction::Finished);
}

#[test]
fn untyped_adaptation_set_accepts_audio_only_fallback_probe() {
    use client_utils::tap::NoopTap;
    use mp4_adapter::live::FragmentMode;

    let (v_init, v_segs) = layer_fragments(0, &[0, 200, 400], &[]);
    let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        expect_audio: true,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 20_000_000,
        ..Default::default()
    })
    .unwrap();
    let opus_cfg = AudioConfig::Opus(OpusConfig::default());
    amux.push_frame_traced(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: opus_cfg.audio_format().unwrap(),
        config: Box::new(opus_cfg),
    })
    .unwrap();
    let mut a_init = None;
    let mut a_frags = Vec::new();
    for t in [0u64, 50, 100, 150, 200, 250, 300, 350] {
        for ch in amux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    t * 1_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap()
            .into_chunks()
        {
            if ch.is_init {
                a_init = Some(ch.bytes);
            } else {
                a_frags.push(ch.bytes);
            }
        }
    }
    for ch in amux.flush_traced().unwrap() {
        if ch.is_init {
            a_init = Some(ch.bytes);
        } else {
            a_frags.push(ch.bytes);
        }
    }
    let a_init = a_init.unwrap();
    let a_seg2 = Bytes::from(a_frags[4..8].concat());

    let url = Url::parse("https://example.org/untyped.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.4S">
      <Period id="p0" duration="PT0.4S">
        <AdaptationSet>
          <Representation id="vid" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="vid-init.mp4" media="vid-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/><S d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="aud" bandwidth="128">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="aud-init.mp4" media="aud-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/><S d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("vid".into()),
        Default::default(),
    )
    .with_require_complete(true);
    e.schedule_manifest_at(&url, mpd, 0).unwrap();
    let mut tap = NoopTap;
    let mut delivered = Vec::new();
    let mut fetch = |e: &mut DashPullEngine, path: &str, bytes: &[u8]| {
        let action = e.next_action().unwrap();
        let (role, u, number) = match action {
            DashAction::FetchInit { role, url } => (role, url, None),
            DashAction::FetchSegment {
                role, url, number, ..
            } => (role, url, Some(number)),
            other => panic!("expected {path}, got {other:?}"),
        };
        assert_eq!(u.path(), path);
        let mut input = e.track_input(role, false);
        for piece in bytes.chunks(53) {
            input
                .push(piece, Instant::now(), &mut tap, &mut delivered)
                .unwrap();
        }
        if let Some(n) = number {
            e.note_segment_fetched(role, n).unwrap();
        } else {
            e.note_init_fetched(role, &u);
        }
        delivered.len()
    };

    fetch(&mut e, "/vid-init.mp4", &v_init);
    let before_audio = fetch(&mut e, "/vid-1.m4s", &v_segs[0]);
    assert!(e.set_preferred_layer(Some("aud".into())).unwrap());
    fetch(&mut e, "/aud-init.mp4", &a_init);
    fetch(&mut e, "/aud-2.m4s", &a_seg2);
    assert_eq!(e.preferred_layer.as_deref(), Some("aud"));
    assert_eq!(e.next_action().unwrap(), DashAction::Finished);
    e.finish_eof().unwrap();

    let tail = &delivered[before_audio..];
    assert!(matches!(tail[0].frame, MediaFrame::Metadata { .. }));
    assert!(matches!(tail[1].frame, MediaFrame::AudioConfig { .. }));
    let audio_ts: Vec<u64> = tail[2..]
        .iter()
        .map(|f| {
            assert!(matches!(
                f.frame,
                MediaFrame::Audio {
                    ref frame_info,
                    ..
                } if frame_info.frame_type == FrameType::CodedFrames
            ));
            f.frame.get_decode_timestamp_ns() / 1_000_000
        })
        .collect();
    assert_eq!(audio_ts, vec![200, 250, 300, 350]);
}

#[test]
fn layer_probe_aligns_to_committed_companion_audio_when_initial_video_segment_skipped() {
    use client_utils::tap::NoopTap;
    use mp4_adapter::live::FragmentMode;

    let (low_init, _) = layer_fragments(0, &[0, 200, 400], &[]);
    let (high_init, high_segs) = bframe_layer_fragments(&[0, 200, 400], &[]);

    let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        expect_audio: true,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 20_000_000,
        ..Default::default()
    })
    .unwrap();
    let opus_cfg = AudioConfig::Opus(OpusConfig::default());
    amux.push_frame_traced(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: opus_cfg.audio_format().unwrap(),
        config: Box::new(opus_cfg),
    })
    .unwrap();
    let mut a_init = None;
    let mut a_frags = Vec::new();
    for t in [0u64, 50, 100, 150, 200, 250, 300, 350] {
        for ch in amux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    t * 1_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap()
            .into_chunks()
        {
            if ch.is_init {
                a_init = Some(ch.bytes);
            } else {
                a_frags.push(ch.bytes);
            }
        }
    }
    for ch in amux.flush_traced().unwrap() {
        if ch.is_init {
            a_init = Some(ch.bytes);
        } else {
            a_frags.push(ch.bytes);
        }
    }
    let a_raw_init = a_init.unwrap();
    let a_seg1 = Bytes::from(a_frags[0..4].concat());
    let a_seg2 = Bytes::from(a_frags[4..8].concat());
    let attach_audio_preroll = |init: &[u8], media_time: i64| -> Bytes {
        if media_time == 0 {
            return Bytes::copy_from_slice(init);
        }
        let mut reader = wire_codec::ByteReader::from_slice(init);
        let mut out = Vec::new();
        while reader.has_remaining() {
            let start = init.len() - reader.remaining();
            let hdr = mp4_formats::header::BoxHeader::decode(&mut reader).unwrap();
            let body_len = hdr.payload_size.unwrap() as usize;
            let body = reader.read_bytes(body_len).unwrap();
            if hdr.box_type == mp4_formats::fourcc::FourCC::MOOV {
                let mut movie = mp4_formats::boxes::MovieBox::decode_exact(body).unwrap();
                movie.tracks[0].edts = Some(mp4_formats::boxes::EditBox {
                    elst: Some(mp4_formats::boxes::EditListBox {
                        full_header: mp4_formats::header::FullBoxHeader::new(0, 0),
                        entries: vec![mp4_formats::boxes::EditListEntry {
                            segment_duration: 0,
                            media_time,
                            media_rate_integer: 1,
                            media_rate_fraction: 0,
                        }],
                    }),
                });
                out.extend_from_slice(
                    &mp4_formats::header::encode_box(mp4_formats::fourcc::FourCC::MOOV, &movie)
                        .unwrap(),
                );
            } else {
                let end = init.len() - reader.remaining();
                out.extend_from_slice(&init[start..end]);
            }
        }
        Bytes::from(out)
    };

    let url = Url::parse("https://example.org/av.mpd").unwrap();
    let mpd_one = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0">
        <AdaptationSet contentType="video">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="low-init.mp4" media="low-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="1500">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="high-init.mp4" media="high-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
        <AdaptationSet contentType="audio">
          <Representation id="aud" bandwidth="128">
            <SegmentTemplate timescale="1000" startNumber="1" initialization="aud-init.mp4" media="aud-$Number$.m4s">
              <SegmentTimeline><S t="0" d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mpd_two = mpd_one
        .replace(
            r#"type="dynamic" profiles="live""#,
            r#"type="static" profiles="vod" mediaPresentationDuration="PT0.4S""#,
        )
        .replace(
            r#"<Period id="p0">"#,
            r#"<Period id="p0" duration="PT0.4S">"#,
        )
        .replace(r#"<S t="0" d="200"/>"#, r#"<S t="0" d="200"/><S d="200"/>"#);

    // Case A: `aud-1` commits `audio.demux` to `audio_preroll_ms` shift while `primary.demux` is
    // still uncommitted (`low-1` skipped); `LayerProbe` aligns `high` (`100ms` preroll) to `audio`!
    // Case B: `high-2` commits `100ms` shift BEFORE `aud-1` decodes (even when `low` + `aud` had
    // provisionally paired to `Some(20ms)` uncommitted); `commit_accepted_probe` updates
    // uncommitted `audio.demux` to `high`'s committed `100ms` shift before `aud-1` runs!
    for audio_preroll_ms in [0u64, 20] {
        let a_init = attach_audio_preroll(&a_raw_init, (audio_preroll_ms * 48) as i64);
        for audio_commits_first in [true, false] {
            let mut e = DashPullEngine::new(
                DashPullMode::StandardSegments,
                Some("low".into()),
                Default::default(),
            )
            .with_require_complete(false);
            let first_mpd = if audio_commits_first {
                mpd_one
            } else {
                &mpd_two
            };
            e.schedule_manifest_at(&url, first_mpd, 1_000).unwrap();
            let mut tap = NoopTap;
            let mut delivered = Vec::new();
            let mut fetch_init_or_seg = |e: &mut DashPullEngine, path: &str, bytes: &[u8]| {
                let action = e.next_action().unwrap();
                let (role, u, number) = match action {
                    DashAction::FetchInit { role, url } => (role, url, None),
                    DashAction::FetchSegment {
                        role, url, number, ..
                    } => (role, url, Some(number)),
                    other => panic!("expected {path}, got {other:?}"),
                };
                assert_eq!(u.path(), path);
                let mut input = e.track_input(role, false);
                input
                    .push(bytes, Instant::now(), &mut tap, &mut delivered)
                    .unwrap();
                if let Some(n) = number {
                    e.note_segment_fetched(role, n).unwrap();
                } else {
                    e.note_init_fetched(role, &u);
                }
            };

            fetch_init_or_seg(&mut e, "/low-init.mp4", &low_init);
            fetch_init_or_seg(&mut e, "/aud-init.mp4", &a_init);

            for _ in 0..2 {
                let DashAction::FetchSegment { role, number, .. } = e.next_action().unwrap() else {
                    panic!()
                };
                assert_eq!((role, number), (DashTrackRole::Primary, 1));
                e.schedule_missing_segment(role, number).unwrap();
                if matches!(e.queue.front(), Some(DashAction::WaitThenReload { .. })) {
                    let _ = e.next_action().unwrap();
                    e.schedule_manifest_at(&url, first_mpd, 1_000).unwrap();
                }
            }

            if audio_commits_first {
                e.schedule_manifest_at(&url, first_mpd, 1_000).unwrap();
                fetch_init_or_seg(&mut e, "/aud-1.m4s", &a_seg1);
                let _ = e.next_action().unwrap(); // WaitThenReload
                e.schedule_manifest_at(&url, &mpd_two, 1_000).unwrap();
                assert!(e.set_preferred_layer(Some("high".into())).unwrap());
                fetch_init_or_seg(&mut e, "/high-init.mp4", &high_init);
                fetch_init_or_seg(&mut e, "/high-2.m4s", &high_segs[1]);
                fetch_init_or_seg(&mut e, "/aud-2.m4s", &a_seg2);
            } else {
                assert!(e.set_preferred_layer(Some("high".into())).unwrap());
                fetch_init_or_seg(&mut e, "/high-init.mp4", &high_init);
                fetch_init_or_seg(&mut e, "/high-2.m4s", &high_segs[1]);
                fetch_init_or_seg(&mut e, "/aud-1.m4s", &a_seg1);
                fetch_init_or_seg(&mut e, "/aud-2.m4s", &a_seg2);
            }
            assert_eq!(e.next_action().unwrap(), DashAction::Finished);

            let shift_ms = if audio_commits_first {
                audio_preroll_ms
            } else {
                100
            };
            let video_pts_ms: Vec<u64> = delivered
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .map(|f| f.frame.get_presentation_timestamp_ns() / 1_000_000)
                .collect();
            let audio_pts_ms: Vec<u64> = delivered
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
                .map(|f| f.frame.get_presentation_timestamp_ns() / 1_000_000)
                .collect();
            assert_eq!(
                video_pts_ms,
                vec![
                    200 + shift_ms,
                    250 + shift_ms,
                    300 + shift_ms,
                    350 + shift_ms
                ]
            );
            assert_eq!(
                audio_pts_ms,
                (0..8)
                    .map(|i| i * 50 + shift_ms - audio_preroll_ms)
                    .collect::<Vec<_>>()
            );
        }
    }
}
