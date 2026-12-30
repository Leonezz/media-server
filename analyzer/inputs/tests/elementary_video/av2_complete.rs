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
fn discarded_leading_tus_keep_the_last_real_display_instruction() {
    use codec_av2::assembly::Av2DecodeStep;
    let tip = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    // A supplied hidden CLK satisfies an OLK's LT0 (§7.3.9.1). Skip one
    // or seven leading TUs (§7.4.4), even if they refer to absent slots.
    for (raw, key_end, regular, count, pictures) in [
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-olk-import.obu")[..],
            68,
            85,
            1,
            &[1, 2][..],
        ),
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-olk-import-long.obu")[..],
            263,
            403,
            7,
            &[1, 3, 4, 2][..],
        ),
    ] {
        let (key, leading) = raw[..regular].split_at(key_end);
        let selected = complete()
            .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap());
        for (options, data, format, record) in [
            (
                complete(),
                Bytes::from_static(&raw[..regular]),
                formats::AV2_OBU,
                3,
            ),
            (
                complete(),
                ivf_records(&[(42, key), (10, leading)]),
                formats::IVF,
                0,
            ),
            (
                complete(),
                ivf_records(&[(42, &raw[..regular])]),
                formats::IVF,
                0,
            ),
            (
                selected,
                [&key[..2], &tip[8..17], &key[2..], leading].concat().into(),
                formats::AV2_OBU,
                4,
            ),
        ] {
            let session = options
                .open_source(ByteSource::from_bytes("import", data), format)
                .unwrap();
            let graph = session.presentation();
            let index = assemblies(&session).unwrap();
            assert_eq!(graph.pictures().len(), 2);
            assert_eq!(graph.displays().len(), 1);
            let event = &graph.displays()[0];
            assert_eq!(event.target, Ok(PictureId(1)));
            assert_eq!(event.release, DisplayRelease::EndOfBitstream);
            assert_eq!(event.trigger, graph.pictures()[1].producer);
            assert_eq!(graph.action(event.trigger).unwrap().record, FrameId(record));
            assert_eq!(
                session.display_clock_record(event.id),
                Some(FrameId(record))
            );
            assert_eq!(session.display_time(event.id), None);
            assert_eq!(index.frames().len(), 2 + count);
            for f in index.frames().iter().skip(2) {
                assert!(matches!(
                    f.syntax,
                    FrameSyntax::Av2 {
                        step: Av2DecodeStep::DiscardLeading,
                        ..
                    }
                ));
                let id = SubUnitId(f.coded.start as u32);
                assert!(index.av2_sources(id).is_none());
                assert!(graph.action_for_unit(id).is_none());
            }
        }
        // With a regular continuation AVM produces the tail of the warm
        // stream. No extra end release may duplicate the imported picture.
        let whole = open(Bytes::from_static(raw), formats::AV2_OBU).unwrap();
        assert!(
            whole
                .presentation()
                .displays()
                .iter()
                .map(|d| d.target.unwrap().0)
                .eq(pictures.iter().copied())
        );
        assert!(open(Bytes::from_static(&raw[..regular - 1]), formats::AV2_OBU).is_err());
    }
    // Losing a regular reference after the leading interval is still fatal.
    let long = include_bytes!("../../../../codec/av2/tests/data/avm-olk-import-long.obu");
    assert!(
        open(
            [&long[..403], &long[446..]].concat().into(),
            formats::AV2_OBU
        )
        .is_err()
    );
    // A supplied OLK without a prior CLK is still an open entry.
    let unclosed = include_bytes!("../../../../codec/av2/tests/data/avm-olk-imported-open.obu");
    assert!(open(Bytes::from_static(unclosed), formats::AV2_OBU).is_err());
}

#[allow(dead_code)]
#[path = "../../../../codec/av2/tests/support/open_multistream.rs"]
mod open_multistream;

#[test]
fn discarded_peer_does_not_hide_the_last_instruction_in_a_mixed_tu() {
    use open_multistream::{MSDO, TD, closed, upper};
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-olk-import.obu");
    // The newly joined stream's CLK shares order hint 1 with the other
    // stream's discarded leading picture. Try both physical X orders.
    for (first, second) in [
        (
            [TD, MSDO, &b[2..68]].concat(),
            [TD, MSDO, &b[70..85], &upper(&closed(1))].concat(),
        ),
        (
            [TD, MSDO, &upper(&b[2..68])].concat(),
            [TD, MSDO, &closed(1), &upper(&b[70..85])].concat(),
        ),
    ] {
        let session = open(ivf_records(&[(8, &first), (4, &second)]), formats::IVF).unwrap();
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 2);
        let immediate = &graph.displays()[0];
        let pending = &graph.displays()[1];
        assert_eq!(immediate.target, Ok(PictureId(3)));
        assert_eq!(immediate.release, DisplayRelease::Instruction);
        assert_eq!(pending.target, Ok(PictureId(1)));
        assert_eq!(pending.release, DisplayRelease::EndOfBitstream);
        assert_eq!(pending.trigger, immediate.trigger);
        assert_eq!(graph.action(pending.trigger).unwrap().record, FrameId(1));
        assert_eq!(session.display_clock_record(pending.id), Some(FrameId(0)));
    }
}

