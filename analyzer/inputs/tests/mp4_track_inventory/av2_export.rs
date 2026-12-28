//! A clip starts at a selected sample. Its physical parameter sources
//! must remain available when the result is opened on its own.

use super::*;
use analyzer_inputs::{ExportRange, FrameId, Inputs, export_sample_bytes};
use mp4_formats::boxes::{
    Av2SampleEntryKind::{self, Au02, Av02},
    ColourInformationBox, ColourType,
};

const IVF: &[u8] = include_bytes!("../svt-av2.ivf");
const FULL_709: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];

#[test]
fn annex_b_preview_can_stop_between_samples_and_be_retried() {
    use analyzer_inputs::{AnalyzerError, MovieInventory};
    let key = &IVF[46..286];
    let s = single_video_file(entry(Au02, false), &[key, key, key]);
    let mut tracks = s.mp4_av2_tracks();
    let id = tracks.next().unwrap().id;
    assert!(tracks.next().is_none());
    let request = ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: true,
    }
    .av2_annex_b(id);
    let mut remaining = 0;
    let plan = s
        .export_plan_with_cancel(request, || {
            remaining += 1;
            false
        })
        .unwrap();
    assert!(remaining >= 4);
    let result = s.export_plan_with_cancel(request, || {
        remaining -= 1;
        remaining == 0
    });
    assert!(matches!(result, Err(AnalyzerError::Cancelled)));
    assert_eq!(s.export_plan(request).unwrap(), plan);
    assert_eq!(
        export_sample_bytes(&s, request).unwrap().len(),
        plan.total_bytes
    );
}

fn entry(kind: Av2SampleEntryKind, nclx: bool) -> SampleEntry {
    let config = match kind {
        Av02 => [&[0, 0][..], &IVF[46..68]].concat(),
        Au02 => vec![0, 0],
    };
    let mut entry = av2_entry(kind, config);
    let SampleEntry::Av2 {
        visual, visual_ext, ..
    } = &mut entry
    else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(128, 96);
    visual_ext.colr = nclx.then_some(ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
            full_range_flag: true,
        },
    });
    entry
}

fn third_in_new_description(stbl: &mut SampleTableBox) {
    stbl.stsc.entries[0].samples_per_chunk = 1;
    stbl.stsc.entries.push(StscEntry {
        first_chunk: NonZeroU32::new(3).unwrap(),
        samples_per_chunk: 1,
        sample_description_index: NonZeroU32::new(2).unwrap(),
    });
    stbl.stco.offsets = vec![0, 218, 448];
}

#[test]
fn alignment_does_not_rewind_a_description_only_selection() {
    let s = video_file(
        entry(Av02, false),
        &[&IVF[68..286], &IVF[300..530], &IVF[46..286]],
        |stbl| {
            stbl.stsd.entries.push(entry(Au02, false));
            third_in_new_description(stbl);
        },
    );
    let track = s.tracks[0].id;
    assert!(s.frames.iter().map(|f| f.kind).eq([
        FrameKind::Config,
        FrameKind::VideoKey,
        FrameKind::VideoDelta,
        FrameKind::Config,
        FrameKind::Config,
        FrameKind::VideoKey,
    ]));
    for start_frame in [3, 4] {
        let config = ExportRange {
            start_frame,
            end_frame: 4,
            snap_to_gop_idr: true,
        };
        assert!(s.export_plan(config).is_err());
        assert!(s.export_plan(config.av2_annex_b(track)).is_err());
        let range = ExportRange {
            end_frame: 5,
            ..config
        };
        for request in [range.into(), range.av2_annex_b(track)] {
            assert_eq!(
                s.export_plan(request).unwrap().first_picture,
                Some(FrameId(5))
            );
        }
        assert_eq!(
            export_sample_bytes(&s, range.av2_annex_b(track)).unwrap(),
            &IVF[44..286]
        );
        let reopened =
            Inputs::from_bytes("clip.mp4", export_sample_bytes(&s, range).unwrap(), None).unwrap();
        assert_eq!(reopened.presentation().pictures().len(), 1);
    }
}

