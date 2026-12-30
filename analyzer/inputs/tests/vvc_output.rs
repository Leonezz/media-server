//! VVenC 1.14.0, ffmpeg trace_headers in decoding order. An ordinary
//! capture end and a coded end-of-bitstream have different evidence.
use analyzer_inputs::{
    AnalysisSession, FrameKind, Inputs, PictureDetails, ReferenceTarget, SliceKind, SubUnitId,
    ViewKind,
    ingest::{
        elementary::{FrameSyntax, assemblies},
        mpegts::vvc_source,
    },
    presentation::{PictureId, PictureOutput, Restart},
    record_preview_compatible,
};
use codec_vvc::{
    VvcAccessUnitAssembler, VvcAnnexB, VvcCodecError, VvcNalUnit, VvcNaluHeader, VvcNaluType,
};
use std::path::Path;
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireEncode};

#[path = "mpegts/vvc_fixture.rs"]
mod vvc_fixture;

#[path = "../../../codec/vvc/tests/support/refresh.rs"]
mod refresh;

#[path = "../../../codec/vvc/tests/support/rpr.rs"]
mod rpr;

#[path = "../../../codec/vvc/tests/support/subpictures.rs"]
mod subpictures;

#[path = "vvc_output/layered.rs"]
mod layered;

const VVENC: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const POC: [i32; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];

fn raw(bytes: Vec<u8>) -> AnalysisSession {
    Inputs::from_bytes("test.vvc", bytes.into(), Some(Path::new("test.vvc"))).unwrap()
}

fn append(bytes: &mut Vec<u8>, nal: &VvcNalUnit) {
    bytes.extend_from_slice(&[0, 0, 0, 1]);
    bytes.extend(nal.encode_to_vec().unwrap());
}

fn with_eob(data: &[u8]) -> Vec<u8> {
    let mut bytes = data.to_vec();
    let eob = VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::EobNut), Bytes::new()).unwrap();
    append(&mut bytes, &eob);
    bytes
}

#[test]
fn vvc_record_colour_follows_a_single_release_across_a_clvs_boundary() {
    use analyzer_inputs::indexed_video_color;
    let hdr = include_bytes!("../../../codec/vvc/tests/vvenc-hdr.vvc");
    // Take one IDR from each CLVS. Only the second IDR bumps a picture.
    // H.274 §8.34.2 persistent infrared modality suppresses VUI colour.
    let infrared = [0, 0, 0, 1, 0, 0xb9, 218, 5, 0x45, 0x33, 0x0c, 0x60, 1, 0x80];
    let first = &hdr[..810];
    let suppressed = [&hdr[..195], &infrared, &hdr[195..810]].concat();
    for (producer, next, visible) in [
        (first, suppressed.as_slice(), true),
        (suppressed.as_slice(), first, false),
    ] {
        let s = raw([producer, next].concat());
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 2);
        let (a, b) = (&frames[0], &frames[1]);
        let graph = s.presentation();
        let display = graph.sole_record_display(b.record).unwrap();
        assert_eq!(
            graph.display_instruction(display.id).unwrap().record,
            a.record
        );
        let vui = s.picture_references(a.record).unwrap().color.unwrap();
        assert_eq!(s.picture_references(b.record).unwrap().color, Some(vui));
        assert_eq!(indexed_video_color(&s, a.record), visible.then_some(vui));
        assert_eq!(indexed_video_color(&s, b.record), visible.then_some(vui));
    }
    // Five pictures released by one EOB have no unique record colour.
    let s = raw(with_eob(hdr));
    let last = assemblies(&s).unwrap().frames().last().unwrap().record;
    assert_eq!(s.presentation().displays().len(), 5);
    assert!(s.picture_references(last).unwrap().color.is_some());
    assert!(indexed_video_color(&s, last).is_none());
}

fn check_b_pictures(s: &AnalysisSession, count: usize) {
    assert!(
        s.analysis_views(s.tracks[0].id)
            .iter()
            .map(|v| v.kind)
            .eq([ViewKind::Presentation, ViewKind::References])
    );
    let graph = s.presentation();
    let frames = assemblies(s).unwrap().frames();
    assert_eq!(frames.len(), POC.len());
    assert_eq!(graph.pictures().len(), POC.len());
    assert_eq!(graph.displays().len(), count);
    for (i, (&poc, frame)) in POC.iter().zip(frames.iter()).enumerate() {
        let refs = s.picture_references(frame.record).unwrap();
        assert_eq!(refs.poc, i64::from(poc));
        assert_eq!(refs.slices.len(), 1);
        let slice = &refs.slices[0];
        assert!(
            assemblies(s)
                .unwrap()
                .vvc_resampled_references(slice.sub_unit_id)
                .is_empty()
        );
        assert_eq!(slice.sub_unit_id, SubUnitId(frame.coded.start as u32));
        assert_eq!(
            slice.slice_type,
            if i == 0 { SliceKind::I } else { SliceKind::B }
        );
        assert_eq!(refs.missing_slot_count(), 0);
        if i > 0 {
            assert!(slice.lists.iter().all(|list| !list.is_empty()));
            for &prior in refs.slots().flatten() {
                assert!(prior < frame.record);
                assert!(refs.dpb.before.iter().any(|entry| entry.frame == prior));
                assert_eq!(
                    s.reference_dependents(prior)
                        .iter()
                        .filter(|&&id| id == frame.record)
                        .count(),
                    1
                );
            }
        }
        let picture = &graph.pictures()[i];
        let action = graph.action(picture.producer).unwrap();
        assert_eq!(action.record, frame.record);
        assert_eq!(action.units, [slice.sub_unit_id]);
        let display = graph.first_display_for_picture(picture.id);
        assert_eq!(display.is_some(), (poc as usize) < count);
        if let Some(event) = display {
            assert_eq!(event.id.0 as i32, poc);
            assert_eq!(event.target, Ok(PictureId(i as u32)));
            assert_eq!(s.display_clock_record(event.id), Some(frame.record));
            assert_eq!(s.display_time(event.id), s.frame_time(frame.record));
            assert!(
                graph
                    .displays_for_action(event.trigger)
                    .any(|d| d.id == event.id)
            );
        }
    }
    let first = graph.displays().first().unwrap();
    assert_eq!(first.target, Ok(PictureId(3)));
    assert_ne!(first.trigger, graph.pictures()[3].producer);
    // The first B uses the IDR in both lists. Only one reverse edge is stored.
    let b = s.picture_references(frames[1].record).unwrap();
    let idr = Some(frames[0].record);
    assert_eq!(b.slices[0].lists, [vec![idr], vec![idr]]);
}

