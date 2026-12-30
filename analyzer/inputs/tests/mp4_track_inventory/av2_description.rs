//! AV2-ISOBMFF §3.1 and ISO/IEC 14496-12 §12.1.3. Preserve inspectable
//! pictures when a file property has no transport representation.

use super::*;
use analyzer_inputs::{
    DiagnosticSeverity, ExportRange, Inputs, PacketId,
    ingest::elementary::{FrameSyntax, assemblies},
};
use mp4_formats::boxes::{
    Av2SampleEntryKind::{Au02, Av02},
    ColourInformationBox, ColourType,
};

const IVF: &[u8] = include_bytes!("../svt-av2.ivf");
const GRAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/gray.obu");

#[test]
fn file_only_colour_keeps_syntax_but_never_hides_oversized_output() {
    for (kind, record, start) in [
        (Au02, vec![0, 0], 46),
        (Av02, [&[0, 0][..], &IVF[46..68]].concat(), 68),
    ] {
        for colour_type in [
            ColourType::Nclc {
                colour_primaries: 1,
                transfer_characteristics: 1,
                matrix_coefficients: 1,
            },
            ColourType::RestrictedIcc(Bytes::from_static(b"icc")),
            ColourType::UnrestrictedIcc(Bytes::from_static(b"profile")),
        ] {
            for (width, height, invalid) in [(64, 64, true), (128, 95, true), (128, 96, false)] {
                let mut entry = av2_entry(kind, record.clone());
                let SampleEntry::Av2 {
                    visual, visual_ext, ..
                } = &mut entry
                else {
                    panic!()
                };
                *visual = VisualSampleEntryHeader::new(width, height);
                visual_ext.colr = Some(ColourInformationBox {
                    colour_type: colour_type.clone(),
                });
                let session =
                    single_video_file(entry, &[&IVF[start..286], &IVF[300..530], &IVF[532..551]]);
                let track = &session.tracks[0];
                assert!(session.track_capabilities(track.id).unwrap().discovered);
                let frames = assemblies(&session).unwrap().frames();
                assert_eq!(frames.len(), 3);
                assert_eq!(session.presentation().pictures().len(), 3);
                let issues: Vec<_> = session
                    .diagnostics
                    .iter()
                    .filter(|d| d.code == "MP4_AV2_DIMENSIONS")
                    .collect();
                assert_eq!(issues.len(), if invalid { 3 } else { 0 });
                for frame in frames {
                    let record = session.mp4_record(frame.record).unwrap();
                    let indexed = session.frame(frame.record).unwrap();
                    assert!(session.mp4_config(frame.record).is_none());
                    assert!(!indexed.sub_units.is_empty() && !indexed.is_corrupted);
                    assert!(matches!(frame.syntax, FrameSyntax::Av2 { .. }));
                    assert_eq!(frame.display_size, Some((128, 96)));
                    if invalid {
                        assert_eq!(record.status, Mp4DescriptionStatus::Invalid);
                        let diagnostic = issues
                            .iter()
                            .find(|d| d.frame_id == Some(frame.record))
                            .unwrap();
                        assert_eq!(diagnostic.severity, DiagnosticSeverity::Error);
                        assert_eq!(
                            session.mp4_box_type(diagnostic.packet_id.unwrap()),
                            Some(FourCC::MDAT.0)
                        );
                        assert!(diagnostic.detail.contains("actual_width=128"));
                        assert!(diagnostic.detail.contains("actual_height=96"));
                    } else {
                        assert_eq!(record.status, Mp4DescriptionStatus::Supported);
                    }
                }
                if invalid {
                    let range = ExportRange {
                        start_frame: frames[0].record.0 as usize,
                        end_frame: frames[2].record.0 as usize,
                        snap_to_gop_idr: false,
                    };
                    assert!(session.export_plan(range).is_err());
                    assert!(session.export_plan(range.av2_annex_b(track.id)).is_err());
                }
            }
        }
    }
}

fn brands(box_type: FourCC, major_brand: FourCC, compatible: FourCC) -> Bytes {
    encode_box(
        box_type,
        &FileTypeBox {
            major_brand,
            minor_version: 0,
            compatible_brands: vec![compatible],
        },
    )
    .unwrap()
}

// Put mdat before moov to exercise the file indexer's out-of-order
// initialization. Two descriptions must produce one file-level issue.
fn record(prefix: &[u8], entry: SampleEntry, sample: &[u8]) -> Bytes {
    let mdat = encode_raw_box(FourCC::MDAT, sample).unwrap();
    let offset = prefix.len() + mdat.len() - sample.len();
    let mut table = single_stbl(entry, vec![sample.len() as u32], 40, offset as u64);
    table.stsd.entries.push(table.stsd.entries[0].clone());
    let movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, 64, 64, 40),
            HandlerType::Video,
            "Video",
            *b"und",
            1000,
            40,
            table,
        )],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let moov = encode_box(FourCC::MOOV, &movie).unwrap();
    Bytes::from([prefix, &mdat, &moov].concat())
}

