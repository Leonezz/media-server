//! A consumer outside the host crate. No format, protocol, decoder or
//! production codec crate is linked by this test.
use analyzer_core::{analysis::RegistrationError, presentation::*, *};
use std::sync::Arc;

const MOVIE: CodecId = CodecId::literal("example-pictures");
const VIEW: Key = Key::literal("example-dependencies");

#[derive(Debug, Clone, Default)]
struct Synthetic {
    hidden: Option<PictureId>,
}
impl VideoAnalyzer for Synthetic {
    fn views(&self) -> &'static [ViewDescriptor] {
        &[ViewDescriptor {
            key: VIEW,
            title: "Picture history",
            kind: ViewKind::Presentation,
        }]
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>> {
        let frame = record.frame;
        assert!(record.projected.is_none());
        for unit in record.children() {
            let byte = record.source.slice(unit.byte_range.clone())?[0];
            if byte == 0 {
                let id = graph.push(
                    frame.id,
                    frame.track_id,
                    None,
                    ActionKind::ShowExisting { slot: 0 },
                    vec![unit.id],
                );
                graph.present(id, self.hidden.ok_or(MissingDependency::EmptySlot(0)));
            } else {
                let picture =
                    graph.reconstruct(frame.id, frame.track_id, None, unit.id, None, byte == 2);
                if byte == 1 {
                    self.hidden = Some(picture.id);
                }
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Clone)]
struct WrongKind;
impl AudioAnalyzer for WrongKind {
    fn views(&self) -> &'static [ViewDescriptor] {
        &[ViewDescriptor {
            key: VIEW,
            title: "Audio",
            kind: ViewKind::Presentation,
        }]
    }
}

#[derive(Debug)]
struct Published {
    navigation: Navigation,
    analyzers: TrackAnalyzers,
}
use wire_codec::{ByteCursor, StructSchema, WireCodecError, WireInspect, WireSchema};
#[derive(WireSchema)]
#[wire(name = "symbol", local, doc = "Symbol declared by the host.")]
#[wire_transient(code, local, doc = "Symbol code in the host input.")]
struct Symbol;
impl WireInspect for Symbol {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        c.u8(Self::F.code)?;
        Ok(Self)
    }
}
impl inspect::Inspector for Published {
    fn inspect(
        &self,
        session: &AnalysisSession,
        target: InspectTarget,
        label: &str,
        backing: ByteBacking,
        _frame: Option<FrameId>,
    ) -> AnalyzerResult<InspectView> {
        if target != InspectTarget::named("symbol") {
            return inspect::inspect_raw(session, label, backing);
        }
        let raw = backing.bytes(session)?;
        let report = Symbol::inspect_bytes(raw.clone());
        Ok(InspectView::new(
            session,
            target,
            label,
            backing,
            raw,
            report.tree,
            report.parsed.err().map(|e| e.to_string()),
        ))
    }
}
impl SessionQueries for Published {
    fn inspector(&self) -> Option<&dyn inspect::Inspector> {
        self.analyzers
            .video(MOVIE)
            .map(|_| self as &dyn inspect::Inspector)
    }
    fn navigation(&self) -> &Navigation {
        &self.navigation
    }
    fn analyzers(&self) -> Option<&TrackAnalyzers> {
        Some(&self.analyzers)
    }
}