#[test]
fn raw_b_pictures_have_an_order_without_a_clock_or_an_assumed_eob() {
    for (bytes, count) in [(VVENC.to_vec(), 7), (with_eob(VVENC), 12)] {
        let s = raw(bytes);
        check_b_pictures(&s, count);
        for event in s.presentation().displays() {
            assert!(s.display_time(event.id).is_none());
        }
    }
}

fn transport_pictures(source: &[u8]) -> Vec<Vec<u8>> {
    // Transport an independently encoded AU per PES. The TS grammar requires
    // a leading AUD even though VVenC omitted it in the raw byte stream.
    let annex_b = VvcAnnexB::decode_exact(Bytes::from(with_eob(source))).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for input in annex_b.units() {
        pictures.extend(assembler.push(input.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    pictures
        .into_iter()
        .map(|au| {
            let mut bytes = Vec::new();
            append(&mut bytes, &au.make_aud().unwrap());
            for (nal, ()) in au.units() {
                append(&mut bytes, nal);
            }
            bytes
        })
        .collect()
}

fn vtm_fields(grouped: bool, second: u8) -> Bytes {
    // Existing VTM pictures, with field sequences permitted in each PTL.
    // For the grouped stream use a nested second field for both layers.
    const GROUPED: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-grouped.vvc");
    let (input, count) = if grouped {
        (GROUPED, 18)
    } else {
        (vvc_fixture::VTM, 10)
    };
    let mut bytes = Vec::new();
    for (i, (_, range)) in wire_codec::nalu::find_annexb_nalu_ranges(input)
        .take(count)
        .enumerate()
    {
        let mut nal = input[range].to_vec();
        match (grouped, i) {
            (false, 1) => {
                nal[6] &= 0x7f;
                nal[112] |= 0x80;
            }
            (true, 2) => {
                nal[10] &= 0x7f;
                nal[14] &= 0x7f;
            }
            (true, 3 | 8) => {
                nal[6] &= 0x7f;
                nal[111] |= 1;
            }
            (false, 5) | (true, 6) => {
                bytes.extend([0, 0, 0, 1, 0, 0xb9, 168, 1, 0xb9, 0x80]);
            }
            (false, 8) => {
                bytes.extend([0, 0, 0, 1, 0, 0xb9, 168, 1, second, 0x80]);
            }
            (true, 11) => {
                bytes.extend([0, 0, 0, 1, 1, 0xb9, 168, 1, 0xf9, 0x80]);
            }
            (true, 14) => {
                bytes.extend([0, 0, 0, 1, 0, 0xb9, 133, 4, 0x30, 168, 1, second, 0x80]);
            }
            _ => {}
        }
        bytes.extend([0, 0, 0, 1]);
        bytes.extend(nal);
    }
    bytes.extend([0, 0, 0, 1, 0, 0xb1]);
    bytes.into()
}

#[test]
fn dependent_rap_failure_identifies_the_carrier_and_recovers_on_a_new_cvs() {
    use analyzer_inputs::{FrameId, PacketId};
    use wire_codec::{ebsp::rbsp_vec_to_ebsp_bytes, nalu::find_annexb_nalu_ranges};

    // POC 2 uses POC 1, not just the IRAP. On the two-layer stream a
    // nested message in the lower PU also constrains the upper picture.
    const GROUPED: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-grouped.vvc");
    for (input, at, pictures) in [(vvc_fixture::VTM, 11, 3), (GROUPED, 19, 6)] {
        for message in [vec![145, 0], vec![206, 6, 0, 1, 0, 0, 0, 0]] {
            let mut bytes = Vec::new();
            for (i, (_, range)) in find_annexb_nalu_ranges(input).enumerate() {
                if i == at {
                    let mut rbsp = vec![133, 1 + message.len() as u8, 0x30];
                    rbsp.extend_from_slice(&message);
                    rbsp.push(0x80);
                    bytes.extend([0, 0, 0, 1, 0, 0xb9]);
                    bytes.extend(rbsp_vec_to_ebsp_bytes(rbsp));
                }
                bytes.extend([0, 0, 0, 1]);
                bytes.extend_from_slice(&input[range]);
            }
            bytes.extend_from_slice(input);
            let s = raw(bytes);
            let frames = assemblies(&s).unwrap().frames();
            let invalid = s
                .diagnostics
                .iter()
                .filter(|d| d.code == "VVC_ASSEMBLY_INVALID")
                .collect::<Vec<_>>();
            assert_eq!(invalid.len(), 1, "{invalid:?}");
            assert_eq!(invalid[0].frame_id, Some(FrameId(at as u32)));
            assert_eq!(invalid[0].packet_id, Some(PacketId(at as u32)));
            assert!(s.sub_units[at].label.contains("assembly:"));
            let failure = s.reference_error(frames[pictures - 1].record).unwrap();
            assert!(matches!(
                yams_diagnostics::find_source::<VvcCodecError>(failure),
                Some(VvcCodecError::InvalidPicture { .. })
            ));
            assert_eq!(frames.len(), 2 * pictures);
            assert!(
                frames
                    .range(pictures..)
                    .all(|f| s.reference_error(f.record).is_none())
            );
        }
    }
}

#[test]
fn field_pairing_reports_the_original_sei_even_if_another_layer_fails_at_bump() {
    use analyzer_inputs::{FrameId, PacketId};
    // Top first, bottom second. For an unpaired following field the
    // missing mate belongs to the previous SEI. In the last case the
    // base-layer SEI applies to both layers and only layer 1 fails.
    for (grouped, second, expected) in [
        (false, 0xe9, None),
        (false, 0xa9, Some(9)),
        (false, 0x92, Some(5)),
        (true, 0xe9, Some(16)),
    ] {
        let s = Inputs::from_bytes(
            "fields.vvc",
            vtm_fields(grouped, second),
            Some(Path::new("fields.vvc")),
        )
        .unwrap();
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), if grouped { 4 } else { 2 });
        let issues = s
            .diagnostics
            .iter()
            .filter(|e| e.code == "VVC_ASSEMBLY_INVALID")
            .collect::<Vec<_>>();
        let Some(nal) = expected else {
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(s.presentation().displays().len(), 2);
            continue;
        };
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].frame_id, Some(FrameId(nal)));
        assert_eq!(issues[0].packet_id, Some(PacketId(nal)));
        assert!(s.sub_units[nal as usize].label.contains("assembly:"));
        assert_eq!(
            s.sub_units
                .iter()
                .filter(|u| u.label.contains("assembly:"))
                .count(),
            1
        );
        let failure = s.reference_error(frames.last().unwrap().record).unwrap();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_vvc::VvcCodecError>(failure),
            Some(codec_vvc::VvcCodecError::InvalidPicture { .. })
        ));
    }
}