#[test]
fn a_discarded_final_tu_keeps_each_streams_own_producer_in_logical_order() {
    use open_multistream::{MSDO, SWAPPED, TD, upper};
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-olk-import.obu");
    for (msdo, order) in [(MSDO, [(1, 4), (3, 7)]), (SWAPPED, [(3, 7), (1, 4)])] {
        let data = [
            TD,
            msdo,
            &b[2..68],
            &upper(&b[2..68]),
            TD,
            msdo,
            &b[70..85],
            &upper(&b[70..85]),
        ]
        .concat();
        let session = open(data.into(), formats::AV2_OBU).unwrap();
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), order.len());
        for (event, (picture, source)) in graph.displays().iter().zip(order) {
            assert_eq!(event.target, Ok(PictureId(picture)));
            assert_eq!(event.trigger, graph.pictures()[3].producer);
            assert_eq!(event.release, DisplayRelease::EndOfBitstream);
            assert_eq!(
                session.display_clock_record(event.id),
                Some(FrameId(source))
            );
        }
    }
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
fn independent_single_x_sequences_keep_their_own_sources_without_a_declaration() {
    use codec_av2::frame::Av2FrameSources;

    // AVM 1.0.0. Each extracted X has its own SH, CLK and inter picture.
    // Decoding the two runs gives Y(0, 0) = 16, 16, 191, 191 or the reverse.
    let pair = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    let td = &pair[..2];
    let x0 = [td, &pair[11..49], td, &pair[91..101]].concat();
    let x1 = [td, &pair[49..89], td, &pair[101..112]].concat();
    for (a, b) in [(&x0, &x1), (&x1, &x0)] {
        for (data, format) in [
            ([a.as_slice(), b].concat().into(), formats::AV2_OBU),
            (ivf_records(&[(0, a), (2, b)]), formats::IVF),
        ] {
            let whole = open(data, format).unwrap();
            let index = assemblies(&whole).unwrap();
            assert_eq!(whole.presentation().displays().len(), 4);
            assert!(index.frames().iter().all(|f| f.reconstruction_supported));
            for (delta, key) in [(4, 2), (9, 7)] {
                assert_eq!(
                    index.av2_sources(SubUnitId(delta)),
                    Some(&Av2FrameSources::References(vec![Some(SubUnitId(key))]))
                );
            }
        }
    }

    // Even if X1 has the same slot number, the returning X0 inter picture
    // references X0's key. Availability of pixel replay is a separate check.
    let interleaved = [&x0[..40], &x1[..42], &x0[40..]].concat();
    let whole = open(interleaved.into(), formats::AV2_OBU).unwrap();
    assert_eq!(
        assemblies(&whole).unwrap().av2_sources(SubUnitId(7)),
        Some(&Av2FrameSources::References(vec![Some(SubUnitId(2))]))
    );

    // The other layer's active sequence and slots cannot supply X1's key.
    let missing = [&x0[..], td, &pair[49..74], &pair[101..112]].concat();
    assert!(open(missing.into(), formats::AV2_OBU).is_err());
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

#[test]
fn av2_selected_annex_b_preserves_source_obus_and_reopens_without_a_point() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    const GLOBAL: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");
    // AVM 1.0.0 --all-layers, source --select-local-ops=0,0,0 and
    // unselected standalone output both decode to 3 pictures. The second
    // fixture retains both Xs (X0 M0 and X1 M0/M1) and their original MSDO.
    for (raw, choice, ranges, displays) in [
        (TIP, "0:0:0", &[0..74, 86..100, 113..122][..], 3),
        (
            GLOBAL,
            "31:1:0",
            &[0..90, 102..194, 207..242, 250..266][..],
            9,
        ),
    ] {
        let expected: Vec<_> = ranges
            .iter()
            .flat_map(|r| raw[r.clone()].iter().copied())
            .collect();
        let split = ranges[0].end;
        let point = InputOptions::parse_av2_operating_point(choice).unwrap();
        for (data, format) in [
            (Bytes::from_static(raw), formats::AV2_OBU),
            // One TU can cross records and a record can contain several TUs.
            (
                ivf_records(&[(31, &raw[..split]), (35, &raw[split..])]),
                formats::IVF,
            ),
        ] {
            let source = ByteSource::from_bytes("original", data.clone());
            let s = complete()
                .with_av2_operating_point(point)
                .open_source(source.clone(), format)
                .unwrap();
            let all = ExportRange {
                start_frame: 0,
                end_frame: s.frames.len() - 1,
                snap_to_gop_idr: true,
            };
            let req = all.av2_annex_b(s.tracks[0].id);
            let mut checks = 0;
            assert!(matches!(
                s.export_plan_with_cancel(req, || {
                    checks += 1;
                    checks == 4
                }),
                Err(AnalyzerError::Cancelled)
            ));
            let plan = s.export_plan(req).unwrap();
            assert_eq!(plan.total_bytes, expected.len());
            assert_eq!(
                plan.first_picture,
                Some(assemblies(&s).unwrap().frames()[0].record)
            );
            let out = export_sample_bytes(&s, req).unwrap();
            assert_eq!(out.as_ref(), expected);
            let plain = open(out, formats::AV2_OBU).unwrap();
            assert_eq!(plain.presentation().displays().len(), displays);
            assert_eq!(export_sample_bytes(&s, all).unwrap(), data);
            assert!(s.export_plan(all.av2_annex_b(TrackId(9))).is_err());
            let mut cut = req;
            cut.range.start_frame = 1;
            assert!(s.export_plan(cut).is_err());
            cut.range = all;
            cut.range.end_frame -= 1;
            assert!(s.export_plan(cut).is_err());
            for options in [
                complete(),
                InputOptions::default().with_av2_operating_point(point),
            ] {
                let other = options.open_source(source.clone(), format).unwrap();
                assert!(other.export_plan(req).is_err());
                assert_eq!(export_sample_bytes(&other, all).unwrap(), data);
            }
        }
    }
}