fn fixture(mut analyzers: TrackAnalyzers, codec: CodecKind) -> AnalysisSession {
    let mut records = Records::<()>::default();
    let format = InputFormat::UNKNOWN;
    let track = TrackId(0);
    let source = ByteSource::from_bytes("external", vec![1, 2, 0].into());
    records.tracks.push(MediaTrack {
        id: track,
        kind: TrackKind::Video,
        codec: codec.clone(),
        label: "External".into(),
        timescale: 1000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    for (i, range) in [0..2, 2..3].into_iter().enumerate() {
        let id = FrameId(i as u32);
        let sub_units = range
            .clone()
            .map(|offset| {
                let uid = SubUnitId(offset as u32);
                records.sub_units.push(SubUnit {
                    id: uid,
                    frame_id: id,
                    kind: SubUnitKind::named("symbol"),
                    label: "Symbol".into(),
                    byte_range: offset..offset + 1,
                    inspect_target: InspectTarget::named("symbol"),
                });
                uid
            })
            .collect();
        records.frames.push(MediaFrame {
            id,
            track_id: track,
            index: i,
            kind: FrameKind::Unit,
            codec: codec.clone(),
            dts_ms: i as i64,
            pts_ms: i as i64,
            cts_ms: 0,
            duration_ms: None,
            byte_range: range.clone(),
            payload_range: range,
            gop_index: 0,
            sub_units,
            packet_ids: vec![PacketId(0)],
            is_corrupted: false,
            is_error_propagated: false,
            summary: String::new(),
        });
    }
    records.packets.push(PacketRecord {
        id: PacketId(0),
        index: 0,
        arrival_us: 0,
        protocol: "external".into(),
        seq: None,
        byte_range: 0..3,
        frame_id: Some(FrameId(0)),
        extra_frame_ids: vec![FrameId(1)],
        inspect_target: InspectTarget::RawBytes,
        summary: String::new(),
    });
    let navigation = Navigation::link(false, &records, None, &mut (), |graph, frame| {
        let analyzer_core::RecordAnalysis {
            recovered_key,
            configuration,
        } = analyzers.observe(
            RecordContext {
                frame,
                source: &source,
                format,
                units: &records.sub_units,
                projected: None,
                sample: true,
                output: analyzer_core::RecordOutput::Unclocked,
                epoch: None,
                description: None,
            },
            graph,
        )?;
        Ok(RecordPolicy {
            presentation: true,
            recovered_key,
            configuration,
            ..Default::default()
        })
    })
    .unwrap();
    let summary = navigation.summary(format, source.len(), &records, None, true);
    Publication {
        source_id: SourceId::allocate(),
        revision: 1,
        origin: SessionOrigin::Recording,
        has_packet_arrivals: false,
        format,
        queries: Arc::new(Published {
            navigation,
            analyzers,
        }),
    }
    .publish(source, records, SnapshotVec::default(), summary, None)
}

#[test]
fn projected_units_keep_nonadjacent_sources_distinct_from_ordering_keys() {
    let session = fixture(
        TrackAnalyzers::default(),
        CodecKind::known(MOVIE, "Example"),
    );
    let units = [SourceUnit {
        unit: None,
        packet: None,
        target: InspectTarget::named("symbol"),
        backing: ByteBacking::Reassembled {
            bytes: vec![1, 0].into(),
            source_ranges: vec![0..1, 2..3],
        },
        before: 10,
        after: 11,
    }];
    let record = RecordContext {
        frame: &session.frames[0],
        source: &session.source,
        format: session.format,
        units: &session.sub_units,
        projected: Some(Ok(&units)),
        sample: false,
        output: analyzer_core::RecordOutput::Unclocked,
        epoch: None,
        description: None,
    };
    let projection = &record.projected.unwrap().unwrap()[0];
    assert_eq!(
        projection
            .backing
            .source_bytes(record.source)
            .unwrap()
            .as_ref(),
        &[1, 0]
    );
    assert_eq!(projection.backing.local_byte(1), None);
    assert_eq!(projection.backing.local_byte(2), Some(1));
    assert_eq!(projection.backing.local_byte(projection.before), None);
}

#[test]
fn empty_host_preserves_tracks_packets_samples_and_individual_bytes() {
    let session = fixture(
        TrackAnalyzers::default(),
        CodecKind::known(MOVIE, "Example"),
    );
    assert!(session.analysis_views(TrackId(0)).is_empty());
    assert_eq!(session.presentation().samples().len(), 2);
    assert_eq!(session.track_frames(TrackId(0)).len(), 2);
    let mut stack = session.resolve_lineage(EntityAnchor::SubUnit(SubUnitId(1)));
    assert_eq!(stack.slots.len(), 3);
    let second = stack.active_node().unwrap();
    assert_eq!(second.byte_range, 1..2);
    let view = inspect_lineage_node(&session, second).unwrap();
    assert_eq!(&view.raw_bytes[..], &[2]);
    stack.step_sibling(2, -1);
    assert_eq!(stack.active_node().unwrap().sub_unit_id, Some(SubUnitId(0)));
    let next = session.resolve_lineage_for(EntityAnchor::Packet(PacketId(0)), Some(FrameId(1)));
    assert_eq!(
        next.slots[1].active_node().unwrap().frame_id,
        Some(FrameId(1))
    );
    let invalid =
        session.resolve_lineage_for(EntityAnchor::Packet(PacketId(0)), Some(FrameId(100)));
    assert_eq!(
        invalid.slots[1].active_node().unwrap().frame_id,
        Some(FrameId(0))
    );
}

#[test]
fn syntax_reveal_checks_source_identity_even_without_a_reader() {
    let create = || {
        fixture(
            TrackAnalyzers::default(),
            CodecKind::known(MOVIE, "Example"),
        )
    };
    let session = create();
    let stack = session.resolve_lineage(EntityAnchor::SubUnit(SubUnitId(1)));
    let mut view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
    let path = view.tree.node_path(view.tree.root().unwrap().id);
    assert!(!view.can_expand(Expansion::Byte(0)));
    assert!(!view.expand(&session, Expansion::Path(&path)).unwrap());
    assert!(matches!(
        view.expand(&session, Expansion::Path("missing")),
        Err(ExpansionError::NoMatch)
    ));
    let other = create();
    for request in [
        Expansion::Byte(0),
        Expansion::Path(&path),
        Expansion::Restore(&path),
        Expansion::Node(view.tree.root().unwrap().id),
    ] {
        assert!(matches!(
            view.expand(&other, request),
            Err(ExpansionError::SourceMismatch)
        ));
    }
    assert!(!view.expansion_limited());
}

#[test]
fn late_display_distinguishes_sample_action_source_picture_and_trigger() {
    let mut set = TrackAnalyzers::default();
    set.register_video(MOVIE, Synthetic::default()).unwrap();
    let session = fixture(set.clone(), CodecKind::known(MOVIE, "Example"));
    let g = session.presentation();
    assert_eq!(g.actions_for_record(FrameId(0)).count(), 2);
    assert_eq!(g.pictures().len(), 2);
    assert_eq!(g.displays().len(), 2);
    assert_eq!(
        g.action(DecodeActionId(0)).unwrap().sample,
        Some(SampleId(0))
    );
    assert_eq!(g.action(DecodeActionId(0)).unwrap().display, None);
    assert_eq!(
        g.display(DisplayEventId(0)).unwrap().target,
        Ok(PictureId(1))
    );
    assert_eq!(
        g.display(DisplayEventId(1)).unwrap().target,
        Ok(PictureId(0))
    );
    let original = session
        .analysis_key(VIEW, AnalysisEntity::Picture(PictureId(0)))
        .unwrap();
    let trigger = session
        .analysis_key(VIEW, AnalysisEntity::Display(DisplayEventId(1)))
        .unwrap();
    assert_ne!(original, trigger);
    assert_eq!(
        session.resolve_analysis(original),
        Some(EntityAnchor::SubUnit(SubUnitId(0)))
    );
    assert_eq!(
        session.resolve_analysis(trigger),
        Some(EntityAnchor::SubUnit(SubUnitId(2)))
    );
    assert_eq!(
        session
            .action_spans(DecodeActionId(2))
            .next()
            .unwrap()
            .range,
        2..3
    );
    assert_eq!(
        session.resolve_analysis(AnalysisKey {
            revision: 2,
            ..trigger
        }),
        None
    );
    assert_eq!(
        fixture(set.clone(), CodecKind::known(MOVIE, "Example")).resolve_analysis(trigger),
        None
    );
    let unknown = fixture(set, CodecKind::Unknown(MOVIE.0.to_string()));
    assert!(unknown.analysis_views(TrackId(0)).is_empty());
    assert_eq!(
        unknown
            .presentation()
            .actions_for_record(FrameId(0))
            .count(),
        0
    );
}

#[test]
fn reject_conflicts_without_replacing_the_installed_analyzer() {
    let mut set = TrackAnalyzers::default();
    let audio = CodecId::literal("test-audio");
    assert_eq!(
        set.register_audio(audio, WrongKind),
        Err(RegistrationError::InvalidView {
            codec: audio,
            key: VIEW
        })
    );
    assert!(set.audio(audio).is_none());
    set.register_video(MOVIE, Synthetic::default()).unwrap();
    assert_eq!(
        set.register_audio(MOVIE, WrongKind),
        Err(RegistrationError::Duplicate(MOVIE))
    );
    assert_eq!(set.views(MOVIE)[0].key, VIEW);
}

#[test]
fn repeated_names_need_an_explicit_unit_even_when_a_sibling_matches() {
    use analyzer_core::schema::{SyntaxLookup, lookup_syntax};
    let mut set = TrackAnalyzers::default();
    set.register_video(MOVIE, Synthetic::default()).unwrap();
    let s = fixture(set, CodecKind::known(MOVIE, "Example"));
    let frame = s.frame(FrameId(0)).unwrap();
    assert_eq!(lookup_syntax("code", frame, &s), SyntaxLookup::Ambiguous);
    assert_eq!(
        lookup_syntax("unit[1].code", frame, &s),
        SyntaxLookup::Value(FieldValue::Int(2))
    );
    let matches = |q| FilterExpr::parse(q).unwrap().unwrap().matches(frame, &s);
    assert!(!matches("syntax.code == 1"));
    assert!(!matches("syntax.unit[0].code == 2"));
    assert!(matches("syntax.unit[1].code == 2"));
    assert!(!matches("syntax.unit[8].code == 2"));
    for bad in [
        "syntax.unit[-1].code",
        "syntax.unit[x].code",
        "syntax.unit[0]",
        "syntax.unit[999999999999999999999999].x",
    ] {
        assert!(FilterExpr::parse(bad).is_err());
    }
}

#[test]
fn readers_reject_duplicate_keys_and_do_not_break_ties_by_order() {
    use analyzer_core::detect::{FormatReader, ReaderConflict, Readers};
    const A: InputFormat = InputFormat::new("example-A", &FormatProfile::new("A", "A"));
    const B: InputFormat = InputFormat::new("example-B", &FormatProfile::new("B", "B"));
    fn reader(format: InputFormat) -> FormatReader<()> {
        FormatReader {
            signature: |b| b == b"shared",
            extension: |e| e == "test",
            ..FormatReader::new(format, |_, _| Ok(()))
        }
    }
    assert!(matches!(Readers::try_new(&[reader(A),reader(A)]),Err(ReaderConflict(id)) if id==A.id));
    let b = FormatReader {
        extension: |_| false,
        ..reader(B)
    };
    let table = [reader(A), b];
    let readers = Readers::try_new(&table).unwrap();
    assert_eq!(
        readers.detect(b"shared", Some(std::path::Path::new("input.test"))),
        InputFormat::UNKNOWN
    );
    assert_eq!(
        readers.detect(b"other", Some(std::path::Path::new("input.TEST"))),
        A
    );
    let empty = Readers::<()>::try_new(&[]).unwrap();
    assert_eq!(empty.detect(b"shared", None), InputFormat::UNKNOWN);
    let source = ByteSource::from_bytes("user.test", vec![0].into());
    assert!(matches!(
        empty.read(A, &source, &mut (), &mut |_, _, _| Ok(())),
        Err(AnalyzerError::UnsupportedFormat(_))
    ));
}

#[test]
fn filters_complete_track_ids_without_importing_analyzers_or_trusting_labels() {
    let session = fixture(
        TrackAnalyzers::default(),
        CodecKind::known(MOVIE, "Display string"),
    );
    let registry = FieldRegistry::builtin();
    let suggestions = registry.suggest_for("frame.codec == ", &session.tracks);
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].key, "example-pictures");
    let filter = FilterExpr::parse(&suggestions[0].insert_text)
        .unwrap()
        .unwrap();
    assert!(filter.matches(&session.frames[0], &session));
    let foreign = fixture(
        TrackAnalyzers::default(),
        CodecKind::Unknown(MOVIE.0.to_string()),
    );
    assert!(!filter.matches(&foreign.frames[0], &foreign));
    assert!(
        registry
            .suggest_for("frame.codec == ", &foreign.tracks)
            .is_empty()
    );
}

