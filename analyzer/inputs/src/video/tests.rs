//! Install an independent analysis identity over a real, compatible input
//! grammar. Both readers must route through the supplied binding, and neither
//! should require the built-in VP8 analyzer or a playback library.
use super::*;
use crate::{
    ByteSource, EntityAnchor, RecordContext, SessionBuilder, SessionOrigin, formats,
    ingest::{IngestDraft, flv::FlvTagIndexer, ivf},
    inspect_lineage_node,
    presentation::PresentationIndex,
};
use codec_vp8::frame::Vp8Frame;
use ivf_formats::{IvfFrame, IvfHeader};
use wire_codec::{WireDecode, WireEncode, WireInspect};

const CUSTOM: Bindings = Bindings(&[PROVIDER]);
const DUPLICATE_ID: Bindings = Bindings(&[PROVIDER, PROVIDER]);
const DUPLICATE_INPUT: Bindings = Bindings(&[PROVIDER, vp::VP8]);
const CODEC: CodecId = CodecId::literal("test.visibility");
const KIND: SubUnitKind = SubUnitKind::named("TestPicture");
const TARGET: InspectTarget = InspectTarget::named("TestPicture");
const PROVIDER: Binding = provider(VideoCodecCommon::VP8, create::<Visibility>);
const TEST_SYNTAX: &[Syntax] = &[Syntax::new(TARGET, "TEST", RecordRole::Video, |raw, _| {
    trace(Vp8Frame::inspect_bytes(raw))
})];
const fn provider(common: VideoCodecCommon, create: fn() -> Box<dyn AccessUnits>) -> Binding {
    Binding {
        codec: CodecKind::known(CODEC, "Visibility"),
        common: Some(common),
        install: install::<Visibility>,
        create,
        limit: Some(|_| None),
        configuration: None,
        syntax: TEST_SYNTAX,
        roots: &["vp8_frame"],
        unit: |kind| {
            (kind == KIND).then_some(UnitProfile {
                badge: "TEST",
                role: UnitRole::Video,
            })
        },
        sample: |raw, _, _| trace(Vp8Frame::inspect_bytes(raw)),
        contextual: |_, _, _| None,
        mount: None,
    }
}

#[derive(Default, Debug, Clone)]
struct Visibility;

impl AccessUnits for Visibility {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        packet.append(KIND, TARGET, "Visibility");
        Outcome::new(
            FrameKind::VideoDelta,
            Vp8Frame::decode_exact(packet.bytes).is_err(),
        )
    }
}