#[test]
fn field_error_can_precede_the_demuxed_frame_registration() {
    use analyzer_inputs::{DemuxedVideo, FrameId, VideoInput, ingest::IngestDraft};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use vvc_fixture::{BASE, transport};
    let bytes = vtm_fields(false, 0xa9);
    let at = wire_codec::nalu::find_annexb_nalu_ranges(&bytes)
        .nth(8)
        .unwrap()
        .0
        .start;
    // Place the SEI on a different TS packet from its PES header and AUD.
    let mut second = bytes[at..].to_vec();
    second.splice(7..7, [0; 188]);
    let ts = transport(
        mpegts_formats::stream_type::VVC,
        &[
            (&bytes[..at], Some(BASE), None),
            (&second, Some(BASE + 3_000), None),
        ],
    );
    let s = Inputs::from_bytes("fields.ts", ts.into(), Some(Path::new("fields.ts"))).unwrap();
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 2);
    let id = frames[1].record;
    let frame = s.frame(id).unwrap();
    assert_eq!(frame.packet_ids.len(), 2);
    let issue = s
        .diagnostics
        .iter()
        .find(|d| d.code == "VVC_ASSEMBLY_INVALID")
        .unwrap();
    assert_eq!(issue.frame_id, Some(id));
    assert_eq!(issue.packet_id, Some(frame.packet_ids[1]));
    let sei = frame.sub_units[vvc_source(&s, id).unwrap().pes.len() + 1];
    assert!(s.sub_units[sei.0 as usize].label.contains("assembly:"));

    let stream = VvcAnnexB::decode_exact(bytes).unwrap();
    let mut parser = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for n in stream.units() {
        units.extend(parser.push(n.nal.clone(), ()).unwrap());
    }
    units.extend(parser.finish().unwrap());
    let mut draft = IngestDraft::default();
    let mut reader = DemuxedVideo::default();
    let mut offset = 0;
    for (i, unit) in units.into_iter().enumerate() {
        let info = VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            FrameType::CodedFrames,
            MediaFrameTimestamp::new(0, 0),
        );
        let record = reader.index(
            &mut draft,
            FrameId(i as u32),
            VideoInput::Sample(
                &info,
                &VideoFrameUnit::Vvc {
                    unit: Box::new(unit),
                },
            ),
            |bytes| {
                let start = offset;
                offset += bytes.len();
                start..offset
            },
        );
        assert!(!record.damaged);
    }
    assert!(draft.sub_units[9].label.contains("assembly:"));
}

#[test]
fn ts_bumps_retain_the_original_pes_clock_and_nal_sources() {
    use vvc_fixture::{BASE, transport};
    let packets = transport_pictures(VVENC);
    // Use non-integral-millisecond PTS and a different DTS progression.
    let pts = |poc| BASE + 24_123 + 3_003 * poc;
    let parts: Vec<_> = packets
        .iter()
        .zip(POC)
        .enumerate()
        .map(|(i, (packet, poc))| {
            (
                packet.as_slice(),
                Some(pts(poc as u64)),
                Some(BASE + 3_000 * i as u64),
            )
        })
        .collect();
    let bytes = transport(mpegts_formats::stream_type::VVC, &parts);
    let s = Inputs::from_bytes("b.ts", bytes.into(), None).unwrap();
    check_b_pictures(&s, 12);
    for (i, frame) in assemblies(&s).unwrap().frames().iter().enumerate() {
        let record = s.frame(frame.record).unwrap();
        let source = vvc_source(&s, frame.record).unwrap();
        assert_eq!(source.pes[0].pts, Some(pts(POC[i] as u64)));
        assert_eq!(source.pes[0].dts, Some(BASE + 3_000 * i as u64));
        assert_eq!(
            s.sample_bytes(record, packets[i].len()).unwrap().as_ref(),
            packets[i]
        );
    }
    for event in s.presentation().displays() {
        assert_eq!(
            s.display_time(event.id).unwrap().ticks,
            pts(u64::from(event.id.0))
        );
    }
}