#[test]
fn both_flavours_require_av02_in_the_actual_file_type_box() {
    let major = brands(FourCC::FTYP, FourCC::AV02, FourCC::ISOM);
    let compatible = brands(FourCC::FTYP, FourCC::ISOM, FourCC::AV02);
    let wrong = brands(FourCC::FTYP, FourCC::ISOM, FourCC::AU02);
    let segment = brands(FourCC::STYP, FourCC::ISOM, FourCC::AV02);
    for (kind, config, start) in [
        (Au02, vec![0, 0], 2),
        (Av02, [&[0, 0][..], &GRAY[2..24]].concat(), 24),
    ] {
        for (prefix, missing) in [
            (major.clone(), false),
            (compatible.clone(), false),
            (Bytes::new(), false),
            (segment.clone(), false),
            (wrong.clone(), true),
            (Bytes::from([&wrong[..], &segment].concat()), true),
        ] {
            let file = record(&prefix, av2_entry(kind, config.clone()), &GRAY[start..]);
            let session = Inputs::from_bytes("brands.mp4", file, None).unwrap();
            let pictures = assemblies(&session).unwrap().frames();
            assert_eq!(pictures.len(), 1);
            assert_eq!(
                session.mp4_record(pictures[0].record).unwrap().status,
                Mp4DescriptionStatus::Supported
            );
            let issues: Vec<_> = session
                .diagnostics
                .iter()
                .filter(|d| d.code == "MP4_AV2_BRAND")
                .collect();
            assert_eq!(issues.len(), usize::from(missing));
            if missing {
                let issue = issues[0];
                assert_eq!(issue.severity, DiagnosticSeverity::Error);
                assert_eq!(issue.packet_id, Some(PacketId(0)));
                assert_eq!(issue.frame_id, None);
                assert!(issue.detail.contains("ftyp") && issue.detail.contains("av02"));
                assert_eq!(session.mp4_box_position(PacketId(0)).unwrap().init, None);
            }
        }
    }
}

fn av2_init() -> Bytes {
    use mp4_formats::header::BoxHeader;
    let initial = video_bytes(av2_entry(Au02, vec![0, 0]), &[], |_| {});
    let (header, _) = BoxHeader::decode_prefix(initial.clone()).unwrap();
    assert_eq!(header.box_type, FourCC::FTYP);
    initial.slice(header.total_size().unwrap() as usize..)
}

#[test]
fn a_later_ftyp_binds_to_the_following_initialization_and_only_reports_once() {
    let moov = av2_init();
    let right = brands(FourCC::FTYP, FourCC::ISOM, FourCC::AV02);
    let wrong = brands(FourCC::FTYP, FourCC::ISOM, FourCC::ISOM);
    // styp never establishes a file profile, even for a concatenated capture.
    let segment = brands(FourCC::STYP, FourCC::ISOM, FourCC::AV02);
    let file = [&right, &moov, &wrong, &segment, &moov, &moov, &right, &moov]
        .map(Bytes::as_ref)
        .concat();
    let session = Inputs::from_bytes("init.mp4", file.into(), None).unwrap();
    assert_eq!(session.tracks.len(), 4);
    let packets: Vec<_> = session
        .diagnostics
        .iter()
        .filter(|issue| issue.code == "MP4_AV2_BRAND")
        .map(|issue| issue.packet_id.unwrap())
        .collect();
    assert_eq!(packets, [PacketId(2)]);
}

