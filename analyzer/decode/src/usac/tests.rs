use super::*;
use analyzer_core::TrackId;
use analyzer_inputs::{Inputs, demo, record_preview_compatible};
use codec_aac::usac_frame::{SynthesisLimit, UnsupportedTool};
use yams_diagnostics::find_source;

// 48 kHz mono. FIRST has one active band, NEXT uses its arithmetic model.
// Checkpoints at sample 318 use a direct double-precision cosine sum.
const MONO: &[u8] = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
const MONO_768: &[u8] = &[0xf9, 0x46, 0x23, 0x01, 0, 0];
const FIRST: &[u8] = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c];
const NEXT: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x70];
// The TCX header identifies the preceding channel as FD.
const LPD: &[u8] = &[0xc6, 0x40, 0x00, 0x30, 0x0f, 0xdb, 0xfb, 0x00];
const PRE_ROLL: &[u8] = &[0xf9, 0x46, 0x23, 0x21, 0x1c, 0xc0, 0];
const ROLL_FIRST: &[u8] = &[0x8a, 0x40, 0x08, 0x24, 0xf1, 0xb6];
const ROLL_MISSING: &[u8] = &[0x06, 0x40, 0x0b, 0xe8, 0xb8];
// Same TCX data as LPD after the absent pre-roll flag.
const ROLL_LPD: &[u8] = &[0xa3, 0x20, 0x00, 0x18, 0x07, 0xed, 0xfd, 0x80];
const EMPTY: &[u8] = &[0x80, 0, 0];
const IPF: &[u8] = &[
    0xc1, 0x20, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xc0, 0, 0,
];

fn file(chunks: &[(&[u8], &[&[u8]])]) -> AnalysisSession {
    Inputs::from_bytes("fd.m4a", demo::build_mp4a_chunks(chunks, None), None).unwrap()
}

#[test]
fn reverse_seek_restores_the_model_and_filterbank_on_both_core_clocks() {
    for (asc, n, first, next) in [
        (MONO, 1024, -0.016308485, 0.038582068),
        (MONO_768, 768, -0.014935264, 0.03849284),
    ] {
        let s = file(&[(asc, &[FIRST, NEXT])]);
        assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
        let mut cursor = crate::playback().audio();
        let b = cursor.decode_audio(&s, FrameId(2)).unwrap();
        let a = cursor.decode_audio(&s, FrameId(1)).unwrap();
        assert_eq!(a.sample_rate, 48_000);
        assert_eq!(a.layout, ChannelLayout::mono());
        assert_eq!((a.samples.len(), b.samples.len()), (n, n));
        assert!((a.samples[318] - first).abs() < 1e-7);
        assert!((b.samples[318] - next).abs() < 1e-7);
        let verified = cursor
            .decode_request(&s, FrameId(2), AudioPurpose::Verify, &mut || false)
            .unwrap();
        assert_eq!(verified.samples, b.samples);
        assert!(verified.probe.is_none() && verified.gaps.is_empty());
    }
}