#[test]
fn cold_cra_starts_replay_without_seeking_into_skipped_pictures_or_claiming_an_idr() {
    use vvc_fixture::{BASE, transport};
    let source = &refresh::VVENC[refresh::CRA_START..];
    let packets = transport_pictures(source);
    let pocs = [
        31, 23, 19, 17, 16, 18, 21, 20, 22, 27, 25, 24, 26, 29, 28, 30, 35, 33, 32, 34, 36,
    ];
    let parts: Vec<_> = packets
        .iter()
        .zip(pocs)
        .enumerate()
        .map(|(i, (packet, poc))| {
            (
                packet.as_slice(),
                Some(BASE + 3_003 * poc),
                Some(BASE + 3_000 * i as u64),
            )
        })
        .collect();
    let ts = transport(mpegts_formats::stream_type::VVC, &parts);
    let ts = Inputs::from_bytes("cra.ts", ts.into(), None).unwrap();
    for s in [raw(with_eob(source)), ts] {
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), pocs.len());
        let graph = s.presentation();
        let first = frames[0].record;
        assert_eq!(graph.restart(first), Restart::Candidate);
        assert_eq!(graph.displays().len(), 6);
        for (i, f) in frames.iter().enumerate() {
            let row = s.frame(f.record).unwrap();
            let skipped = (1..=15).contains(&i);
            let r = s.picture_references(f.record).unwrap();
            assert_eq!(r.poc, pocs[i] as i64);
            assert_eq!(r.skipped_rasl(), skipped);
            assert_eq!(row.kind, FrameKind::VideoDelta);
            assert!(!row.is_error_propagated);
            assert_eq!(s.nearest_keyframe_before(f.record), None);
            assert_eq!(s.nearest_restart_before(f.record), Some(first));
            assert_eq!(f.reconstruction_supported, !skipped);
            assert_eq!(record_preview_compatible(&s, row), !skipped);
            let p = &graph.pictures()[i];
            assert_eq!(p.output == PictureOutput::Hidden, skipped);
            if skipped {
                assert!(graph.first_display_for_picture(p.id).is_none());
                assert!(s.reference_dependents(f.record).is_empty());
            } else {
                let display = graph.first_display_for_picture(p.id).unwrap();
                assert_eq!(u64::from(display.id.0), pocs[i] - 31);
                assert_eq!(s.display_clock_record(display.id), Some(f.record));
                assert_eq!(s.display_time(display.id), s.frame_time(f.record));
            }
        }
    }
    // With prior history the very same CRA keeps the earlier replay
    // anchor. Its leading pictures have real references and real output.
    let s = raw(with_eob(refresh::VVENC));
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(s.presentation().displays().len(), 37);
    assert_eq!(
        s.presentation().restart(frames[16].record),
        Restart::Dependent
    );
    for f in frames.range(16..32) {
        assert_eq!(s.nearest_restart_before(f.record), Some(frames[0].record));
        assert!(!s.picture_references(f.record).unwrap().skipped_rasl());
        assert!(record_preview_compatible(&s, s.frame(f.record).unwrap()));
    }
}

#[test]
fn cold_gdr_separates_a_replay_anchor_from_display_and_generated_references() {
    for count in [0, 1, 2] {
        let s = raw(refresh::intra_gdr(count));
        let graph = s.presentation();
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 3);
        assert_eq!(graph.restart(frames[0].record), Restart::Candidate);
        // H.266 V4 §8.1.1 step 4 suppresses the CLVSS GDR itself, even
        // when it is also the recovery point (ph_recovery_poc_cnt == 0).
        let first_displayed = count.max(1) as usize;
        assert_eq!(graph.displays().len(), 3 - first_displayed);
        for (i, f) in frames.iter().enumerate() {
            let row = s.frame(f.record).unwrap();
            assert_eq!(row.kind, FrameKind::VideoDelta);
            assert_eq!(s.nearest_restart_before(f.record), Some(frames[0].record));
            assert_eq!(record_preview_compatible(&s, row), i >= first_displayed);
            assert_eq!(
                graph.pictures()[i].output == PictureOutput::Hidden,
                i < first_displayed
            );
            assert!(!s.picture_references(f.record).unwrap().skipped_rasl());
        }
    }
    let s = raw(refresh::inter_gdr());
    let f = &assemblies(&s).unwrap().frames()[0];
    let r = s.picture_references(f.record).unwrap();
    assert_eq!(r.poc, 1);
    assert_eq!(r.missing_slot_count(), 0);
    let PictureDetails::ReferenceSet {
        decode_start, rps, ..
    } = &r.details
    else {
        panic!("missing GDR reference set")
    };
    assert_eq!(*decode_start, Some(f.record));
    assert!(rps.iter().any(|entry| entry.used
        && entry.target == ReferenceTarget::ShortTerm(0)
        && matches!(
            entry.source,
            analyzer_core::ReferenceSource::Generated { poc: 0 }
        )));
    assert_eq!(s.presentation().restart(f.record), Restart::Candidate);
    assert_eq!(s.nearest_restart_before(f.record), Some(f.record));
    assert!(!record_preview_compatible(&s, s.frame(f.record).unwrap()));
    assert!(s.presentation().displays().is_empty());
}