fn second_ivf_record() -> analyzer_inputs::ExportRequest {
    analyzer_inputs::ExportRange {
        start_frame: 1,
        end_frame: 1,
        snap_to_gop_idr: true,
    }
    .av2_annex_b(TrackId(0))
}

// §6.10.1 keeps this unrelated OPS 1 across a CLK. A suffix may
// replace OPS 0 without restating the unused second point.
fn with_other_point(tip: &[u8]) -> Vec<u8> {
    let other = [8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
    [&tip[..8], &other, &tip[8..86]].concat()
}

#[test]
fn selected_annex_b_restarts_at_a_complete_physical_tu() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    // Two CLKs, then a delta and TIP. Only M0 is selected.
    let raw = [&TIP[..86], TIP].concat();
    let extra = with_other_point(TIP);
    let expected = [&TIP[..74], &TIP[86..100], &TIP[113..122]].concat();
    let options = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap());
    for (data, format, start, picture) in [
        (
            Bytes::copy_from_slice(&raw),
            formats::AV2_OBU,
            6,
            FrameId(10),
        ),
        (
            ivf_records(&[
                (0, &TIP[..86]),
                (1, &TIP[..86]),
                (2, &TIP[86..113]),
                (3, &TIP[113..]),
            ]),
            formats::IVF,
            1,
            FrameId(1),
        ),
        (
            Bytes::from([extra.as_slice(), TIP].concat()),
            formats::AV2_OBU,
            7,
            FrameId(11),
        ),
        (
            ivf_records(&[(0, &extra), (1, TIP)]),
            formats::IVF,
            1,
            FrameId(1),
        ),
        // The TD and headers can occupy one record and all pictures the next.
        (
            ivf_records(&[(0, &TIP[..86]), (1, &TIP[..42]), (2, &TIP[42..])]),
            formats::IVF,
            1,
            FrameId(2),
        ),
    ] {
        let session = options
            .open_source(ByteSource::from_bytes("two-keys", data.clone()), format)
            .unwrap();
        let mut range = ExportRange {
            start_frame: start,
            end_frame: session.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        let request = range.av2_annex_b(TrackId(0));
        let plan = session.export_plan(request).unwrap();
        assert_eq!(plan.requested_start, start);
        assert_eq!(plan.output.start_frame, start);
        assert_eq!(plan.first_picture, Some(picture));
        assert_eq!(plan.total_bytes, expected.len());
        let out = export_sample_bytes(&session, request).unwrap();
        assert_eq!(out.as_ref(), expected);
        assert_eq!(
            open(out, formats::AV2_OBU)
                .unwrap()
                .presentation()
                .displays()
                .len(),
            3
        );
        assert!(session.export_plan(range).is_err());
        let mut short = request;
        short.range.end_frame -= 1;
        // Only the four-record IVF has a complete second TU before the TIP.
        if format == formats::IVF && session.frames.len() == 4 {
            assert_eq!(
                export_sample_bytes(&session, short).unwrap(),
                &expected[..88]
            );
        } else {
            assert!(matches!(
                session.export_plan(short),
                Err(AnalyzerError::InvalidRange(_))
            ));
        }
        range.start_frame = 0;
        assert_eq!(export_sample_bytes(&session, range).unwrap(), data);
    }
    // A CLK later in a record cannot authorize the leading fragment. A
    // self-contained SH without its selected in-band OPS cannot restart either.
    let inherited = [&TIP[..8], &TIP[17..]].concat();
    for data in [
        ivf_records(&[(0, &raw[..74]), (1, &raw[74..])]),
        ivf_records(&[(0, &TIP[..86]), (1, &inherited)]),
    ] {
        let s = options
            .open_source(ByteSource::from_bytes("cut", data), formats::IVF)
            .unwrap();
        for snap_to_gop_idr in [true, false] {
            let cut = ExportRange {
                start_frame: 1,
                end_frame: 1,
                snap_to_gop_idr,
            }
            .av2_annex_b(TrackId(0));
            assert!(matches!(
                s.export_plan(cut),
                Err(AnalyzerError::InvalidRange(_))
            ));
            assert!(matches!(
                export_sample_bytes(&s, cut),
                Err(AnalyzerError::InvalidRange(_))
            ));
        }
    }
}