#[test]
fn identical_descriptions_and_different_sources_do_not_share_state() {
    let s = file(&[(MONO, &[FIRST]), (MONO, &[FIRST, NEXT])]);
    let mut decoder = UsacDecoder::default();
    let first = decoder.decode_audio(&s, FrameId(1)).unwrap();
    let reset = decoder.decode_audio(&s, FrameId(3)).unwrap();
    assert_eq!(first.samples, reset.samples);
    let other = file(&[(MONO, &[FIRST]), (MONO, &[NEXT, NEXT])]);
    let err = decoder.decode_audio(&other, FrameId(4)).unwrap_err();
    let DecodeError::DecoderFailed(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(failure.frame_id(), FrameId(3));
    assert_eq!(failure.stage(), "usac.preroll");
    assert!(matches!(
        find_source::<codec_aac::decode::usac::DecodeError>(&failure),
        Some(codec_aac::decode::usac::DecodeError::MissingHistory { .. })
    ));
    assert!(decoder.active.is_none());
}

#[test]
fn cancellation_drops_sequential_and_seek_state() {
    let s = file(&[(MONO, &[FIRST, NEXT, FIRST, FIRST])]);
    let mut decoder = UsacDecoder::default();
    for (id, at) in [(2, 3), (4, 4)] {
        decoder.decode_audio(&s, FrameId(1)).unwrap();
        let mut calls = 0;
        let result = decoder.decode_request(&s, FrameId(id), AudioPurpose::Pcm, &mut || {
            calls += 1;
            calls == at
        });
        assert!(matches!(result, Err(DecodeError::Cancelled)));
        assert!(decoder.active.is_none());
    }
    let next = decoder.decode_audio(&s, FrameId(2)).unwrap();
    assert!((next.samples[318] - 0.038582068).abs() < 1e-7);
}

#[test]
fn an_unused_lpd_pre_roll_does_not_block_continuous_fd_playback() {
    let packet = &[
        0x40, 0xe0, 0x20, 0, 0x84, 0x65, 0, 6, 0x63, 0x20, 5, 0xf4, 0x5c,
    ][..];
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, packet])]);
    assert!(!s.mp4_usac_pre_roll(FrameId(2)));
    assert!(s.track_capabilities(TrackId(0)).unwrap().preview_compatible);
    let mut cursor = UsacDecoder::default();
    cursor.decode_audio(&s, FrameId(1)).unwrap();
    let hot = cursor.decode_audio(&s, FrameId(2)).unwrap();
    let seek = UsacDecoder::default().decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(hot.samples, seek.samples);
    assert_eq!(hot.samples.len(), 1024);

    let cold = file(&[(PRE_ROLL, &[packet])]);
    assert!(
        !cold
            .track_capabilities(TrackId(0))
            .unwrap()
            .preview_compatible
    );
    let err = cursor.decode_audio(&cold, FrameId(1)).unwrap_err();
    let DecodeError::UnsupportedTrack(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(
        find_source::<SynthesisLimit>(&failure),
        Some(&SynthesisLimit::Unsupported {
            bit: 37,
            tool: UnsupportedTool::Lpd
        })
    );
}

#[test]
fn unsupported_tool_preserves_the_sample_and_the_preroll_cause() {
    let s = file(&[(MONO, &[FIRST, LPD, FIRST])]);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(
        !caps.preview_compatible && caps.syntax_inspectable,
        "{caps:?} {:?}",
        s.diagnostics
    );
    let mut decoder = UsacDecoder::default();
    decoder.decode_audio(&s, FrameId(1)).unwrap();
    for (id, stage) in [(2, "usac.decode"), (3, "usac.preroll")] {
        let f = s.frame(FrameId(id)).unwrap();
        assert!(!f.is_corrupted);
        assert_eq!(record_preview_compatible(&s, f), id == 3);
        let err = decoder.decode_audio(&s, f.id).unwrap_err();
        let DecodeError::UnsupportedTrack(failure) = err else {
            panic!("{err:?}")
        };
        assert_eq!((failure.frame_id(), failure.stage()), (FrameId(2), stage));
        assert_eq!(
            find_source::<SynthesisLimit>(&failure),
            Some(&SynthesisLimit::Unsupported {
                bit: 1,
                tool: UnsupportedTool::Lpd
            })
        );
        assert!(decoder.active.is_none());
    }
}