#[test]
fn external_wire_records_keep_framing_and_each_direction_out_of_media_offsets() {
    #[derive(Debug)]
    struct Captured(Navigation);
    impl SessionQueries for Captured {
        fn navigation(&self) -> &Navigation {
            &self.0
        }
        fn maps_transport_bytes(&self, _: SessionOrigin) -> bool {
            true
        }
    }
    const INBOUND: WirePart = WirePart {
        direction: WireDirection::Rx,
        protocol: "Example",
        label: "Fragment",
        layout: WireLayout::Framed { header_suffix: "|" },
        target: InspectTarget::named("example.fragment"),
    };
    const OUTBOUND: WirePart = WirePart {
        direction: WireDirection::Tx,
        ..INBOUND
    };
    let source = ByteSource::from_bytes("external", vec![42, 43].into());
    let mut records = Records::<()>::default();
    for (i, (kind, a, b)) in [(&OUTBOUND, 2, 3), (&INBOUND, 42, 43)]
        .into_iter()
        .enumerate()
    {
        records.transport.push(TransportEvent {
            id: TransportId(i as u32),
            index: i,
            timestamp_us: 0,
            // Neither this text nor the event label chooses a stream.
            direction: "other".into(),
            protocol: "custom".into(),
            summary: String::new(),
            byte_range: 0..0,
            inspect_target: kind.target,
            wire: Some(WireRecord {
                kind,
                chunk_number: None,
                bytes: vec![b'2', b'|', a, b, b'!'].into(),
                data_range: 2..4,
                media: Some(WireMediaMapping {
                    wire_start: 2,
                    source: 0..2,
                }),
            }),
        });
    }
    let nav = Navigation::link(false, &records, None, &mut (), |_, _| unreachable!()).unwrap();
    let format = InputFormat::UNKNOWN;
    let summary = nav.summary(format, source.len(), &records, None, true);
    let session = Publication {
        source_id: SourceId::allocate(),
        revision: 1,
        origin: SessionOrigin::Recording,
        has_packet_arrivals: false,
        format,
        queries: Arc::new(Captured(nav)),
    }
    .publish(source, records, SnapshotVec::default(), summary, None);
    assert_eq!(session.wire_protocol(), Some("Example"));
    assert_eq!(
        session.wire_record_span(TransportId(0)),
        Some((WireDirection::Tx, 0..5))
    );
    assert_eq!(
        session.wire_record_span(TransportId(1)),
        Some((WireDirection::Rx, 0..5))
    );
    assert_eq!(
        session.wire_record_at(WireDirection::Rx, 3),
        Some((TransportId(1), 3))
    );
    assert_eq!(session.wire_record_at(WireDirection::Rx, 5), None);
    assert_eq!(
        session.wire_media_spans(1..2),
        vec![WireSegment {
            record: TransportId(1),
            wire: 3..4,
            media: 1..2
        }]
    );
    assert_eq!(
        session.wire_stream(WireDirection::Tx).unwrap().as_slice(),
        b"2|\x02\x03!"
    );
}