#[test]
fn cold_gdr_generated_slots_have_no_physical_frame_or_display() {
    use analyzer_core::ReferenceSource;

    let p = include_bytes!("../../../codec/vvc/tests/vtm-gdr-p.vvc");
    let b = include_bytes!("../../../codec/vvc/tests/vtm-gdr-b.vvc");
    for (bytes, lists) in [(p.as_slice(), 1), (b.as_slice(), 2)] {
        let s = raw(bytes.to_vec());
        let graph = s.presentation();
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 7);
        assert_eq!(graph.pictures().len(), 7);
        assert_eq!(graph.displays().len(), 3);
        let first = frames[0].record;
        assert_eq!(graph.restart(first), Restart::Candidate);
        for (i, f) in frames.iter().enumerate() {
            let row = s.frame(f.record).unwrap();
            assert_eq!(row.kind, FrameKind::VideoDelta);
            assert_eq!(s.nearest_keyframe_before(f.record), None);
            assert_eq!(s.nearest_restart_before(f.record), Some(first));
            let refs = s.picture_references(f.record).unwrap();
            assert_eq!(refs.poc, 5 + i as i64);
            assert_eq!(refs.slices.len(), 1);
            assert_eq!(refs.missing_slot_count(), 0);
            let slice = &refs.slices[0];
            for (list, slots) in slice.lists.iter().enumerate() {
                assert_eq!(slots.len(), if list < lists { 4 } else { 0 });
                for (j, slot) in slots.iter().enumerate() {
                    let expected = if j < i {
                        ReferenceSource::Coded(frames[i - 1 - j].record)
                    } else {
                        ReferenceSource::Generated {
                            poc: 4 + i as i32 - j as i32,
                        }
                    };
                    assert_eq!(slice.source(list, j), Some(expected));
                    assert_eq!(*slot, expected.frame_id());
                }
            }
            for entry in refs.dpb.before.iter() {
                assert!(frames.range(0..i).any(|prior| prior.record == entry.frame));
            }
            let p = &graph.pictures()[i];
            assert_eq!(p.output == PictureOutput::Hidden, i < 4);
            assert_eq!(record_preview_compatible(&s, row), i >= 4);
            let display = graph.first_display_for_picture(p.id);
            assert_eq!(display.is_some(), i >= 4);
            if let Some(event) = display {
                assert_eq!(s.display_clock_record(event.id), Some(f.record));
                assert_eq!(s.display_time(event.id), None);
            }
        }
    }
}

#[test]
fn a_structural_idr_over_the_decoder_limit_is_not_a_seek_candidate() {
    use vvc_fixture::{FIRST_END, VTM};
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

    // The PPS still codes 128x96. At level 6.3 the enlarged SPS maximum
    // width is legal under Annex A but exceeds the decoder's own budget.
    use codec_h26x::VvcLevelIdc;
    let annex = VvcAnnexB::decode_exact(&VTM[..FIRST_END]).unwrap();
    let sps = &annex.units()[1].nal;
    let mut reader = RbspBitReader::new(sps.payload().as_ref());
    let mut writer = MsbBitWriter::new();
    // FFmpeg trace_headers places sps_res_change_in_clvs_allowed_flag at bit 66.
    writer
        .write_bits(24, reader.read_bits(24).unwrap())
        .unwrap();
    assert_eq!(
        reader.read_bits(8).unwrap(),
        u64::from(u8::from(VvcLevelIdc::L3_1))
    );
    writer
        .write_bits(8, u64::from(u8::from(VvcLevelIdc::L6_3)))
        .unwrap();
    let prefix = 66 - 16 - 24 - 8;
    writer
        .write_bits(prefix, reader.read_bits(prefix).unwrap())
        .unwrap();
    assert!(!reader.read_bit().unwrap());
    writer.write_bit(true);
    assert_eq!(reader.read_ue().unwrap(), 128);
    writer.write_ue(17_408).unwrap();
    while reader.more_rbsp_data() {
        writer.write_bit(reader.read_bit().unwrap());
    }
    writer.write_rbsp_trailing_bits();
    let oversized = VvcNalUnit::try_new(sps.header(), writer.into_ebsp_bytes()).unwrap();
    let mut bytes = Vec::new();
    for (i, unit) in annex.units().iter().enumerate() {
        append(&mut bytes, if i == 1 { &oversized } else { &unit.nal });
    }
    bytes.extend_from_slice(&VTM[..FIRST_END]);
    let s = raw(bytes);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 2);
    let id = frames[0].record;
    assert_eq!(s.frame(id).unwrap().kind, FrameKind::VideoKey);
    assert_eq!(s.picture_references(id).unwrap().poc, 0);
    assert_eq!(s.presentation().restart(id), Restart::Unknown);
    assert_eq!(s.nearest_restart_before(id), None);
    assert!(!record_preview_compatible(&s, s.frame(id).unwrap()));
    let next = frames[1].record;
    assert_eq!(s.presentation().restart(next), Restart::Candidate);
    assert_eq!(s.nearest_restart_before(next), Some(next));
}

