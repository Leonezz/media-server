//! A recording can end at a valid TU boundary and still have no proof of §7.1.
use super::*;
use analyzer_inputs::{
    AnalyzerError, AnalyzerResult, ByteSource, IndexObserver, IndexPhase, InputFormat,
    InputOptions, RecordingReader, presentation::DisplayRelease,
};

fn complete() -> InputOptions {
    InputOptions::default().with_av2_complete_stream()
}

fn open(data: Bytes, format: InputFormat) -> AnalyzerResult<AnalysisSession> {
    complete().open_source(ByteSource::from_bytes("stream", data), format)
}

#[test]
fn avm_final_batches_follow_the_original_trigger_without_supplying_a_clock() {
    // AVM 1.0.0, raw output. The last instruction of resize already releases
    // P4 and P3. Projection releases two more pictures in reverse coding order.
    for (bytes, shown, tail) in [
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-order-resize.obu")[..],
            &[1, 4, 3][..],
            &[2][..],
        ),
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-order-projection.obu")[..],
            &[1, 4, 3, 5, 2, 8][..],
            &[7, 6][..],
        ),
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-leading-m1.obu")[..],
            &[1, 6, 5, 7, 4, 9, 8, 10, 3, 12, 13][..],
            &[11][..],
        ),
        // AVM --num-streams=2. The last TU carries only X1, while X0
        // still has an implicit picture in its own reference slots.
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu")[..544],
            &[0, 1, 3][..],
            &[2][..],
        ),
        // AVM display MD5s match indices 0..6, 8, 9, 16, 17 of the
        // uncut stream: pending M0/M1 pairs keep layer order on a tie.
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tie.obu")[..311],
            &[0, 1, 5, 9, 4, 8][..],
            &[3, 7, 2, 6][..],
        ),
    ] {
        for (data, format) in [
            (Bytes::from_static(bytes), formats::AV2_OBU),
            (ivf_records(&[(123, bytes)]), formats::IVF),
        ] {
            let source = ByteSource::from_bytes("avm", data);
            let cut = InputOptions::default()
                .open_source(source.clone(), format)
                .unwrap();
            let whole = complete().open_source(source, format).unwrap();
            assert_ne!(cut.source_id, whole.source_id);
            assert!(!assemblies(&cut).unwrap().av2_complete_stream());
            assert!(assemblies(&whole).unwrap().av2_complete_stream());
            let old = cut.presentation();
            let graph = whole.presentation();
            assert_eq!(cut.frames.len(), whole.frames.len());
            assert_eq!(cut.sub_units.len(), whole.sub_units.len());
            assert!(old.actions().iter().eq(graph.actions().iter()));
            assert!(old.pictures().iter().eq(graph.pictures().iter()));
            assert_eq!(old.displays().len(), shown.len());
            assert!(
                old.displays()
                    .iter()
                    .eq(graph.displays().iter().take(shown.len()))
            );
            assert!(
                graph
                    .displays()
                    .iter()
                    .map(|d| d.target.unwrap().0)
                    .eq(shown.iter().chain(tail).copied())
            );
            let last = old.displays().last().unwrap().trigger;
            assert_eq!(
                graph.displays_for_action(last).count(),
                old.displays_for_action(last).count() + tail.len()
            );
            for event in graph.displays() {
                assert_eq!(whole.display_time(event.id), None);
                if (event.id.0 as usize) < shown.len() {
                    assert_eq!(event.release, DisplayRelease::Instruction);
                    continue;
                }
                assert_eq!(event.release, DisplayRelease::EndOfBitstream);
                assert_eq!(event.trigger, last);
                assert!(!graph.is_explicit_redisplay(event.id));
                let picture = graph.picture(event.target.unwrap()).unwrap();
                assert_eq!(picture.output, PictureOutput::Implicit);
                assert_eq!(graph.reconstruction_display(picture.id), Some(event));
                assert!(old.reconstruction_display(picture.id).is_none());
                let producer = graph.action(picture.producer).unwrap();
                assert_eq!(whole.display_clock_record(event.id), Some(producer.record));
            }
        }
    }
}