impl VideoAnalyzer for Visibility {
    fn observe(
        &mut self,
        r: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> crate::AnalyzerResult<Option<FrameId>> {
        assert!(r.sample);
        if !r.frame.is_corrupted {
            let unit = r.children().next().unwrap();
            let frame =
                Vp8Frame::decode_exact(r.source.slice_bytes(unit.byte_range.clone())?).unwrap();
            // This synthetic grammar resets its entire state on a hidden
            // picture without promoting the record to an export keyframe.
            if !frame.header.show_frame {
                graph.set_restart(r.frame.id, crate::presentation::Restart::Candidate);
            }
            graph.reconstruct(
                r.frame.id,
                r.frame.track_id,
                None,
                unit.id,
                None,
                frame.header.show_frame,
            );
        }
        Ok(None)
    }
}

#[test]
fn one_binding_drives_both_envelopes_through_lineage_and_syntax() {
    let bindings = CUSTOM;
    let mut analyzers = TrackAnalyzers::default();
    bindings.install(&mut analyzers).unwrap();
    let records: [&[u8]; 3] = [&[0x21, 0, 0, 0], &[0x31, 0, 0, 0], &[0x21]];
    let mut ivf = IvfHeader {
        version: 0,
        fourcc: *b"VP80",
        width: 16,
        height: 16,
        timebase_denominator: 25,
        timebase_numerator: 1,
        frame_count: 3,
        reserved: 0,
        extension: Bytes::new(),
    }
    .encode_to_bytes()
    .unwrap()
    .to_vec();
    let mut tags = Vec::new();
    let mut flv = IngestDraft::default();
    flv.container_configs.video = bindings;
    let mut indexer = FlvTagIndexer::default();
    for (i, record) in records.iter().enumerate() {
        ivf.extend_from_slice(
            &IvfFrame {
                timestamp: i as u64,
                payload: Bytes::copy_from_slice(record),
            }
            .encode_to_bytes()
            .unwrap(),
        );
        // Enhanced FLV, inter picture with implicit zero composition time.
        let mut tag = vec![
            9,
            0,
            0,
            (5 + record.len()) as u8,
            0,
            0,
            i as u8,
            0,
            0,
            0,
            0,
            0xa3,
        ];
        tag.extend_from_slice(b"vp08");
        tag.extend_from_slice(record);
        let bytes = Bytes::from(tag);
        indexer.push_tag(&mut flv, &bytes, tags.len()).unwrap();
        tags.extend_from_slice(&bytes);
    }
    let source = ByteSource::from_bytes("test.ivf", ivf.into());
    let ivf = ivf::read(&source, &mut (), bindings).unwrap();
    for (format, source, draft, origin) in [
        (formats::IVF, source, ivf, 44),
        (
            formats::FLV,
            ByteSource::from_bytes("test.flv", tags.into()),
            flv,
            16,
        ),
    ] {
        let session =
            SessionBuilder::with_analyzers(format, SessionOrigin::Recording, analyzers.clone())
                .finish(source, draft)
                .unwrap();
        assert_eq!(session.tracks[0].codec.id(), Some(CODEC));
        let graph = session.presentation();
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.pictures().len(), 2);
        assert_eq!(graph.displays().len(), 1);
        assert_eq!(graph.has_display(FrameId(0)), Some(false));
        assert_eq!(graph.has_display(FrameId(1)), Some(true));
        assert!(session.frames[2].is_corrupted);
        assert!(!session.frames[0].is_error_propagated);
        assert!(!session.frames[1].is_error_propagated);
        assert_eq!(session.nearest_restart_before(FrameId(0)), Some(FrameId(0)));
        assert_eq!(session.nearest_restart_before(FrameId(1)), Some(FrameId(0)));
        assert_eq!(session.nearest_restart_before(FrameId(2)), Some(FrameId(0)));
        assert_eq!(session.nearest_restart_before(FrameId(3)), None);
        assert_eq!(session.nearest_keyframe_before(FrameId(1)), None);
        assert_eq!(session.export_start_frame(1), 1);
        assert!(
            session
                .clean_keyframes(session.frames[0].track_id)
                .is_empty()
        );
        assert_eq!(session.sub_units[0].byte_range, origin..origin + 4);
        for (i, unit) in session.sub_units.iter().enumerate() {
            assert_eq!(unit.kind, KIND);
            assert_eq!(session.unit_profile(unit.kind).badge, "TEST");
            let stack = session.resolve_lineage(EntityAnchor::SubUnit(unit.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.profile.badge, "TEST");
            assert_eq!(&view.raw_bytes[..], records[i]);
            assert_eq!(view.error_message.is_some(), i == 2);
            if i != 2 {
                assert!(
                    view.tree
                        .nodes
                        .iter()
                        .any(|node| node.name() == "show_frame")
                );
                let packet = &session.packets[session.frames[i].packet_ids[0].0 as usize];
                let view = crate::inspect::inspect_target_bytes(
                    &session,
                    packet.inspect_target,
                    "packet",
                    crate::ByteBacking::StreamSlice {
                        layer_range: packet.byte_range.clone(),
                        outer_range: packet.byte_range.clone(),
                    },
                    Some(unit.frame_id),
                )
                .unwrap();
                let bit = view
                    .tree
                    .nodes
                    .iter()
                    .find(|node| node.name() == "show_frame")
                    .unwrap();
                assert_eq!(
                    bit.span.start.byte as usize,
                    unit.byte_range.start - packet.byte_range.start
                );
            }
        }
    }
}

#[test]
fn demuxed_nals_use_only_the_installed_reader_and_keep_exact_offsets() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::nalu::NalUnit;
    use codec_hevc::nalu::HevcNalUnit;