#[test]
fn an_unsupported_mixed_picture_breaks_replay_but_preserves_syntax_until_the_next_idr() {
    use VvcNaluType::{IdrNLp, TrailNut};
    use subpictures::{pair, sps};

    let mut bytes = Vec::new();
    append(&mut bytes, &sps(false));
    for picture in [
        pair(&[0x88, 0x01, 0x80], [IdrNLp; 2]),
        pair(&[0x10, 0x13], [IdrNLp, TrailNut]),
        pair(&[0x10, 0x23], [TrailNut; 2]),
    ] {
        for nal in &picture {
            append(&mut bytes, nal);
        }
    }
    bytes.extend_from_slice(&vvc_fixture::VTM[..vvc_fixture::FIRST_END]);
    let s = raw(bytes);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 4);
    assert_eq!(s.presentation().displays().len(), frames.len());
    for (i, f) in frames.iter().enumerate() {
        let picture = s.picture_references(f.record).unwrap();
        assert_eq!(picture.poc, [0, 1, 2, 0][i]);
        let anchor = matches!(i, 0 | 3).then_some(f.record);
        let lists = s.reference_lists(f.record).unwrap();
        assert_eq!(lists.replay_start(&s, f.record), anchor);
        assert_eq!(f.reconstruction_supported, anchor.is_some());
        assert_eq!(
            record_preview_compatible(&s, s.frame(f.record).unwrap()),
            anchor.is_some()
        );
    }
}

#[test]
fn a_missing_reference_preserves_syntax_and_breaks_dpb_links_until_the_next_idr() {
    use vvc_fixture::{FIRST_END, SECOND_END, VTM};
    let bytes = [
        &VTM[..FIRST_END],
        &VTM[SECOND_END..],          // POC 2 needs the absent POC 1.
        &VTM[FIRST_END..SECOND_END], // Cannot revive the old POC 0.
        VTM,
    ]
    .concat();
    let s = raw(bytes);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 6);
    assert_eq!(s.presentation().displays().len(), 4);
    for (i, low) in [(1, 2), (2, 1)] {
        let f = &frames[i];
        let FrameSyntax::Vvc {
            poc_lsb,
            poc,
            output,
            ..
        } = f.syntax
        else {
            panic!()
        };
        assert_eq!(poc_lsb, low);
        assert_eq!(poc, None);
        assert_eq!(output, PictureOutput::Unknown);
        assert!(s.picture_references(f.record).is_none());
        let error = s.reference_error(f.record).unwrap();
        assert!(yams_diagnostics::find_source::<VvcCodecError>(error).is_some());
    }
    assert!(s.reference_dependents(frames[0].record).is_empty());
    let restart = s.picture_references(frames[3].record).unwrap();
    assert!(restart.dpb.before.is_empty());
    assert!(restart.dpb.marking.is_random_access_reset());
    assert_eq!(s.reference_dependents(frames[3].record).len(), 2);
}

#[test]
fn ts_packet_splits_and_unrelated_loss_preserve_only_the_video_reference_chain() {
    use vvc_fixture::{crossing, recovered, unrelated_audio_gap, unrelated_pmt_gap};
    for bytes in [
        crossing(),
        recovered(),
        unrelated_audio_gap(),
        unrelated_pmt_gap(),
    ] {
        let s = Inputs::from_bytes("split.ts", bytes.into(), None).unwrap();
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 3);
        for (i, frame) in frames.iter().enumerate() {
            let refs = s.picture_references(frame.record).unwrap();
            assert_eq!(refs.poc, i as i64);
            assert!(
                refs.slots()
                    .copied()
                    .eq((0..i).rev().map(|j| Some(frames[j].record)))
            );
            let picture = &s.presentation().pictures()[i];
            let display = s
                .presentation()
                .first_display_for_picture(picture.id)
                .unwrap();
            assert_eq!(s.display_time(display.id), s.frame_time(frame.record));
        }
    }
}

#[test]
fn vvc_rpr_keeps_each_scaled_reference_on_its_real_slice_and_rejects_incompatible_tmvp() {
    use vvc_fixture::VTM;
    // Independent FFmpeg trace_headers vectors for PPS scaling offsets
    // [1,1,1,1] and [1,-1,0,0]. The latter translates a window without
    // changing the ratio. These edits exercise headers, not pixel decoding.
    for (pps, expected) in [
        (rpr::SCALED, [15_872, 15_701]),
        (rpr::SHIFTED, [16_384, 16_384]),
    ] {
        for tmvp in [false, true] {
            let mut tail = VTM[371..].to_vec();
            if !tmvp {
                tail[378 - 371] &= !0x10; // ph_temporal_mvp_enabled_flag of POC 1
            }
            let bytes = [&VTM[..128], pps, &VTM[144..371], &VTM[124..144], &tail].concat();
            let s = raw(bytes);
            let index = assemblies(&s).unwrap();
            assert_eq!(index.frames().len(), 3);
            let key = index.frames()[0].record;
            assert!(index.vvc_resampled_references(SubUnitId(2)).is_empty());
            for i in 1..=2 {
                let f = &index.frames()[i];
                let unit = SubUnitId(f.coded.start as u32);
                let scales = index.vvc_resampled_references(unit);
                if tmvp {
                    assert!(s.reference_error(f.record).is_some());
                    assert!(s.picture_references(f.record).is_none());
                    assert!(scales.is_empty());
                    continue;
                }
                let active = scales.iter().filter(|r| r.active).collect::<Vec<_>>();
                assert_eq!(active.len(), 1);
                let entry = active[0];
                assert_eq!((entry.list, entry.index), (0, i - 1));
                assert_eq!((entry.poc, entry.frame), (0, Some(key)));
                assert!(entry.scale.constraints_active);
                assert_eq!([entry.scale.x, entry.scale.y], expected);
                let refs = s.picture_references(f.record).unwrap();
                assert_eq!(refs.slices[0].sub_unit_id, unit);
                assert_eq!(refs.slices[0].lists[entry.list][entry.index], entry.frame);
            }
        }
    }
}