#[test]
fn sole_terminal_output_uses_the_true_instruction_even_with_a_padding_tail() {
    let raw = raw_av2();
    let padded = [&raw[..474], &[2, 0xe4, 0x1f]].concat();
    let data = ivf_records(&[
        (0, &padded[..242]),
        (9, &padded[242..474]),
        (89, &padded[474..]),
    ]);
    let cut = Inputs::from_bytes("cut.ivf", data.clone(), None).unwrap();
    let whole = open(data, formats::IVF).unwrap();
    let graph = whole.presentation();
    let event = graph.reconstruction_display(PictureId(1)).unwrap();
    assert_eq!(event.release, DisplayRelease::EndOfBitstream);
    assert_eq!(event.trigger, graph.pictures()[1].producer);
    assert_eq!(graph.displays_for_action(event.trigger).count(), 1);
    assert!(
        cut.presentation()
            .displays_for_action(event.trigger)
            .next()
            .is_none()
    );
    assert_eq!(whole.display_clock_record(event.id), Some(FrameId(1)));
    assert!(whole.frame_time(FrameId(1)).is_some());
    assert_eq!(whole.display_time(event.id), None);
    assert!(graph.displays_for_record(FrameId(2)).next().is_none());
}

#[test]
fn complete_stream_without_a_tail_keeps_redisplays_and_hidden_reconstructions() {
    for (data, format) in [
        (Bytes::from_static(IVF), formats::IVF),
        (
            Bytes::from_static(include_bytes!(
                "../../../../codec/av2/tests/data/avm-overlay.ivf"
            )),
            formats::IVF,
        ),
        (
            Bytes::from_static(include_bytes!(
                "../../../../codec/av2/tests/data/avm-x-sef.obu"
            )),
            formats::AV2_OBU,
        ),
        (
            Bytes::from_static(include_bytes!(
                "../../../../codec/av2/tests/data/avm-mlayer-ordering.obu"
            )),
            formats::AV2_OBU,
        ),
    ] {
        let partial =
            Inputs::from_source(ByteSource::from_bytes("partial", data.clone()), format).unwrap();
        let whole = open(data, format).unwrap();
        assert!(assemblies(&whole).unwrap().av2_complete_stream());
        let graph = whole.presentation();
        assert!(
            graph
                .displays()
                .iter()
                .eq(partial.presentation().displays().iter())
        );
        assert!(
            graph
                .displays()
                .iter()
                .all(|d| d.release == DisplayRelease::Instruction)
        );
        for p in graph.pictures() {
            if p.output == PictureOutput::Hidden {
                assert!(graph.reconstruction_display(p.id).is_none());
            }
        }
    }
}