#[test]
fn a_damaged_target_is_rejected_before_warming_any_predecessor() {
    use yams_diagnostics::Diagnostic;

    let damaged = &[0xc0][..];
    let mut beyond_budget = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    beyond_budget.push(damaged);
    for (config, run) in [
        (MONO, [LPD, damaged].as_slice()),
        (MONO, &[damaged, damaged]),
        (MONO, &[FIRST, damaged]),
        (PRE_ROLL, &beyond_budget),
    ] {
        let s = file(&[(config, run)]);
        let target = FrameId(run.len() as u32);
        assert!(s.frame(target).unwrap().is_corrupted);
        let mut cursor = UsacDecoder::default();
        let error = cursor
            .decode_request(&s, target, AudioPurpose::Verify, &mut || false)
            .unwrap_err();
        let DecodeError::DecoderFailed(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.frame_id(), target);
        assert_eq!(failure.stage(), "usac.decode");
        assert_eq!(failure.diagnostic().unwrap().code(), "audio.damaged");
        assert!(cursor.active.is_none());
    }
}

#[test]
fn an_earlier_entry_preserves_overlap_after_a_broken_or_unresolved_run() {
    for bad in [&[0xc0][..], ROLL_MISSING] {
        let s = file(&[(PRE_ROLL, &[bad, IPF, EMPTY, IPF])]);
        let mut cursor = UsacDecoder::default();
        for id in [2, 3] {
            cursor.decode_audio(&s, FrameId(id)).unwrap();
        }
        let continuous = cursor.decode_audio(&s, FrameId(4)).unwrap();
        let seek = UsacDecoder::default().decode_audio(&s, FrameId(4)).unwrap();
        assert_eq!(continuous.samples, vec![0.; 1024]);
        assert_eq!(seek.samples, continuous.samples);
    }
}

#[test]
fn complete_pre_roll_recovers_after_damage_but_never_replaces_continuous_overlap() {
    let s = file(&[(
        PRE_ROLL,
        &[ROLL_FIRST, EMPTY, IPF, &[0xc0], EMPTY, IPF, EMPTY],
    )]);
    let mut decoder = UsacDecoder::default();
    let tail = decoder.decode_audio(&s, FrameId(2)).unwrap().samples;
    assert!((tail[318] - 0.043246284).abs() < 1e-7);
    assert!(s.mp4_usac_pre_roll(FrameId(3)));
    assert_eq!(
        decoder.decode_audio(&s, FrameId(3)).unwrap().samples,
        vec![0.; 1024]
    );
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(3))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
    assert!(matches!(
        decoder.decode_audio(&s, FrameId(5)),
        Err(DecodeError::DecoderFailed(_))
    ));
    assert_eq!(decoder.decode_audio(&s, FrameId(6)).unwrap().samples, tail);
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(7))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
}

#[test]
fn missing_arithmetic_history_does_not_hide_a_later_complete_pre_roll() {
    let s = file(&[(PRE_ROLL, &[ROLL_MISSING, IPF, EMPTY])]);
    assert!(!s.frame(FrameId(1)).unwrap().is_corrupted);
    assert!(s.mp4_usac_pre_roll(FrameId(2)));
    let mut decoder = UsacDecoder::default();
    assert!(matches!(
        decoder.decode_audio(&s, FrameId(1)),
        Err(DecodeError::DecoderFailed(_))
    ));
    let output = decoder.decode_audio(&s, FrameId(2)).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, FrameId(3))
            .unwrap()
            .samples,
        vec![0.; 1024]
    );
}

#[test]
fn replay_boundary_requires_more_than_an_independence_flag() {
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets[0] = ROLL_FIRST;
    packets.push(IPF);
    let s = file(&[(PRE_ROLL, &packets)]);
    let at_limit = FrameId(MAX_ANALYSIS_RECORDS as u32 + 1);
    let mut cursor = UsacDecoder::default();
    assert_eq!(
        cursor.decode_audio(&s, at_limit).unwrap().samples,
        vec![0.; 1024]
    );
    let beyond = FrameId(at_limit.0 + 1);
    assert_eq!(
        cursor.decode_audio(&s, beyond).unwrap().samples,
        vec![0.; 1024]
    );
    let mut cold = UsacDecoder::default();
    assert!(matches!(
        cold.decode_audio(&s, beyond),
        Err(DecodeError::DecoderFailed(_))
    ));
    let output = cold.decode_audio(&s, FrameId(beyond.0 + 1)).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
}