#[test]
fn translations_and_resampling_are_previewable_after_an_idr() {
    for pps in [rpr::SHIFTED, rpr::SCALED, rpr::REVERSE] {
        let s = raw(rpr::idr(pps));
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 2);
        let (first, last) = (&frames[0], &frames[1]);
        let refs = s.picture_references(last.record).unwrap();
        let binding = &index.vvc_resampled_references(refs.slices[0].sub_unit_id)[0];
        assert_eq!((binding.poc, binding.frame), (0, Some(first.record)));
        assert!(binding.active);
        assert!(last.reconstruction_supported);
        assert!(record_preview_compatible(&s, s.frame(last.record).unwrap()));
        assert_eq!(
            s.reference_lists(last.record)
                .unwrap()
                .replay_start(&s, last.record),
            Some(first.record)
        );
    }
}

#[test]
fn vtm_switches_picture_sizes_on_one_replay_path() {
    for (bytes, supported) in [
        (rpr::RESOLUTION_SWITCH, 3),
        (rpr::ROWS, 3),
        (rpr::WPP, 3),
        (rpr::SAO, 3),
    ] {
        check_switches(bytes, supported);
    }
}

fn check_switches(bytes: &[u8], supported: usize) {
    let s = raw(bytes.to_vec());
    let index = assemblies(&s).unwrap();
    let frames = index.frames();
    assert_eq!(frames.len(), 3);
    for (i, frame) in frames.iter().enumerate() {
        let refs = s.picture_references(frame.record).unwrap();
        assert_eq!(refs.poc, i as i64);
        let scaled = index.vvc_resampled_references(refs.slices[0].sub_unit_id);
        if i == 0 {
            assert!(scaled.is_empty());
        } else {
            // POC 2 also carries the scaled picture in its inactive L1.
            assert_eq!(scaled.len(), i);
            let ratio = if i == 1 { 32_768 } else { 8_192 };
            for (list, entry) in scaled.iter().enumerate() {
                assert_eq!(entry.active, list == 0);
                assert_eq!((entry.list, entry.index), (list, 0));
                assert_eq!(entry.poc, i as i32 - 1);
                assert_eq!(entry.frame, Some(frames[i - 1].record));
                assert_eq!([entry.scale.x, entry.scale.y], [ratio; 2]);
            }
        }
        assert_eq!(frame.reconstruction_supported, i < supported);
        assert_eq!(
            record_preview_compatible(&s, s.frame(frame.record).unwrap()),
            i < supported
        );
        assert_eq!(
            s.reference_lists(frame.record)
                .unwrap()
                .replay_start(&s, frame.record),
            (i < supported).then_some(frames[0].record)
        );
    }
}

#[test]
fn bidirectional_resampling_keeps_active_slots_and_their_replay_path() {
    for (bytes, lists) in [(rpr::BI, &[0, 1][..]), (rpr::LIST_ONE, &[1][..])] {
        let s = raw(bytes.to_vec());
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 3);
        let [idr, small, large] = [&frames[0], &frames[1], &frames[2]];
        for frame in [idr, small, large] {
            assert!(frame.reconstruction_supported);
            assert!(record_preview_compatible(
                &s,
                s.frame(frame.record).unwrap()
            ));
            assert_eq!(
                s.reference_lists(frame.record)
                    .unwrap()
                    .replay_start(&s, frame.record),
                Some(idr.record)
            );
        }
        let refs = s.picture_references(large.record).unwrap();
        let slice = &refs.slices[0];
        assert_eq!(slice.slice_type, SliceKind::B);
        let scaled = index.vvc_resampled_references(slice.sub_unit_id);
        assert_eq!(
            scaled
                .iter()
                .filter(|r| r.active)
                .map(|r| r.list)
                .collect::<Vec<_>>(),
            lists
        );
        for entry in scaled.iter().filter(|r| r.active) {
            assert_eq!(entry.frame, Some(small.record));
            assert_eq!(slice.lists[entry.list][entry.index], entry.frame);
            assert_eq!([entry.scale.x, entry.scale.y], [8192; 2]);
        }
        assert!(slice.lists[0].contains(&Some(idr.record)));
    }
}

#[test]
fn weighted_rpr_preserves_preview_and_windows_across_tiles() {
    for (bytes, kind) in [
        (rpr::WEIGHTED_P, SliceKind::P),
        (rpr::WEIGHTED_B, SliceKind::B),
        (rpr::WEIGHTED_TILES, SliceKind::P),
    ] {
        let s = raw(bytes.to_vec());
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 3);
        for (i, frame) in frames.iter().enumerate() {
            assert!(frame.reconstruction_supported);
            assert!(record_preview_compatible(
                &s,
                s.frame(frame.record).unwrap()
            ));
            assert_eq!(
                s.reference_lists(frame.record)
                    .unwrap()
                    .replay_start(&s, frame.record),
                Some(frames[0].record)
            );
            if i == 0 {
                continue;
            }
            let refs = s.picture_references(frame.record).unwrap();
            assert_eq!(refs.slices.len(), 1);
            let slice = &refs.slices[0];
            assert_eq!(slice.slice_type, kind);
            let scaled = index.vvc_resampled_references(slice.sub_unit_id);
            // 96x96 -> 94x90 -> 88x94 scaling windows in coded luma samples.
            let ratios = if i == 1 {
                &[[16_733, 17_476]][..]
            } else {
                &[[17_501, 15_687], [17_873, 16_733]][..]
            };
            let active = scaled.iter().filter(|r| r.active);
            assert_eq!(
                active.clone().count(),
                ratios.len() * if kind == SliceKind::B { 2 } else { 1 }
            );
            for entry in active {
                assert_eq!([entry.scale.x, entry.scale.y], ratios[entry.index]);
                assert_eq!(entry.frame, Some(frames[i - 1 - entry.index].record));
                assert_eq!(entry.frame, slice.lists[entry.list][entry.index]);
            }
        }
    }
}

