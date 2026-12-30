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

mod demuxed_vvc {
    use super::*;
    use crate::ingest::elementary::FrameSyntax;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use codec_vvc::{
        VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcConfig, VvcNalUnit, VvcNaluHeader,
        VvcNaluType,
    };

    fn pictures() -> Vec<VideoFrameUnit> {
        let stream = VvcAnnexB::decode_exact(&include_bytes!("../../tests/vtm.vvc")[..]).unwrap();
        let mut assembler = VvcAccessUnitAssembler::default();
        let mut pictures = Vec::new();
        for nalu in stream.units() {
            pictures.extend(assembler.push(nalu.nal.clone(), ()).unwrap());
        }
        pictures.extend(assembler.finish().unwrap());
        pictures
            .into_iter()
            .map(|unit| VideoFrameUnit::Vvc {
                unit: Box::new(unit),
            })
            .collect()
    }

    fn info() -> VideoFrameInfo {
        VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            FrameType::CodedFrames,
            MediaFrameTimestamp::new(0, 0),
        )
    }

    #[test]
    fn exact_nal_groups_bind_only_to_this_tracks_inband_parameters() {
        let mut draft = IngestDraft::default();
        let mut reader = DemuxedVideo::default();
        let mut source = vec![0xee; 5];
        let info = info();
        for (i, payload) in pictures().iter().enumerate() {
            let input = VideoInput::Sample(&info, payload);
            let start = source.len();
            let record = reader.index(&mut draft, FrameId(i as u32), input, |bytes| {
                let at = source.len();
                source.extend_from_slice(bytes);
                at..source.len()
            });
            assert!(!record.damaged);
            assert_eq!(
                record.kind,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                }
            );
            assert_eq!(record.range, start..source.len());
            assert_eq!(input.cost(), (source.len() - start, record.units.len() + 1));
            let VideoFrameUnit::Vvc { unit } = payload else {
                unreachable!()
            };
            for (&id, (nal, ())) in record.units.iter().zip(unit.units()) {
                let sub = &draft.sub_units[id.0 as usize];
                assert_eq!(sub.frame_id, FrameId(i as u32));
                assert_eq!(
                    &source[sub.byte_range.clone()],
                    nal.encode_to_vec().unwrap()
                );
            }
        }
        let frames = draft.container_configs.video_assembly.frames();
        assert_eq!(frames.len(), 3);
        for (i, (group, vcl)) in [(0..7, 5), (7..10, 8), (10..13, 11)]
            .into_iter()
            .enumerate()
        {
            let frame = &frames[i];
            assert_eq!(frame.record, FrameId(i as u32));
            assert_eq!(frame.group, group);
            assert_eq!(frame.coded, vcl..vcl + 1);
            let FrameSyntax::Vvc {
                poc_lsb,
                parameters: Some(positions),
                ..
            } = &frame.syntax
            else {
                panic!()
            };
            assert_eq!(*poc_lsb, i as u16);
            assert_eq!(
                positions.as_ref(),
                &[SubUnitId(1), SubUnitId(2), SubUnitId(4), SubUnitId(3)]
            );
        }
    }

    #[test]
    fn a_fresh_sdp_baseline_cannot_reuse_equal_pre_loss_parameter_origins() {
        let nals = key_nals();
        let key = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
        let baseline = VvcConfig::try_new(None, nals[1].clone(), nals[2].clone()).unwrap();
        // Lost packet, fresh assembler. Only the two APS and the IDR are
        // received. Equal parameter values suppress the second announcement.
        let recovered = VvcAccessUnit::try_new(Some(baseline), nals[3..6].to_vec()).unwrap();
        assert_eq!(key.config(), recovered.config());
        assert_eq!(
            positions([(key, true), (recovered, false)]),
            [Some(vec![1, 2, 4, 3]), None]
        );
    }

    fn key_nals() -> Vec<VvcNalUnit> {
        let VideoFrameUnit::Vvc { unit } = pictures().remove(0) else {
            unreachable!()
        };
        unit.into_nals()
    }

    fn indexed(
        stream: impl IntoIterator<Item = (VvcAccessUnit, bool)>,
    ) -> crate::ingest::elementary::AssemblyIndex {
        let mut reader = DemuxedVideo::default();
        let mut draft = IngestDraft::default();
        let info = info();
        let (mut at, mut id) = (0, 0);
        let mut push = |input: VideoInput<'_>| {
            let record = reader.index(&mut draft, FrameId(id), input, |b| {
                let start = at;
                at += b.len();
                start..at
            });
            assert!(!record.damaged);
            id += 1;
        };
        for (unit, announced) in stream {
            if announced {
                push(VideoInput::Configuration(&unit.config().clone().into()));
            }
            push(VideoInput::Sample(
                &info,
                &VideoFrameUnit::Vvc {
                    unit: Box::new(unit),
                },
            ));
        }
        draft.container_configs.video_assembly
    }

    fn positions(stream: impl IntoIterator<Item = (VvcAccessUnit, bool)>) -> Vec<Option<Vec<u32>>> {
        indexed(stream)
            .frames()
            .iter()
            .map(|frame| {
                let FrameSyntax::Vvc { parameters, .. } = &frame.syntax else {
                    unreachable!()
                };
                parameters
                    .as_ref()
                    .map(|ids| ids.iter().map(|id| id.0).collect())
            })
            .collect()
    }

    #[test]
    fn an_unrecorded_pps_breaks_replay_only_when_first_selected() {
        // The upstream assembler received PPS 1 before recording started.
        // The first recorded IDR carries PPS 0. POC 1 uses PPS 1 just once.
        let nals = key_nals();
        let mut payload = nals[2].payload().to_vec();
        payload[0] = 4;
        let pps = VvcNalUnit::try_new(nals[2].header(), payload.into()).unwrap();
        let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&pps]).unwrap();
        let control = include_bytes!("../../tests/vtm.vvc");
        let mut raw = control.to_vec();
        raw[376..382].copy_from_slice(&[0x92, 0x01, 0x94, 0x52, 0x81, 0xbc]);
        raw.extend_from_slice(control);
        let mut pictures = Vec::new();
        for input in VvcAnnexB::decode_exact(raw.as_slice()).unwrap().units() {
            pictures.extend(reader.push(input.nal.clone(), ()).unwrap());
        }
        pictures.extend(reader.finish().unwrap());
        let index = indexed(pictures.into_iter().map(|picture| (picture, false)));
        assert_eq!(index.frames().len(), 6);
        for (i, frame) in index.frames().iter().enumerate() {
            let picture = index.vvc_references.lists.picture(frame.record).unwrap();
            let crate::PictureDetails::ReferenceSet { decode_start, .. } = picture.details else {
                panic!("missing VVC reference set")
            };
            assert_eq!(picture.poc, (i % 3) as i64);
            assert_eq!(index.vvc_active_parameters(frame).next().is_some(), i != 1);
            let expected = match i {
                0 => Some(FrameId(0)),
                1 | 2 => None,
                _ => Some(FrameId(3)),
            };
            assert_eq!(decode_start, expected);
        }
    }

    #[test]
    fn inband_updates_keep_the_unchanged_origins_and_apply_suffixes_one_picture_later() {
        let nals = key_nals();
        let mut assembler = VvcAccessUnitAssembler::default();
        let mut picture = |nals: &[VvcNalUnit]| {
            for nal in nals {
                assert!(assembler.push(nal.clone(), ()).unwrap().is_none());
            }
            assembler.finish().unwrap().unwrap()
        };
        let key = picture(&nals);
        let mut bytes = nals[2].payload().to_vec();
        bytes[5] ^= 0x08; // PPS CABAC initialization flag, unused by this IDR.
        let pps = VvcNalUnit::try_new(nals[2].header(), bytes.into()).unwrap();
        let suffix = VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
            nals[3].payload().clone(),
        )
        .unwrap();
        let changed = picture(&[pps, nals[5].clone(), suffix]);
        let next = picture(&nals[5..6]);
        let after = picture(&nals[5..6]);
        assert_ne!(key.config(), changed.config());
        assert_ne!(changed.config(), next.config());
        assert_eq!(next.config(), after.config());
        assert_eq!(
            positions([
                (key.clone(), true),
                (changed, true),
                (next.clone(), true),
                (after, false)
            ]),
            [
                Some(vec![1, 2, 4, 3]),
                Some(vec![1, 7, 4, 3]),
                Some(vec![1, 7, 4, 9]),
                Some(vec![1, 7, 4, 9]),
            ]
        );
        assert_eq!(positions([(key, true), (next, true)])[1], None);
    }

    #[test]
    fn vvc_external_declarations_are_track_local_forward_only_and_gap_sensitive() {
        let nals = key_nals();
        let original = VvcConfig::try_new(None, nals[1].clone(), nals[2].clone()).unwrap();
        let mut bytes = nals[2].payload().to_vec();
        bytes[5] ^= 0x08; // Same PPS id, a different CABAC initialization flag.
        let pps = VvcNalUnit::try_new(nals[2].header(), bytes.into()).unwrap();
        let replacement = VvcConfig::try_new(None, nals[1].clone(), pps).unwrap();
        let key = |cfg: &VvcConfig| VideoFrameUnit::Vvc {
            unit: Box::new(VvcAccessUnit::try_new(Some(cfg.clone()), nals[3..6].to_vec()).unwrap()),
        };
        let mut reader = DemuxedVideo::default();
        let mut draft = IngestDraft::default();
        let mut at = 0;
        let info = info();
        let mut push = |id, input| {
            let record = reader.index(&mut draft, FrameId(id), input, |bytes| {
                let start = at;
                at += bytes.len();
                start..at
            });
            assert!(!record.damaged);
            if matches!(input, VideoInput::Configuration(_)) {
                assert!(record.range.is_empty() && record.units.is_empty());
            }
        };
        let first = key(&original);
        let second = key(&replacement);
        let a = VideoConfig::from(original.clone());
        let b = VideoConfig::from(replacement.clone());
        push(0, VideoInput::Sample(&info, &first));
        push(1, VideoInput::Configuration(&a));
        push(2, VideoInput::Sample(&info, &first));
        // Same sets, fresh assembler after loss. No new declaration.
        push(3, VideoInput::Sample(&info, &first));
        push(4, VideoInput::Configuration(&a));
        push(5, VideoInput::Sample(&info, &second));
        push(6, VideoInput::Configuration(&a));
        push(7, VideoInput::Configuration(&b));
        push(8, VideoInput::Sample(&info, &second));
        // The upstream assembler already had APS when this capture began.
        // The present declaration only proves the SPS and PPS.
        let key = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
        let bare =
            VvcAccessUnit::try_new(Some(key.config().clone()), vec![nals[5].clone()]).unwrap();
        push(9, VideoInput::Configuration(&a));
        push(
            10,
            VideoInput::Sample(
                &info,
                &VideoFrameUnit::Vvc {
                    unit: Box::new(bare),
                },
            ),
        );
        let assembly = &draft.container_configs.video_assembly;
        let declared = |id| {
            let frame = assembly.for_record(FrameId(id)).next().unwrap();
            assert!(matches!(
                frame.syntax,
                FrameSyntax::Vvc {
                    parameters: None,
                    ..
                }
            ));
            assembly.external_vvc_config(frame)
        };
        assert_eq!(declared(0), None);
        assert_eq!(declared(2), Some(&original));
        assert_eq!(declared(3), None);
        assert_eq!(declared(5), None);
        assert_eq!(declared(8), Some(&replacement));
        assert_eq!(declared(10), Some(&original));
        let partial = assembly.for_record(FrameId(10)).next().unwrap();
        assert!(assembly.vvc_active_parameters(partial).next().is_none());
        assert!(assembly.vvc_restart_parameters(partial).next().is_none());
        assert!(matches!(
            assembly
                .vvc_references
                .lists
                .picture(partial.record)
                .unwrap()
                .details,
            crate::PictureDetails::ReferenceSet {
                decode_start: None,
                ..
            }
        ));
        // The declared sets came from the configuration, not the completed
        // picture's snapshot (which also contains two in-band APS).
        assert!(declared(2).unwrap().aps().is_empty());
        assert!(declared(8).unwrap().aps().is_empty());
    }

    #[test]
    fn vvc_restart_inherits_sdp_and_inactive_physical_slots_only_while_continuous() {
        use crate::ingest::elementary::VvcRestartParameter;

        let nals = key_nals();
        let cfg = VvcConfig::try_new(None, nals[1].clone(), nals[2].clone()).unwrap();
        let mut pps = nals[2].payload().to_vec();
        pps[0] = 4; // PPS 1, never selected by these IDRs.
        let pps = VvcNalUnit::try_new(nals[2].header(), pps.into()).unwrap();
        let mut assembler = VvcAccessUnitAssembler::with_config(cfg.clone());
        for nal in std::iter::once(&pps).chain(&nals[3..6]) {
            assert!(assembler.push(nal.clone(), ()).unwrap().is_none());
        }
        let first = assembler.finish().unwrap().unwrap();
        assert!(assembler.push(nals[5].clone(), ()).unwrap().is_none());
        let next = assembler.finish().unwrap().unwrap();
        let fresh = VvcAccessUnit::try_new(Some(cfg.clone()), nals[3..6].to_vec()).unwrap();
        let mut draft = IngestDraft::default();
        let mut reader = DemuxedVideo::default();
        let info = info();
        let mut offset = 0;
        let mut push = |id, input: VideoInput<'_>| {
            let record = reader.index(&mut draft, FrameId(id), input, |bytes| {
                let start = offset;
                offset += bytes.len();
                start..offset
            });
            assert!(!record.damaged);
        };
        push(0, VideoInput::Configuration(&cfg.clone().into()));
        for (i, unit) in [first, next, fresh].into_iter().enumerate() {
            push(
                i as u32 + 1,
                VideoInput::Sample(
                    &info,
                    &VideoFrameUnit::Vvc {
                        unit: Box::new(unit),
                    },
                ),
            );
        }
        let index = &draft.container_configs.video_assembly;
        let frames = index.frames();
        assert_eq!(frames.len(), 3);
        for (i, physical) in [(0, vec![]), (1, vec![0, 1, 2]), (2, vec![])] {
            let mut units = vec![];
            let mut external = vec![];
            for binding in index.vvc_restart_parameters(&frames[i]) {
                match binding {
                    VvcRestartParameter::Unit(id) => units.push(id.0),
                    VvcRestartParameter::Declared { record, nal } => {
                        assert_eq!(record, FrameId(0));
                        external.push(nal);
                    }
                }
            }
            units.sort_unstable();
            assert_eq!(units, physical);
            let active: Vec<_> = index.vvc_active_parameters(&frames[i]).collect();
            if i < 2 {
                assert_eq!(external, [cfg.sps(), cfg.pps()]);
                // The inactive PPS 1 is useful at cold restart but must never
                // influence contextual inspection of either IDR. Both pictures
                // refer to the two APS from the first picture's prefix.
                assert!(matches!(
                    active.as_slice(),
                    [
                        VvcRestartParameter::Declared { record: FrameId(0), nal: sps },
                        VvcRestartParameter::Declared { record: FrameId(0), nal: pps },
                        VvcRestartParameter::Unit(SubUnitId(2)),
                        VvcRestartParameter::Unit(SubUnitId(1)),
                    ] if *sps == cfg.sps() && *pps == cfg.pps()
                ));
            } else {
                assert!(external.is_empty());
                assert!(active.is_empty());
            }
        }
    }

    #[test]
    fn standalone_or_reconfigured_pictures_never_borrow_an_unrelated_origin() {
        let pictures = pictures();
        let info = info();
        let key = VideoInput::Sample(&info, &pictures[0]);
        let delta = VideoInput::Sample(&info, &pictures[1]);
        let VideoFrameUnit::Vvc { unit } = &pictures[0] else {
            unreachable!()
        };
        let declaration = VideoConfig::from(unit.config().clone());
        let mut mismatch = info.clone();
        mismatch.codec_id = VideoCodecCommon::AVC;

        // Same PPS ID, different pps_cabac_init_present_flag. The new
        // snapshot was learned out of band and the IDR does not use the flag.
        let pps = unit.config().pps();
        let mut changed = pps.payload().to_vec();
        changed[5] ^= 0x08;
        let pps = VvcNalUnit::try_new(pps.header(), changed.into()).unwrap();
        let slice = unit.units()[5].0.clone();
        let changed =
            VvcAccessUnit::try_new(Some(unit.config().clone()), vec![pps, slice.clone()]).unwrap();
        let external = VideoFrameUnit::Vvc {
            unit: Box::new(
                VvcAccessUnit::try_new(Some(changed.config().clone()), vec![slice]).unwrap(),
            ),
        };
        let mut draft = IngestDraft::default();
        let mut at = 0;
        let mut push = |reader: &mut DemuxedVideo, id, input: VideoInput<'_>| {
            reader.index(&mut draft, FrameId(id), input, |bytes| {
                let start = at;
                at += bytes.len();
                start..at
            })
        };
        let mut track = DemuxedVideo::default();
        push(&mut track, 0, key);
        push(&mut DemuxedVideo::default(), 1, delta);
        push(&mut track, 2, VideoInput::Sample(&info, &external));
        push(&mut track, 3, key);
        let config = push(&mut track, 4, VideoInput::Configuration(&declaration));
        assert!(config.units.is_empty() && config.range.is_empty());
        push(&mut track, 5, delta);
        push(&mut track, 6, key);
        let bad = push(&mut track, 7, VideoInput::Sample(&mismatch, &pictures[0]));
        assert!(bad.damaged && bad.units.is_empty());
        assert_eq!(bad.kind, FrameKind::VideoDelta);
        push(&mut track, 8, delta);
        let assembly = &draft.container_configs.video_assembly;
        assert_eq!(assembly.frames().len(), 7);
        for id in [1, 2, 5, 8] {
            let frame = assembly.for_record(FrameId(id)).next().unwrap();
            assert!(matches!(
                &frame.syntax,
                FrameSyntax::Vvc {
                    parameters: None,
                    ..
                }
            ));
        }
        assert!(assembly.for_record(FrameId(7)).next().is_none());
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