#[test]
fn interleaved_capture_keeps_the_exact_ftyp_of_each_stream() {
    use analyzer_inputs::{
        SessionBuilder, SessionOrigin, formats,
        ingest::{
            IngestDraft,
            mp4::{Mp4BoxPosition, Mp4Stream, push_box},
        },
        source::ByteSourceBuilder,
    };
    let mut streams: [Mp4Stream; 2] = Default::default();
    let mut source = ByteSourceBuilder::default();
    let mut draft = IngestDraft::default();
    let right = brands(FourCC::FTYP, FourCC::ISOM, FourCC::AV02);
    let wrong = brands(FourCC::FTYP, FourCC::ISOM, FourCC::ISOM);
    let moov = av2_init();
    for (owner, kind, data) in [
        (0, FourCC::FTYP, &wrong),
        (1, FourCC::FTYP, &right),
        (1, FourCC::MOOV, &moov),
        (0, FourCC::MOOV, &moov),
    ] {
        let start = source.len();
        // The final brand itself straddles two input chunks.
        source.push(data.slice(..data.len() - 1));
        source.push(data.slice(data.len() - 1..));
        let packet = push_box(&mut draft, kind.0, start..source.len(), 0);
        let init = (kind == FourCC::MOOV).then_some(packet);
        let position = Mp4BoxPosition {
            stream: PacketId(owner as u32),
            init,
            epoch: None,
            offset: if init.is_some() {
                right.len() as u64
            } else {
                0
            },
        };
        streams[owner]
            .index_box(
                &mut draft,
                &source.snapshot("capture", Bytes::new()),
                packet,
                Some(position),
                &mut (),
            )
            .unwrap();
    }
    let session = SessionBuilder::new(formats::MP4, SessionOrigin::Recording)
        .finish(source.snapshot("capture", Bytes::new()), draft)
        .unwrap();
    let issues = session
        .diagnostics
        .iter()
        .filter(|issue| issue.code == "MP4_AV2_BRAND")
        .map(|issue| issue.packet_id.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(issues, [PacketId(0)]);
    assert_eq!(
        session.mp4_box_position(PacketId(3)).unwrap().stream,
        PacketId(0)
    );
}

#[test]
fn protected_av2_uses_the_original_format_without_promoting_the_track() {
    use mp4_formats::{
        boxes::cenc::{OriginalFormatBox, ProtectionSchemeInfoBox},
        header::RawBox,
    };
    let entry = SampleEntry::Encrypted {
        format: FourCC::ENCV,
        visual: Some(VisualSampleEntryHeader::new(64, 64)),
        audio: None,
        sinf: ProtectionSchemeInfoBox {
            frma: OriginalFormatBox {
                data_format: FourCC::AU02,
            },
            schm: None,
            schi: None,
            children: vec![],
        },
        children: vec![RawBox::new(FourCC::AU2C, Bytes::from_static(&[0, 0]))],
    };
    let wrong = brands(FourCC::FTYP, FourCC::ISOM, FourCC::ISOM);
    let file = record(&wrong, entry, &[0xff]);
    let session = Inputs::from_bytes("protected.mp4", file, None).unwrap();
    assert!(
        session
            .diagnostics
            .iter()
            .any(|issue| issue.code == "MP4_AV2_BRAND")
    );
    assert!(
        session
            .mp4_descriptions(session.tracks[0].id)
            .iter()
            .all(|desc| desc.status == Mp4DescriptionStatus::Encrypted)
    );
    assert!(
        session
            .frames
            .iter()
            .all(|frame| frame.kind == FrameKind::Unit)
    );
}

#[test]
fn damaged_sample_entry_does_not_hide_a_separate_file_brand_issue() {
    let mut entry = opaque_entry();
    let SampleEntry::Unknown { format, .. } = &mut entry else {
        unreachable!()
    };
    *format = FourCC::AV02;
    let wrong = brands(FourCC::FTYP, FourCC::ISOM, FourCC::ISOM);
    let file = record(&wrong, entry, &[0xff]);
    let session = Inputs::from_bytes("damaged-entry.mp4", file, None).unwrap();
    let descriptions = session.mp4_descriptions(session.tracks[0].id);
    assert_eq!(descriptions.len(), 2);
    assert!(
        descriptions
            .iter()
            .all(|desc| desc.status == Mp4DescriptionStatus::Invalid)
    );
    assert_eq!(
        session
            .diagnostics
            .iter()
            .filter(|issue| issue.code == "MP4_AV2_BRAND")
            .count(),
        1
    );
}

#[test]
fn absent_av2_or_unreadable_brands_do_not_imply_an_av02_mismatch() {
    let ordinary = record(
        &brands(FourCC::FTYP, FourCC::ISOM, FourCC::ISOM),
        avc_entry(),
        &len_prefixed_idr(),
    );
    let session = Inputs::from_bytes("avc.mp4", ordinary, None).unwrap();
    assert!(
        !session
            .diagnostics
            .iter()
            .any(|issue| issue.code == "MP4_AV2_BRAND")
    );
    for (payload, code) in [
        (vec![0; 9], "MP4_INVALID_FTYP"),
        (vec![0; 1024 * 1024 + 4], "MP4_FTYP_BUDGET"),
    ] {
        let prefix = encode_raw_box(FourCC::FTYP, &payload).unwrap();
        let file = record(&prefix, av2_entry(Au02, vec![0, 0]), &GRAY[2..]);
        let session = Inputs::from_bytes("invalid-ftyp.mp4", file, None).unwrap();
        assert_eq!(assemblies(&session).unwrap().frames().len(), 1);
        assert!(
            session
                .diagnostics
                .iter()
                .any(|issue| issue.code == code && issue.packet_id == Some(PacketId(0)))
        );
        assert!(
            !session
                .diagnostics
                .iter()
                .any(|issue| issue.code == "MP4_AV2_BRAND")
        );
    }
}