#[test]
fn scaling_lists_preserve_both_aps_origins_across_resampled_pictures() {
    let s = raw(rpr::SCALING_LIST.to_vec());
    let index = assemblies(&s).unwrap();
    let frames = index.frames();
    assert_eq!(frames.len(), 3);
    for (i, frame) in frames.iter().enumerate() {
        assert!(frame.reconstruction_supported);
        assert!(record_preview_compatible(
            &s,
            s.frame(frame.record).unwrap()
        ));
        assert_eq!(
            s.reference_lists(frame.record)
                .unwrap()
                .replay_start(&s, frame.record),
            Some(frames[0].record)
        );
        let FrameSyntax::Vvc {
            parameters: Some(ids),
            ..
        } = &frame.syntax
        else {
            panic!("missing in-band parameter origins");
        };
        // Both APS identifiers are zero. A PPS replacement must preserve
        // the physical source of each distinct APS type.
        assert_eq!(ids.len(), 4);
        assert!(ids.contains(&SubUnitId(2)));
        assert!(ids.contains(&SubUnitId(3)));
        if i > 0 {
            let refs = s.picture_references(frame.record).unwrap();
            let scaled = index.vvc_resampled_references(refs.slices[0].sub_unit_id);
            assert_eq!(scaled.iter().filter(|r| r.active).count(), i);
        }
    }
}

#[test]
fn unsupported_alf_keeps_the_true_reference_and_no_preview_after_recovery() {
    let s = raw(rpr::alf());
    let index = assemblies(&s).unwrap();
    let frames = index.frames();
    assert_eq!(frames.len(), 5);
    assert_eq!(s.presentation().displays().len(), 1);
    let last = &frames[4];
    let refs = s.picture_references(last.record).unwrap();
    assert_eq!(refs.poc, 9);
    let scaled = index.vvc_resampled_references(refs.slices[0].sub_unit_id);
    assert!(
        scaled
            .iter()
            .any(|r| r.active && r.frame == Some(frames[3].record))
    );
    assert!(!last.reconstruction_supported);
    assert!(!record_preview_compatible(
        &s,
        s.frame(last.record).unwrap()
    ));
    assert_eq!(
        s.reference_lists(last.record)
            .unwrap()
            .replay_start(&s, last.record),
        None
    );
}

#[test]
fn cold_gdr_keeps_real_rpr_evidence_without_advertising_an_unavailable_replay() {
    for (pps, translation) in [
        (None, None),
        (Some(rpr::SHIFTED), Some([-2, 0])),
        (Some(rpr::VERTICAL), Some([0, -2])),
        (Some(rpr::BOTH), Some([-6, -4])),
        (Some(rpr::REVERSE), Some([2, 0])),
        (Some(rpr::REVERSE_BOTH), Some([2, 2])),
        (Some(rpr::SCALED), None),
    ] {
        let s = raw(rpr::gdr(pps));
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 7);
        assert_eq!(s.presentation().displays().len(), 3);
        for (i, frame) in frames.iter().enumerate() {
            let refs = s.picture_references(frame.record).unwrap();
            assert_eq!(refs.poc, (5 + i) as i64);
            let scaled = i == 6 && pps.is_some();
            let unit = refs.slices[0].sub_unit_id;
            let active = index
                .vvc_resampled_references(unit)
                .iter()
                .filter(|r| r.active);
            assert_eq!(active.clone().next().is_some(), scaled);
            for entry in active {
                assert!(entry.scale.constraints_active);
                let ratios = if translation.is_some() {
                    (16_384, 16_384)
                } else {
                    (16_913, 17_096)
                };
                assert_eq!((entry.scale.x, entry.scale.y), ratios);
                assert_eq!(entry.scale.translation, translation);
                assert_eq!(entry.frame, Some(frames[entry.poc as usize - 5].record));
            }
            assert_eq!(
                s.reference_lists(frame.record)
                    .unwrap()
                    .replay_start(&s, frame.record),
                Some(frames[0].record)
            );
            let visible = i >= 4;
            assert_eq!(frame.reconstruction_supported, visible);
            assert_eq!(
                record_preview_compatible(&s, s.frame(frame.record).unwrap()),
                visible
            );
        }
    }
    for (bytes, translated, supported) in [
        (rpr::following(None), 3, false),
        (rpr::mixed_without_prof(), 3, true),
        (rpr::following(Some(rpr::BOTH)), 4, true),
    ] {
        let s = raw(bytes);
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 8);
        assert_eq!(s.presentation().displays().len(), 4);
        assert!(frames[6].reconstruction_supported);
        let last = &frames[7];
        let refs = s.picture_references(last.record).unwrap();
        assert_eq!(refs.poc, 12);
        let scales = index.vvc_resampled_references(refs.slices[0].sub_unit_id);
        assert_eq!(scales.iter().filter(|r| r.active).count(), translated);
        assert_eq!(last.reconstruction_supported, supported);
        assert_eq!(
            s.reference_lists(last.record)
                .unwrap()
                .replay_start(&s, last.record),
            supported.then_some(frames[0].record)
        );
    }
}