    #[derive(Debug, Default)]
    struct Units;
    impl AccessUnits for Units {
        fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
            packet.append(KIND, TARGET, "Unit");
            Outcome::new(FrameKind::VideoDelta, false)
        }
    }
    const CUSTOM_AVC: Bindings = Bindings(&[provider(VideoCodecCommon::AVC, create::<Units>)]);
    const CUSTOM_HEVC: Bindings = Bindings(&[provider(VideoCodecCommon::HEVC, create::<Units>)]);
    let avc: &[u8] = &[0x09, 0xf0, 0x65, 0x88, 0x80];
    let hevc: &[u8] = &[0x46, 1, 0x50, 0x26, 1, 0xa0];
    for (custom, payload, raw, split, schema) in [
        (
            CUSTOM_AVC,
            VideoFrameUnit::H264 {
                nal_units: vec![
                    NalUnit::decode_exact(&avc[..2]).unwrap(),
                    NalUnit::decode_exact(&avc[2..]).unwrap(),
                ],
            },
            avc,
            2,
            crate::units::H264_NALU,
        ),
        (
            CUSTOM_HEVC,
            VideoFrameUnit::Hevc {
                nal_units: vec![
                    HevcNalUnit::decode_exact(&hevc[..3]).unwrap(),
                    HevcNalUnit::decode_exact(&hevc[3..]).unwrap(),
                ],
            },
            hevc,
            3,
            crate::units::HEVC_NALU,
        ),
    ] {
        let info = VideoFrameInfo::new(
            payload.codec_id(),
            FrameType::CodedFrames,
            MediaFrameTimestamp::new(0, 0),
        );
        let input = VideoInput::Sample(&info, &payload);
        assert_eq!(input.cost(), (raw.len(), 3));
        for (bindings, custom, installed) in [
            (custom, true, true),
            (Bindings(&[]), false, false),
            (Bindings::default(), false, true),
        ] {
            let mut draft = IngestDraft::default();
            draft.container_configs.video = bindings;
            let mut source = vec![0xee; 5];
            let record = DemuxedVideo::default().index(&mut draft, FrameId(42), input, |b| {
                let start = source.len();
                source.extend_from_slice(b);
                start..source.len()
            });
            assert_eq!(record.range, 5..5 + raw.len());
            assert_eq!(&source[record.range], raw);
            assert!(!record.damaged);
            if !installed {
                assert!(record.units.is_empty());
                assert!(draft.sub_units.is_empty());
                continue;
            }
            assert_eq!(record.units, [SubUnitId(0), SubUnitId(1)]);
            for (unit, bytes) in draft
                .sub_units
                .iter()
                .zip([5..5 + split, 5 + split..source.len()])
            {
                assert_eq!(unit.frame_id, FrameId(42));
                assert_eq!(unit.byte_range, bytes);
                if custom {
                    assert_eq!(unit.kind, KIND);
                    assert_eq!(unit.inspect_target, TARGET);
                } else {
                    assert!(
                        matches!(unit.kind, SubUnitKind::Tagged {schema: id, ..} if id == schema)
                    );
                }
            }
            assert_eq!(
                record.kind,
                if custom {
                    FrameKind::VideoDelta
                } else {
                    FrameKind::VideoKey
                }
            );
        }
    }
}

#[test]
fn duplicate_identity_or_input_fails_without_installing_a_prefix() {
    let mut analyzers = TrackAnalyzers::default();
    assert_eq!(
        DUPLICATE_ID.install(&mut analyzers),
        Err(RegistrationError::Duplicate(CODEC))
    );
    assert_eq!(
        DUPLICATE_INPUT.install(&mut analyzers),
        Err(RegistrationError::DuplicateInput {
            first: CODEC,
            second: crate::codecs::VP8_ID
        })
    );
    assert!(analyzers.video(CODEC).is_none());
    assert!(analyzers.video(crate::codecs::VP8_ID).is_none());
    CUSTOM.install(&mut analyzers).unwrap();
    assert!(analyzers.video(CODEC).is_some());
}