#[test]
fn seek_to_a_pre_roll_frame_uses_an_earlier_entry_for_the_real_overlap() {
    // The embedded warm-up is deliberately different from the actual
    // previous transform. Both entry points are inside the seek window.
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets.extend([IPF, EMPTY, IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = FrameId(packets.len() as u32);
    let mut cursor = UsacDecoder::default();
    assert_eq!(cursor.decode_audio(&s, target).unwrap().samples[318], 0.);
    // Damage cuts the run before replay. The target itself can start cold.
    packets.pop();
    packets.extend([&[0xc0][..], IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = FrameId(packets.len() as u32);
    let output = cursor.decode_audio(&s, target).unwrap();
    assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
}

#[test]
fn recovery_only_moves_forward_to_a_complete_entry() {
    // Neither the missing model nor this LPD packet is a broken byte
    // range. Both failures occur during actual replay.
    let mut packets = vec![EMPTY; MAX_ANALYSIS_RECORDS + 2];
    packets.extend([IPF, ROLL_LPD, IPF]);
    for run in [&packets[..], &[ROLL_MISSING, IPF, ROLL_LPD, IPF][..]] {
        let s = file(&[(PRE_ROLL, run)]);
        let target = FrameId(run.len() as u32);
        assert!(!s.frame(FrameId(target.0 - 1)).unwrap().is_corrupted);
        let access = Access::new(&s, s.frame(target).unwrap(), USAC_ID)
            .unwrap()
            .in_coded_order();
        let plan = ReplayPlan::try_new(&access, &mut || false).unwrap();
        if run.len() == 4 {
            assert_eq!(plan.first, 3);
            assert_eq!(plan.restart_after(3), Some(2));
        } else {
            assert_eq!(plan.first, 2);
        }
        assert_eq!(plan.restart_after(1), Some(0));
        let output = UsacDecoder::default().decode_audio(&s, target).unwrap();
        assert!((output.samples[318] - 0.043246284).abs() < 1e-7);
    }
    packets.extend([EMPTY, IPF]);
    let s = file(&[(PRE_ROLL, &packets)]);
    let target = s.frame(FrameId(packets.len() as u32)).unwrap();
    let access = Access::new(&s, target, USAC_ID).unwrap().in_coded_order();
    let plan = ReplayPlan::try_new(&access, &mut || false).unwrap();
    assert_eq!(plan.first, 2);
    assert_eq!(plan.restart_after(1), Some(0));
    assert_eq!(
        UsacDecoder::default()
            .decode_audio(&s, target.id)
            .unwrap()
            .samples[318],
        0.
    );

    // An entry before the failed packet cannot fix a later failure.
    let s = file(&[(PRE_ROLL, &[ROLL_FIRST, IPF, ROLL_LPD, EMPTY])]);
    let err = UsacDecoder::default()
        .decode_audio(&s, FrameId(4))
        .unwrap_err();
    let DecodeError::UnsupportedTrack(failure) = err else {
        panic!("{err:?}")
    };
    assert_eq!(
        (failure.frame_id(), failure.stage()),
        (FrameId(3), "usac.preroll")
    );
}

#[test]
fn preserve_element_order_and_distinguish_every_signalled_position() {
    use Speaker::*;
    let surround = layout(&Layout::Predefined(LayoutIndex::Surround51)).unwrap();
    assert_eq!(
        surround.speakers(),
        &[
            FrontCenter,
            FrontLeft,
            FrontRight,
            SurroundLeft,
            SurroundRight,
            Lfe
        ]
    );
    assert_eq!(
        layout(&Layout::Predefined(LayoutIndex::DualMono))
            .unwrap()
            .speakers(),
        &[DualMonoLeft, DualMonoRight]
    );
    let distinct: std::collections::HashSet<_> = (0u8..32)
        .map(|code| speaker(Coded::try_from(code).unwrap()))
        .collect();
    assert_eq!(distinct.len(), 32);
}