#[test]
fn selected_annex_b_intervals_end_at_physical_tus_even_before_an_ordinary_picture() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let tip = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let key = &tip[..86];
    let selected = [&tip[..74], &tip[86..100], &tip[113..122]].concat();
    let options = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap());
    // M1 is excluded by the point, but its bytes still belong to the key TU.
    // The IVF places just M1 in the next record, then two TUs in one record.
    for (data, format, start, after_key, after_tip) in [
        (
            Bytes::from([key, tip, key].concat()),
            formats::AV2_OBU,
            6,
            12,
            18,
        ),
        (
            ivf_records(&[
                (0, key),
                (1, &tip[..74]),
                (2, &tip[74..86]),
                (3, &tip[86..]),
                (4, key),
            ]),
            formats::IVF,
            1,
            3,
            4,
        ),
    ] {
        // A valid prefix does not certify a recording with a damaged tail.
        let truncated = data.slice(..data.len() - 1);
        assert!(
            options
                .open_source(ByteSource::from_bytes("truncated", truncated), format)
                .is_err()
        );
        let session = options
            .open_source(ByteSource::from_bytes("intervals", data), format)
            .unwrap();
        let request = |start_frame, end| {
            ExportRange {
                start_frame,
                end_frame: end - 1,
                snap_to_gop_idr: true,
            }
            .av2_annex_b(TrackId(0))
        };
        for (begin, end, expected) in [
            (0, start, &tip[..74]),
            (start, after_key, &tip[..74]),
            (start, after_tip, &selected[..]),
        ] {
            let cut = request(begin, end);
            let plan = session.export_plan(cut).unwrap();
            assert_eq!(plan.output.start_frame, begin);
            assert_eq!(plan.output.end_frame, end - 1);
            assert_eq!(plan.total_bytes, expected.len());
            assert_eq!(export_sample_bytes(&session, cut).unwrap(), expected);
            assert!(session.export_plan(cut.range).is_err());
        }
        let short = request(start, after_key - 1);
        assert!(matches!(
            session.export_plan(short),
            Err(AnalyzerError::InvalidRange(_))
        ));
        assert!(export_sample_bytes(&session, short).is_err());
    }
}

#[test]
fn selected_annex_b_does_not_promote_a_later_redisplay_to_eof() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let options = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap());
    // An explicit SEF outside the interval is a new instruction, not an
    // implicit obligation to display the retained hidden picture at EOF.
    let order = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-ordering.obu");
    let s = options
        .open_source(
            ByteSource::from_bytes("sef", Bytes::from_static(order)),
            formats::AV2_OBU,
        )
        .unwrap();
    let cut = ExportRange {
        start_frame: 0,
        end_frame: 12,
        snap_to_gop_idr: false,
    };
    let graph = s.presentation();
    let later = graph.displays_for_record(FrameId(14)).next().unwrap();
    assert!(graph.is_explicit_redisplay(later.id));
    let hidden = graph.picture(later.target.unwrap()).unwrap();
    assert_eq!(graph.action(hidden.producer).unwrap().record, FrameId(8));
    let out = export_sample_bytes(&s, cut.av2_annex_b(TrackId(0))).unwrap();
    assert_eq!(out.as_ref(), [&order[..127], &order[140..187]].concat());
    assert_eq!(
        open(out, formats::AV2_OBU)
            .unwrap()
            .presentation()
            .displays()
            .len(),
        2
    );
}