#[test]
fn closed_keys_retain_in_band_operating_point_sources_even_with_identical_nclx() {
    let key = &IVF[46..286];
    let first = [FULL_709, key].concat();
    for nclx in [false, true] {
        let s = single_video_file(entry(Au02, nclx), &[&first, key, key]);
        let keys: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(keys.len(), 3);
        let track = s.tracks[0].id;
        for other in &keys[1..] {
            let exact = ExportRange {
                start_frame: other.index,
                end_frame: other.index,
                snap_to_gop_idr: false,
            };
            for request in [exact.into(), exact.av2_annex_b(track)] {
                let reason = s.export_plan(request).unwrap_err().to_string();
                assert!(reason.contains(&format!("#{}", keys[0].index)), "{reason}");
                let aligned = analyzer_inputs::ExportRequest {
                    range: ExportRange {
                        snap_to_gop_idr: true,
                        ..exact
                    },
                    ..request
                };
                assert_eq!(
                    s.export_plan(aligned).unwrap().first_picture,
                    Some(keys[0].id)
                );
                let clip = export_sample_bytes(&s, aligned).unwrap();
                assert!(clip.windows(FULL_709.len()).any(|b| b == FULL_709));
            }
        }
    }
}

#[test]
fn annex_b_extracts_all_layers_without_requiring_a_single_transport_configuration() {
    use analyzer_inputs::MovieInventory;
    use mp4_formats::boxes::{Av2PixelInformationBox, SyncSampleBox};

    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    const CLOSED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
    for (kind, raw, spans, sync) in [
        (Au02, CLOSED, &[0, 89, 112, 203, 234, 260][..], &[1, 3][..]),
        (Au02, TIP, &[0, 86, 113, 130], &[1]),
        (Av02, TIP, &[0, 86, 113, 130], &[1]),
    ] {
        let mut entry = av2_entry(
            kind,
            match kind {
                Au02 => vec![7, 255],
                Av02 => [&[0, 2][..], &TIP[2..42]].concat(),
            },
        );
        let SampleEntry::Av2 {
            visual,
            visual_ext,
            pixi,
            ..
        } = &mut entry
        else {
            unreachable!()
        };
        if raw == CLOSED {
            *visual = VisualSampleEntryHeader::new(128, 96);
        }
        if kind == Av02 {
            *pixi = Some(
                Av2PixelInformationBox::decode_exact(Bytes::from_static(&[
                    0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80,
                ]))
                .unwrap(),
            );
            visual_ext.colr = Some(ColourInformationBox {
                colour_type: ColourType::Nclx {
                    colour_primaries: 2,
                    transfer_characteristics: 2,
                    matrix_coefficients: 2,
                    full_range_flag: false,
                },
            });
        }
        // Sample payloads omit TD. av02 also keeps the first SH out of band.
        let samples: Vec<_> = spans
            .windows(2)
            .map(|w| {
                let start = if w[0] == 0 && kind == Av02 {
                    42
                } else {
                    w[0] + 2
                };
                &raw[start..w[1]]
            })
            .collect();
        let s = video_file(entry, &samples, |stbl| {
            stbl.stss = Some(SyncSampleBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_numbers: sync
                    .iter()
                    .copied()
                    .map(|i| NonZeroU32::new(i).unwrap())
                    .collect(),
            })
        });
        let track = s.mp4_av2_tracks().next().unwrap().id;
        let full = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        let request = full.av2_annex_b(track);
        let plan = s.export_plan(request).unwrap();
        assert_eq!(plan.config_count, 1);
        assert_eq!(plan.total_bytes, raw.len());
        assert_eq!(export_sample_bytes(&s, request).unwrap(), raw);
        assert!(s.export_plan(full).is_err());
        let last = ExportRange {
            start_frame: full.end_frame,
            snap_to_gop_idr: false,
            ..full
        };
        assert!(s.export_plan(last.av2_annex_b(track)).is_err());
        let snapped = ExportRange {
            snap_to_gop_idr: true,
            ..last
        };
        let start = spans[*sync.last().unwrap() as usize - 1];
        assert_eq!(
            export_sample_bytes(&s, snapped.av2_annex_b(track)).unwrap(),
            &raw[start..]
        );
    }
}