#[test]
fn explicit_end_rejects_unchecked_or_incomplete_records_and_never_recovers_across_a_gap() {
    let raw = raw_av2();
    for data in [
        raw.slice(..0),
        raw.slice(..24),
        raw.slice(242..),
        raw.slice(..473),
        [&raw[..474], &raw[..24]].concat().into(),
        [&raw[..474], &raw[..2], &raw[..242]].concat().into(),
        [&raw[..474], &[0x80]].concat().into(),
    ] {
        assert!(open(data, formats::AV2_OBU).is_err());
    }
    let mut other = IVF.to_vec();
    other[8..12].copy_from_slice(b"AV01");
    assert!(matches!(
        open(other.into(), formats::IVF),
        Err(AnalyzerError::UnsupportedFormat(_))
    ));
    for data in [
        Bytes::copy_from_slice(&IVF[..19]),
        Bytes::copy_from_slice(&IVF[..32]),
        Bytes::copy_from_slice(&IVF[..IVF.len() - 1]),
        [IVF, &[0; 11]].concat().into(),
        ivf_records(&[(0, &raw[..474]), (1, &[])]),
        ivf_after_delimiter(&[2, 0xe4, 0x1f].repeat(Av2ObuStream::MAX_OBUS as usize - 2)),
    ] {
        assert!(open(data, formats::IVF).is_err());
    }
    assert!(open(raw.clone(), formats::MP4).is_err());
    let vvc = InputOptions::default()
        .with_vvc_operating_point(InputOptions::parse_vvc_operating_point("0:0").unwrap());
    let conflict = vvc.with_av2_complete_stream();
    assert!(
        conflict
            .open_source(ByteSource::from_bytes("raw.av2", raw), formats::AV2_OBU)
            .is_err()
    );
    assert!(
        vvc.pair(Path::new("not-init"), Path::new("not-media"), &mut ())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_late_logical_stream_must_start_its_own_coded_sequence() {
    // AVM 1.0.0 --num-streams=2. The first TU starts only X1.
    // SVT's open key uses no preceding slots, but cannot start X0.
    let pair = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
    let upper = [&pair[..11], &pair[251..291]].concat();
    let open_key = [
        &pair[..33],
        &[0xd9, 1, 0x14, 0xe0, 0x88, 0x21, 8, 0x44, 0, 0],
        &IVF[77..286],
    ]
    .concat();
    for (initial, next, count) in [
        (&upper[..], &pair[..251], 2),
        (&pair[..291], &open_key[..], 3),
    ] {
        let session = open([initial, next].concat().into(), formats::AV2_OBU).unwrap();
        assert_eq!(session.presentation().displays().len(), count);
    }
    for data in [
        [&upper[..], &open_key].concat(),
        // No MSDO or global LCR, although both Xs have a CLK.
        [&pair[..2], &pair[11..251], &pair[..2], &pair[11..291]].concat(),
    ] {
        let partial = Inputs::from_source(
            ByteSource::from_bytes("partial", data.clone().into()),
            formats::AV2_OBU,
        )
        .unwrap();
        assert!(partial.presentation().pictures().len() >= 2);
        assert!(matches!(
            open(data.into(), formats::AV2_OBU),
            Err(AnalyzerError::InvalidRange(_))
        ));
    }
}

#[test]
fn terminal_clock_regression_is_rejected_only_when_output_is_required() {
    // The second TU carries a pending picture at 01:15:19. Its comparison
    // with the key at 01:15:20 becomes mandatory at the declared end.
    let timing = [11, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0x75, 0x30, 0xa4];
    let full = [9, 0x20, 0x22, 4, 4, 0, 0x28, 0x78, 0x40, 0x80];
    let first = [&IVF[44..68], &timing, &full, &IVF[68..286]].concat();
    let mut earlier = full;
    earlier[6] = 0x26;
    let second = [&IVF[298..300], &earlier, &IVF[300..530]].concat();
    let data = ivf_records(&[(0, &first), (1, &second)]);
    let partial = Inputs::from_bytes("partial.ivf", data.clone(), None).unwrap();
    assert_eq!(partial.presentation().pictures().len(), 2);
    assert_eq!(partial.presentation().displays().len(), 1);
    assert!(matches!(
        open(data, formats::IVF),
        Err(AnalyzerError::InvalidRecord(_))
    ));
}

#[test]
fn cancelled_complete_opens_cannot_publish_a_partial_drain() {
    struct Stop(bool);
    impl IndexObserver for Stop {
        fn checkpoint(&mut self, phase: IndexPhase) -> AnalyzerResult<()> {
            if matches!(phase, IndexPhase::Reading {offset, ..} if self.0 && offset>0)
                || matches!(phase, IndexPhase::Preparing)
            {
                return Err(AnalyzerError::Cancelled);
            }
            Ok(())
        }
        fn wants_prefix(
            &mut self,
            _: usize,
            _: usize,
            _: usize,
            _: Option<(TrackId, i64)>,
        ) -> bool {
            true
        }
        fn publish(&mut self, _: AnalysisSession) -> AnalyzerResult<()> {
            panic!("no prefix is a complete bitstream")
        }
    }
    for early in [true, false] {
        let raw = raw_av2();
        for (data, format) in [
            (raw.slice(..474), formats::AV2_OBU),
            (
                ivf_records(&[(0, &raw[..242]), (1, &raw[242..474])]),
                formats::IVF,
            ),
        ] {
            let result = complete().open_source_observed(
                ByteSource::from_bytes("input", data),
                format,
                &mut Stop(early),
            );
            assert!(matches!(result, Err(AnalyzerError::Cancelled)));
        }
    }
}

#[test]
fn first_msdo_retains_the_original_producer_for_a_late_redisplay() {
    let data = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    // Each §7.1 extracted substream is independently decodable. Slot
    // 1 belongs to the P before the first MSDO, even if X1 becomes
    // stream 0, and the first assigned stream 1 receives a new key.
    for (x, old, p, peer) in [
        (1, 123..163, 205..223, 163..203),
        (2, 163..203, 223..234, 123..163),
    ] {
        let before = [&data[112..114], &data[old], &data[203..205], &data[p]].concat();
        let start = [&data[112..123], &data[peer]].concat();
        let show = [1, 8, 4, 0xb0, x, 0xc8, 0x14];
        for (bytes, format) in [
            (
                [&before[..], &start, &show].concat().into(),
                formats::AV2_OBU,
            ),
            (
                ivf_records(&[(0, &before), (1, &start), (2, &show)]),
                formats::IVF,
            ),
        ] {
            let source = ByteSource::from_bytes("late", bytes);
            for options in [InputOptions::default(), complete()] {
                let session = options.open_source(source.clone(), format).unwrap();
                let graph = session.presentation();
                assert_eq!(
                    graph
                        .displays()
                        .iter()
                        .map(|d| d.target.unwrap().0)
                        .collect::<Vec<_>>(),
                    [0, 1, 2, 1]
                );
                let last = graph.displays().last().unwrap();
                assert!(graph.is_explicit_redisplay(last.id));
                assert_eq!(last.release, DisplayRelease::Instruction);
            }
        }
    }
}

#[test]
fn av2_operating_point_keeps_original_units_and_never_exports_an_undeclared_partial_layer() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let point = InputOptions::parse_av2_operating_point("0:0:0").unwrap();
    let select = complete().with_av2_operating_point(point);
    for (data, format) in [
        (Bytes::from_static(bytes), formats::AV2_OBU),
        (
            ivf_records(&[(0, &bytes[..86]), (1, &bytes[86..113]), (2, &bytes[113..])]),
            formats::IVF,
        ),
    ] {
        let source = ByteSource::from_bytes("avm", data.clone());
        let all = complete().open_source(source.clone(), format).unwrap();
        let selected = select.open_source(source, format).unwrap();
        assert_eq!(all.presentation().pictures().len(), 6);
        assert_eq!(selected.presentation().pictures().len(), 3);
        assert_eq!(selected.presentation().displays().len(), 3);
        assert_eq!(all.frames.len(), selected.frames.len());
        assert_eq!(all.sub_units.len(), selected.sub_units.len());
        let index = assemblies(&selected).unwrap();
        assert_eq!(index.requested_av2_operating_point(), Some(point));
        for (a, b) in all.sub_units.iter().zip(selected.sub_units.iter()) {
            assert_eq!((a.id, a.kind, &a.byte_range), (b.id, b.kind, &b.byte_range));
        }
        // Each retained picture has the original M0 index and owns only
        // its original bytes. M1 stays in the surrounding physical group.
        for (frame, n) in index.frames().iter().zip([4, 7, 10]) {
            assert_eq!(frame.coded, n..n + 1);
            assert!(frame.group.contains(&(n + 1)));
            let set = index
                .av2_point_binding(SubUnitId(frame.group.start as u32))
                .unwrap();
            assert_eq!(set.source, SubUnitId(2));
            assert_eq!(set.replay_start, SubUnitId(0));
        }
        let whole = ExportRange {
            start_frame: 0,
            end_frame: selected.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        assert_eq!(export_sample_bytes(&selected, whole).unwrap(), data);
        let cut = ExportRange {
            start_frame: 1,
            ..whole
        };
        assert!(selected.export_plan(cut).is_err());
        assert!(export_sample_bytes(&selected, cut).is_err());
    }
}