#[test]
fn selected_annex_b_suffix_restarts_each_present_stream_on_its_own_key() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};

    // §7.3.1, §7.4.6. Both streams use the same MSDO and global OPS.
    // Each restarts in its own TU before the next common P and TIP.
    let both = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");
    let x0 = &both[..102];
    let x1 = [&both[..27], &both[102..180]].concat();
    let tail = [&both[180..194], &both[207..242], &both[250..]].concat();
    let options = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("31:1:0").unwrap());
    // §7.3.2. Swap just the two sub_xlayer_id fields. AVM 1.0.0
    // --num-streams=2 --all-layers --select-ops=1,0 yields the same
    // per-stream pixels at cold entry as the tail of continuous playback.
    let mut swapped0 = x0.to_vec();
    swapped0[6] = 0x42;
    swapped0[8] = 0;
    let swapped1 = [&swapped0[..27], &x1[27..]].concat();
    for (first, second, a, b) in [
        (x0, &x1[..], &both[..90], &x1[..]),
        (&x1, x0, &x1, &both[..90]),
        (&swapped0, &swapped1, &swapped0[..90], &swapped1),
    ] {
        let suffix = [first, second, &both[180..]].concat();
        let expected = [a, b, &tail].concat();
        for (data, format, start) in [
            (
                Bytes::from([&both[..180], &suffix].concat()),
                formats::AV2_OBU,
                11,
            ),
            (
                ivf_records(&[(0, &both[..180]), (1, &suffix)]),
                formats::IVF,
                1,
            ),
        ] {
            let session = options
                .open_source(ByteSource::from_bytes("staggered", data), format)
                .unwrap();
            let cut = ExportRange {
                start_frame: start,
                end_frame: session.frames.len() - 1,
                snap_to_gop_idr: true,
            };
            let request = cut.av2_annex_b(TrackId(0));
            assert_eq!(
                session.export_plan(request).unwrap().total_bytes,
                expected.len()
            );
            assert_eq!(
                export_sample_bytes(&session, request).unwrap().as_ref(),
                expected
            );
            assert!(session.export_plan(cut).is_err());
        }
    }
    // X0K, X1K, X0P. X1's next ordinary picture is outside the interval.
    // AVM 1.0.0 emits the same two pictures per stream in isolation.
    let p0 = &both[180..207];
    let p1 = [&both[..2], &both[207..233]].concat();
    let data = ivf_records(&[(0, &both[..180]), (1, x0), (2, &x1), (3, p0), (4, &p1)]);
    let s = options
        .open_source(ByteSource::from_bytes("sparse end", data), formats::IVF)
        .unwrap();
    let mut cut = second_ivf_record();
    cut.range.end_frame = 3;
    assert_eq!(
        export_sample_bytes(&s, cut).unwrap().as_ref(),
        [&both[..90], &x1, &both[180..194]].concat()
    );

    // Without a peer key the next shared TU still depends on the first
    // pair. A swap *between* the two keys resets the same stream twice.
    // Ending before the peer joins would leave a one-stream CMVS.
    for suffix in [
        x0.to_vec(),
        [x0, &both[180..]].concat(),
        [x0, &swapped1, &both[180..]].concat(),
    ] {
        let data = ivf_records(&[(0, &both[..180]), (1, &suffix)]);
        let s = options
            .open_source(ByteSource::from_bytes("missing peer", data), formats::IVF)
            .unwrap();
        let cut = second_ivf_record();
        assert!(matches!(
            s.export_plan(cut),
            Err(AnalyzerError::InvalidRange(_))
        ));
        assert!(export_sample_bytes(&s, cut).is_err());
    }

    // X0 is absent at the cut. Its later CLK releases picture 2 from
    // the excluded record, even though neither key reads an old reference.
    let pending = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
    let prefix = [&both[..27], &pending[11..544]].concat();
    let data = ivf_records(&[(0, &prefix), (1, &x1), (2, x0)]);
    let s = options
        .open_source(ByteSource::from_bytes("late release", data), formats::IVF)
        .unwrap();
    assert_eq!(
        s.presentation()
            .displays_for_record(FrameId(2))
            .next()
            .unwrap()
            .target,
        Ok(PictureId(2))
    );
    let mut cut = second_ivf_record();
    cut.range.end_frame = 2;
    assert!(
        matches!(s.export_plan(cut), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    // X0 remains pending across a whole X1 key. The last retained X
    // alone cannot prove the end of a multistream selection.
    cut.range.start_frame = 0;
    cut.range.end_frame = 1;
    assert!(
        matches!(s.export_plan(cut), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    assert!(export_sample_bytes(&s, cut).is_err());
}

#[test]
fn av2_selected_annex_b_preserves_prefixes_and_rejects_lossy_projections() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let tip = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let deliver = |data: Vec<u8>, choice: &str| {
        let point = InputOptions::parse_av2_operating_point(choice).unwrap();
        let original = Bytes::from(data);
        let source = ByteSource::from_bytes("projection", original.clone());
        let s = complete()
            .with_av2_operating_point(point)
            .open_source(source, formats::AV2_OBU)
            .unwrap();
        let all = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        assert_eq!(export_sample_bytes(&s, all).unwrap(), original);
        let req = all.av2_annex_b(s.tracks[0].id);
        let plan = s.export_plan(req);
        let out = export_sample_bytes(&s, req);
        assert_eq!(plan.is_ok(), out.is_ok());
        out
    };
    // A BASIC T.35 message belongs to M0. Cancellation on the omitted M1
    // applies to the whole X layer (§6.16). Both the selected decoder and
    // an ordinary reparse of its bytes would retain a stale message.
    let cancelled = [
        &tip[..42],
        &[6, 0x20, 0x21, 3, 0x41, 7, 0x80],
        &tip[42..74],
        &[5, 0xa0, 32, 8, 3, 0x80],
        &tip[74..],
    ]
    .concat();
    let full = open(cancelled.clone().into(), formats::AV2_OBU).unwrap();
    let pictures = assemblies(&full).unwrap();
    let active = |i: usize| {
        pictures
            .av2_metadata(SubUnitId(pictures.frames()[i].coded.start as u32))
            .map_or(0, |m| m.active.len())
    };
    assert_eq!([active(0), active(2), active(4)], [1, 0, 0]);
    // A fresh OPS 0 permits a suffix despite the earlier OPS 1. Still
    // compare the unfiltered metadata to catch the dropped cancellation.
    let data = ivf_records(&[(0, &with_other_point(tip)), (1, &cancelled)]);
    let selected = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_source(ByteSource::from_bytes("cancel", data), formats::IVF)
        .unwrap();
    assert!(matches!(selected.export_plan(second_ivf_record()),
        Err(AnalyzerError::InvalidRange(reason)) if reason.contains("metadata")));
    assert!(
        deliver(cancelled, "0:0:0")
            .unwrap_err()
            .to_string()
            .contains("metadata")
    );

    // Non-minimal TD length, global §6.16 metadata targeting M0.
    let prefix = [0x81, 0, 8, 7, 0xa0, 31, 0x11, 3, 0x41, 7, 0x80];
    let raw = [&prefix[..], &tip[2..]].concat();
    assert_eq!(
        deliver(raw.clone(), "0:0:0").unwrap(),
        [&prefix[..], &tip[2..74], &tip[86..100], &tip[113..122]].concat()
    );
    // A non-minimal length prefix and a scoped metadata declaration
    // also survive an independent restart at the second physical TD.
    let source = ivf_records(&[(0, &tip[..86]), (1, &raw)]);
    let selected = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_source(ByteSource::from_bytes("metadata", source), formats::IVF)
        .unwrap();
    let suffix = second_ivf_record();
    assert_eq!(
        export_sample_bytes(&selected, suffix).unwrap().as_ref(),
        [&prefix[..], &tip[2..74], &tip[86..100], &tip[113..122]].concat()
    );
    // No M0 frame in the second TU. Its cancellation must not be discarded
    // or attached to the next picture to make the empty TU look legal.
    let empty = [
        &prefix[..],
        &tip[2..74],
        &[1, 8, 5, 0xa0, 31, 8, 3, 0x80],
        &tip[74..],
    ]
    .concat();
    assert!(
        deliver(empty, "0:0:0")
            .unwrap_err()
            .to_string()
            .contains("empty temporal unit")
    );
    // Two applicable points have different range flags. Copying just
    // the OBUs would leave a no-selection consumer without this colour.
    let colors = [
        &tip[..17],
        &[13, 0x48, 10, 0, 4, 3, 0x30, 4, 0x40, 3, 0x20, 4, 0x40, 0x40],
        &tip[17..],
    ]
    .concat();
    for choice in ["0:1:0", "0:1:1"] {
        assert!(
            deliver(colors.clone(), choice)
                .unwrap_err()
                .to_string()
                .contains("colour")
        );
    }
    // Two independent CLKs followed by an M1 SEF. The selected M1 point
    // decodes but the preserved M0 point would have no CLK (§7.3.6).
    let disjoint = [
        &tip[..8],
        &[11, 0x48, 2, 0, 0, 2, 0, 0x44, 2, 0, 0x84, 0x40],
        &[0x19, 4, 0x88, 0x0a, 0x24, 0xca, 0xbf, 0xfe, 0x37, 0xe7],
        &tip[26..74],
        &[32, 0x90, 0x20, tip[44], 10],
        &tip[46..74],
        &[1, 8, 4, 0xb0, 0x20, 0xe8, 0x0c],
    ]
    .concat();
    assert!(matches!(
        deliver(disjoint, "0:0:1"),
        Err(AnalyzerError::InvalidRecord(_))
    ));
    // This point retains only X0. A multistream declaration cannot become
    // a standalone sequence containing only one X throughout (§7.3.1).
    let global = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");
    let x0 = [
        &global[..11],
        &[12, 0xc8, 31, 9, 0, 0, 5, 0, 0, 0, 0, 0x80, 0x40],
        &global[27..],
    ]
    .concat();
    assert!(
        deliver(x0, "31:1:0")
            .unwrap_err()
            .to_string()
            .contains("one X layer")
    );
}

#[test]
fn av2_selected_annex_b_keeps_redisplays_and_drains_the_same_producers_at_end() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let order = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-ordering.obu");
    let pending = include_bytes!("../../../../codec/av2/tests/data/avm-order-projection.obu");
    let point = InputOptions::parse_av2_operating_point("0:0:0").unwrap();
    let options = complete().with_av2_operating_point(point);
    // The second stream has just M0. Reuse the first one's T0 OPS.
    let tail = [&pending[..2], &order[8..17], &pending[2..]].concat();
    for (raw, first_end, releases) in [(&order[..], 140, &[][..]), (&tail[..], 179, &[7, 6][..])] {
        let source = ByteSource::from_bytes("ordered", Bytes::copy_from_slice(raw));
        let selected = options.open_source(source, formats::AV2_OBU).unwrap();
        let all = ExportRange {
            start_frame: 0,
            end_frame: selected.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        let emitted = export_sample_bytes(&selected, all.av2_annex_b(TrackId(0))).unwrap();
        // Start again on a fresh key after the original first TU.
        let file = ivf_records(&[(0, &raw[..first_end]), (1, raw)]);
        let duplicate = options
            .open_source(
                ByteSource::from_bytes("independent key", file),
                formats::IVF,
            )
            .unwrap();
        let suffix = second_ivf_record();
        assert_eq!(export_sample_bytes(&duplicate, suffix).unwrap(), emitted);
        let plain = open(emitted, formats::AV2_OBU).unwrap();
        let events = |s: &AnalysisSession| {
            s.presentation()
                .displays()
                .iter()
                .map(|d| {
                    (
                        d.target.unwrap().0,
                        d.release,
                        s.presentation().is_explicit_redisplay(d.id),
                    )
                })
                .collect::<Vec<_>>()
        };
        let actual = events(&plain);
        assert_eq!(actual, events(&selected));
        assert!(
            actual
                .iter()
                .filter(|(_, r, _)| *r == DisplayRelease::EndOfBitstream)
                .map(|(id, _, _)| *id)
                .eq(releases.iter().copied())
        );
        if releases.is_empty() {
            assert!(actual.iter().any(|(_, _, redisplay)| *redisplay));
        }
    }
}

#[test]
fn selected_annex_b_suffix_cannot_drop_an_earlier_picture_released_by_its_key() {
    use analyzer_inputs::export_sample_bytes;
    let order = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-ordering.obu");
    let pending = include_bytes!("../../../../codec/av2/tests/data/avm-order-projection.obu");
    let tail = [&pending[..2], &order[8..17], &pending[2..]].concat();
    let source = ivf_records(&[(0, &tail), (1, &tail)]);
    let selected = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_source(ByteSource::from_bytes("prior", source), formats::IVF)
        .unwrap();
    let graph = selected.presentation();
    let first = selected.frames[1].sub_units[0];
    assert_eq!(
        assemblies(&selected)
            .unwrap()
            .av2_point_binding(first)
            .unwrap()
            .replay_start,
        first
    );
    let first_targets: Vec<_> = graph
        .displays_for_record(FrameId(1))
        .take(2)
        .map(|d| d.target.unwrap().0)
        .collect();
    assert_eq!(first_targets, [7, 6]);
    // EOF and the next CLK happen to release the same pixels here, but
    // the original triggers are in the next record (§§7.1 and 7.4.3).
    let mut prefix = second_ivf_record();
    prefix.range.start_frame = 0;
    prefix.range.end_frame = 0;
    assert!(
        matches!(selected.export_plan(prefix), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    assert!(export_sample_bytes(&selected, prefix).is_err());
    let suffix = second_ivf_record();
    assert!(
        matches!(selected.export_plan(suffix), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    assert!(matches!(
        export_sample_bytes(&selected, suffix),
        Err(AnalyzerError::InvalidRange(_))
    ));
}

#[test]
fn selected_annex_b_suffix_ignores_releases_from_an_unselected_extended_layer() {
    use analyzer_inputs::export_sample_bytes;
    let first = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
    let both = include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");
    // First point selects only X1. X0 leaves a picture pending before
    // the new closed pair resets the global selection to include both Xs.
    let only_x1 = [12, 0xc8, 31, 9, 0, 0, 5, 0, 0, 0, 1, 0, 0x40];
    let prefix = [&both[..11], &only_x1, &first[11..544]].concat();
    let bytes = ivf_records(&[(0, &prefix), (1, both)]);
    let source = ByteSource::from_bytes("prior X", bytes);
    let released = |s: &AnalysisSession| {
        let graph = s.presentation();
        graph.displays_for_record(FrameId(1)).any(|event| {
            let producer = graph.picture(event.target.unwrap()).unwrap().producer;
            graph.action(producer).unwrap().record == FrameId(0)
        })
    };
    let full = complete()
        .open_source(source.clone(), formats::IVF)
        .unwrap();
    assert!(released(&full));
    let selected = complete()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("31:1:0").unwrap())
        .open_source(source, formats::IVF)
        .unwrap();
    assert!(!released(&selected));
    let suffix = second_ivf_record();
    let expected = [&both[..90], &both[102..194], &both[207..242], &both[250..]].concat();
    assert_eq!(
        export_sample_bytes(&selected, suffix).unwrap().as_ref(),
        expected
    );
}

// A 50 Hz variable display clock in AV2, independent of DKIF record ticks.
const CI_50: &[u8] = &[11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20];

fn timed_records(rows: &[(u64, &[u8])]) -> Bytes {
    let mut bytes = ivf_records(rows).to_vec();
    bytes[16..20].copy_from_slice(&100u32.to_le_bytes());
    bytes.into()
}

fn check_ivf_clock(data: Bytes, options: InputOptions, expected: &[(u32, usize)]) {
    let s = options
        .open_source(ByteSource::from_bytes("time.ivf", data), formats::IVF)
        .unwrap();
    let issues: Vec<_> = s
        .diagnostics
        .iter()
        .filter(|i| i.code == "IVF_AV2_TEMPORAL_POINT")
        .collect();
    assert_eq!(issues.len(), expected.len(), "{:?}", s.diagnostics);
    for (issue, &(id, offset)) in issues.iter().zip(expected) {
        assert_eq!(issue.frame_id, Some(FrameId(id)));
        assert_eq!(issue.packet_id, Some(PacketId(id)));
        assert!(
            issue.detail.contains(&format!("byte {offset} ")),
            "{issue:?}"
        );
        assert_eq!(issue.severity, DiagnosticSeverity::Warning);
    }
    assert!(!s.frames.iter().any(|r| r.is_corrupted));
    assert!(
        s.presentation()
            .displays()
            .iter()
            .all(|d| s.display_time(d.id).is_none())
    );
}

#[test]
fn ivf_temporal_points_conflict_with_a_negative_elapsed_interval() {
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let key = [&b[..42], CI_50, &b[42..86]].concat();
    let next = [
        &b[86..100],
        &[6, 0xa0, 0x20, 0x22, 9, 2, 0x80],
        &b[100..113],
    ]
    .concat();
    check_ivf_clock(
        timed_records(&[(42, &key), (41, &next)]),
        complete(),
        &[(1, 173)],
    );
}

#[test]
fn ivf_temporal_points_can_disagree_even_without_tick_units() {
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let next = [
        &b[86..88],
        &[5, 0x20, 0x22, 9, 2, 0x80],
        &b[88..100],
        &[6, 0xa0, 0x20, 0x22, 9, 3, 0x80],
        &b[100..113],
    ]
    .concat();
    let data = timed_records(&[(42, &b[..86]), (46, &next)]);
    let m0 = InputOptions::parse_av2_operating_point("0:0:0").unwrap();
    for options in [InputOptions::default(), complete()] {
        check_ivf_clock(data.clone(), options, &[(1, 167)]);
        check_ivf_clock(data.clone(), options.with_av2_operating_point(m0), &[]);
        let mut invalid = data.to_vec();
        invalid[16..20].fill(0);
        check_ivf_clock(invalid.into(), options, &[(1, 167)]);
    }
}

#[test]
fn ivf_temporal_points_require_one_intact_tu_per_record_and_the_selected_layer() {
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let key = [&b[..42], CI_50, &b[42..86]].concat();
    let next = [
        &b[86..100],
        &[6, 0xa0, 0x20, 0x22, 9, 2, 0x80],
        &b[100..113],
    ]
    .concat();
    // Only M1 supplies a time. At 100 Hz four ticks match two DispCT.
    let bad = timed_records(&[(42, &key), (47, &next)]);
    // A one-nanosecond mismatch is invisible in the projected time column.
    let mut sub_us = timed_records(&[(0, &key), (40_000_001, &next)]).to_vec();
    sub_us[16..20].copy_from_slice(&1_000_000_000u32.to_le_bytes());
    check_ivf_clock(sub_us.into(), complete(), &[(1, 173)]);
    for options in [InputOptions::default(), complete()] {
        check_ivf_clock(timed_records(&[(42, &key), (46, &next)]), options, &[]);
        check_ivf_clock(bad.clone(), options, &[(1, 173)]);
        let m0 = InputOptions::parse_av2_operating_point("0:0:0").unwrap();
        check_ivf_clock(bad.clone(), options.with_av2_operating_point(m0), &[]);
        // Neither a split RAP nor a split presentation can supply an interval.
        check_ivf_clock(
            timed_records(&[(40, &key[..42]), (42, &key[42..]), (47, &next)]),
            options,
            &[],
        );
        check_ivf_clock(
            timed_records(&[(42, &key), (47, &next[..14]), (48, &next[14..])]),
            options,
            &[],
        );
        check_ivf_clock(timed_records(&[(42, &b[..86]), (47, &next)]), options, &[]);
        let mut invalid = bad.to_vec();
        invalid[16..20].fill(0);
        check_ivf_clock(invalid.into(), options, &[]);
    }
}

#[test]
fn ivf_temporal_points_use_the_implicit_picture_and_redisplay_records_before_release() {
    let b = raw_av2();
    let key = [&b[..24], CI_50, &b[24..242]].concat();
    let pending = [&b[242..244], &[5, 0x20, 0x22, 9, 4, 0x80], &b[244..474]].concat();
    let show = [1, 8, 5, 0x20, 0x22, 9, 2, 0x80, 3, 0x30, 0xc8, 0x0c];
    // j=1 is the SEF. It displays the same producer as j=2 but owns
    // its own metadata and timestamp, never its producer's timestamp.
    for (second, third, issues) in [(8, 4, &[][..]), (4, 8, &[(1, 316), (2, 566)][..])] {
        check_ivf_clock(
            timed_records(&[(0, &key), (second, &pending), (third, &show)]),
            complete(),
            issues,
        );
    }
    check_ivf_clock(
        timed_records(&[(0, &key), (4, &[&pending[..], &show].concat())]),
        complete(),
        &[],
    );
}

#[test]
fn ivf_temporal_points_migrate_the_rap_of_an_absent_x_instead_of_its_new_peer() {
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    // X1 starts alone. The first MSDO assigns stream 0 to X1 and
    // stream 1 to X2. Only the latter has a new RAP in that TU.
    let ci = [12, 0xe0, 1, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20];
    let key = [&b[112..114], &b[123..148], &ci, &b[148..163]].concat();
    let peer = [&b[112..123], &b[163..203]].concat();
    let display = [&b[203..205], &[6, 0xa0, 1, 0x22, 9, 4, 0x80], &b[205..223]].concat();
    for (pts, issues) in [(8, &[][..]), (12, &[(2, 181)][..])] {
        check_ivf_clock(
            timed_records(&[(0, &key), (4, &peer), (pts, &display)]),
            complete(),
            issues,
        );
    }
}

#[test]
fn ivf_temporal_points_distinguish_the_olk_and_leading_reference_from_the_next_rap() {
    let b = include_bytes!("../../../../codec/av2/tests/data/avm-olk-warm.obu");
    let tpi = |ticks| [5, 0x20, 0x22, 9, ticks, 0x80];
    let key = [&b[..26], CI_50, &b[26..46]].concat();
    let open = [&b[46..72], CI_50, &tpi(4), &b[72..94]].concat();
    let leading = [&b[94..96], &tpi(2), &b[96..111]].concat();
    let regular = [&b[111..113], &tpi(2), &b[113..]].concat();
    // The OLK at tick 8 and its leading picture at 4 both refer to the
    // first key at 0. Only the ordinary picture refers to the OLK.
    for (pts, expected) in [(12, &[][..]), (16, &[(3, 233)][..])] {
        check_ivf_clock(
            timed_records(&[(0, &key), (8, &open), (4, &leading), (pts, &regular)]),
            complete(),
            expected,
        );
    }
}
