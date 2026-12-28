//! Matroska samples can change precision, sampling and colour on each
//! record. The raw vectors use libjpeg-turbo ISLOW in SOF component order.
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::{Inputs, codecs, indexed_video_color};
use analyzer_playback::{
    ChannelView, DecodeState, PlaneLayout, VideoDecoder,
    prediction::TracePoint,
    reconstruction::{Component, ResidualSource, Scan, TransformKind},
    regions::{EvidenceError, SampleRows},
};
use tokio_util::bytes::Bytes;
use yams_diagnostics::Diagnostic;

fn open(samples: &[&[u8]]) -> AnalysisSession {
    let mut file = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff\
        \x16\x54\xae\x6b\x95\xae\x93\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\
        \x86\x87V_MJPEG\x1f\x43\xb6\x75\xff\xe7\x80"
        .to_vec();
    for (i, raw) in samples.iter().enumerate() {
        let len = u32::try_from(raw.len() + 4).unwrap();
        assert!(len < 0x1f_ffff);
        file.push(0xa3);
        file.extend_from_slice(&(len | 0x20_0000).to_be_bytes()[1..]);
        file.push(0x81);
        file.extend((40 * i as i16).to_be_bytes());
        file.push(0x80);
        file.extend_from_slice(raw);
    }
    Inputs::from_bytes("intra.mkv", Bytes::from(file), None).unwrap()
}

macro_rules! vector {
    ($name:literal) => {
        (
            include_bytes!(concat!("../../../codec/jpeg/tests/data/", $name, ".jpg")).as_slice(),
            include_bytes!(concat!("../../../codec/jpeg/tests/data/", $name, ".raw")).as_slice(),
        )
    };
}

#[test]
fn visible_planes_match_the_raw_reference_across_non_monotonic_seeks() {
    use Component::{Cb, Cr, Y};
    let vectors = [
        (vector!("sequential_422"), (19, 11), 8, PlaneLayout::Yuv422),
        (
            vector!("progressive_420"),
            (19, 11),
            12,
            PlaneLayout::Yuv420,
        ),
        (vector!("split_444"), (19, 11), 8, PlaneLayout::Yuv444),
        (vector!("gray12"), (11, 7), 12, PlaneLayout::Monochrome),
        (vector!("rgb"), (11, 7), 8, PlaneLayout::Yuv444),
        // Independent libjpeg-turbo 3.2.1 ISLOW vectors. P6 23x17 with
        // Python Random(457+23+17+depth), one randrange(1<<depth) per channel.
        // cjpeg -quality 78 -optimize -progressive -restart 1B, sampling
        // 4x1,1x1,1x1 at 12 bits and 1x2,1x1,1x1 at 8 bits, respectively.
        (
            vector!("progressive_411"),
            (23, 17),
            12,
            PlaneLayout::Yuv411,
        ),
        (vector!("progressive_440"), (23, 17), 8, PlaneLayout::Yuv440),
    ];
    let s = open(&vectors.map(|((jpeg, _), ..)| jpeg));
    let mut cursor = analyzer_decode::playback().video();
    for i in [4, 1, 3, 5, 6, 0, 2, 1] {
        let ((jpeg, reference), size, depth, layout) = vectors[i];
        let id = FrameId(i as u32);
        assert!(cursor.supports_thumbnail(&s, id));
        let state = cursor.decode_frame(&s, id);
        let DecodeState::Ready(ref p) = state else {
            panic!("{state:?}")
        };
        assert_eq!((p.width(), p.height()), size);
        assert_eq!(p.pts_ms, i as i64 * 40);
        assert_eq!(p.layout(), layout);
        assert_eq!(p.source_bit_depth(), depth);
        assert_eq!(indexed_video_color(&s, id), Some(p.color.coded()));
        assert_eq!(p.color.coded().full_range, Some(true));
        let point = (size.0 - 1, size.1 - 1);
        let blocks = p.blocks.as_ref().unwrap();
        let edge = blocks.region_at(point.0, point.1).unwrap().rect;
        assert_eq!((edge.x + edge.width, edge.y + edge.height), size);
        assert!(blocks.region_at(size.0, point.1).is_none());
        let region = blocks.regions().unwrap();
        let replay = region.sample_replay().unwrap();
        assert_eq!(region.sample(point, Y), Err(EvidenceError::NotCaptured));
        let (samples, tail) = reference.as_chunks::<2>();
        assert!(tail.is_empty());
        let mut values = samples.iter().copied().map(u16::from_le_bytes);
        if layout == PlaneLayout::Yuv411 {
            assert_eq!(layout.dimensions(Cb, size), Some((6, 17)));
            assert_eq!(p.component_point(Cb, (3, 16)), Some((0, 16)));
            assert_eq!(p.component_point(Cb, (4, 16)), Some((1, 16)));
            assert_eq!(p.component_point(Cr, point), Some((5, 16)));
            for x in [3, 4, 20, 22] {
                let evidence = replay(&s, id, p, (x, 16), Cb, &mut || false).unwrap();
                let at = (x / 4) as usize;
                assert_eq!(evidence.selected, at);
                assert_eq!(evidence.block.rect.y, 16);
                assert_eq!(
                    evidence.block.pre_filter[at],
                    p.component_at(Cb, x, 16).unwrap()
                );
            }
        }
        let order: &[Component] = match i {
            3 => {
                assert!(p.component_at(Cb, 0, 0).is_none());
                assert!(replay(&s, id, p, point, Cb, &mut || false).is_err());
                &[Y]
            }
            4 => {
                assert_eq!(p.color.coded().matrix, Some(0));
                assert_eq!([Cr, Y, Cb].map(|c| p.component_name(c)), ["R", "G", "B"]);
                &[Cr, Y, Cb]
            }
            _ => &[Y, Cb, Cr],
        };
        for &component in order {
            let origin = region
                .origin(TracePoint {
                    visible: point,
                    component,
                })
                .unwrap();
            assert_eq!(origin.bits, 0..jpeg.len() as u64 * 8);
            assert_eq!(origin.resolve(&s).unwrap().frame_id, id);
            let (w, h) = layout.dimensions(component, size).unwrap();
            for y in 0..h {
                for x in 0..w {
                    let expected = values.next().unwrap();
                    assert_eq!(p.component_sample(component, (x, y)), Some(expected));
                }
            }
            let trace = replay(&s, id, p, point, component, &mut || false).unwrap();
            assert_eq!(trace.rows, SampleRows::Frame);
            let block = &trace.block;
            assert_eq!(
                block.pre_filter[trace.selected],
                p.component_at(component, point.0, point.1).unwrap()
            );
            assert_eq!(block.rect.x + trace.selected as u32 % 8, w - 1);
            assert_eq!(block.rect.y + trace.selected as u32 / 8, h - 1);
            for ((&prediction, &residual), &sample) in block
                .predictor
                .iter()
                .zip(&block.residual)
                .zip(&block.pre_filter)
            {
                assert_eq!(prediction, 1 << (depth - 1));
                assert_eq!(
                    (i32::from(prediction) + residual).clamp(0, (1 << depth) - 1),
                    i32::from(sample)
                );
            }
            let ResidualSource::Coded(ref tx) = block.source else {
                panic!()
            };
            assert_eq!(tx.kind, TransformKind::Named("JPEG IDCT"));
            assert_eq!(tx.scan, Scan::Zigzag);
            assert_eq!(&tx.scan_to_raster[..6], &[0, 1, 8, 16, 9, 2]);
            assert_eq!(tx.levels.len(), 64);
            assert_eq!(tx.dequantized.as_ref().unwrap().len(), 64);
            assert!(trace.fields.iter().any(|(k, _)| *k == "DQT image bytes"));
            let scans = trace.fields.iter().filter(|(k, _)| *k == "scan").count();
            assert_eq!(scans > 1, matches!(i, 1 | 5 | 6));
            if i == 4 {
                assert_eq!(
                    trace.fields[0].1,
                    p.component_name(component).as_bytes()[0].to_string()
                );
            }
        }
        assert!(values.next().is_none());
        assert!(replay(&s, id, p, point, Y, &mut || true).is_err());
        assert!(
            replay(
                &s,
                FrameId(((i + 1) % vectors.len()) as u32),
                p,
                point,
                Y,
                &mut || false
            )
            .is_err()
        );
        assert!(replay(&open(&[jpeg]), id, p, point, Y, &mut || false).is_err());
        assert!(replay(&s, id, p, size, Y, &mut || false).is_err());
        let thumb = cursor.decode_thumbnail(&s, id, || false);
        assert!(thumb.frame().unwrap().blocks.is_none());
        assert_eq!(
            thumb.frame().unwrap().to_rgba(ChannelView::Rgb),
            p.to_rgba(ChannelView::Rgb)
        );
    }
}

// Abbreviated JPEG images deliberately have no tables. Unsupported colour
// or sampling must be diagnosed before trying to decode their entropy.
fn abbreviated(transform: u8, factors: &[u8]) -> Vec<u8> {
    let mut raw = vector!("rgb").0[..18].to_vec();
    raw[17] = transform;
    let n = factors.len() as u8;
    raw.extend([0xff, 0xc0, 0, 8 + 3 * n, 8, 0, 1, 0, 1, n]);
    for (i, &factor) in factors.iter().enumerate() {
        raw.extend([i as u8 + 1, factor, 0]);
    }
    raw.extend([0xff, 0xda, 0, 6 + 2 * n, n]);
    for id in 1..=n {
        raw.extend([id, 0]);
    }
    raw.extend([0, 63, 0, 0, 0xff, 0xd9]);
    raw
}

#[test]
fn unsupported_and_damaged_records_keep_independent_diagnostics() {
    let rgb = vector!("rgb").0;
    let mut conflict = rgb.to_vec();
    conflict[17] = 1;
    let four = [0x11; 4];
    let s = open(&[
        &abbreviated(0, &four),
        &abbreviated(2, &four),
        &abbreviated(1, &[0x31, 0x11, 0x11]),
        &abbreviated(1, &[0x22, 0x11, 0x12]),
        &abbreviated(0, &[0x21, 0x11, 0x11]),
        &conflict,
        &abbreviated(1, &[0x11; 3]),
        &rgb[..rgb.len() - 1],
        rgb,
    ]);
    let playback = analyzer_decode::playback();
    let accepts = playback
        .video_provider(codecs::MJPEG_ID)
        .unwrap()
        .accepts_configuration
        .unwrap();
    let mut cursor = playback.video();
    for (i, expected) in [
        "jpeg.unsupported_color",
        "jpeg.unsupported_color",
        "jpeg.unsupported_sampling",
        "jpeg.unsupported_sampling",
        "jpeg.unsupported_sampling",
        "jpeg.ambiguous_color",
    ]
    .into_iter()
    .enumerate()
    {
        let id = FrameId(i as u32);
        assert!(!s.frames[i].is_corrupted);
        assert!(!accepts(&s, &s.frames[i]));
        assert!(!cursor.supports_thumbnail(&s, id));
        let DecodeState::Undecodable {
            missing_prereq: e, ..
        } = cursor.decode_frame(&s, id)
        else {
            panic!()
        };
        assert_eq!(e.frame_id(), id);
        assert_eq!(e.stage(), "jpeg.decode");
        assert_eq!(e.diagnostic().unwrap().code(), expected);
    }
    for i in [6, 7] {
        let id = FrameId(i as u32);
        assert!(accepts(&s, &s.frames[i]));
        assert_eq!(s.frames[i].is_corrupted, i == 7);
        let DecodeState::Undecodable {
            missing_prereq: e, ..
        } = cursor.decode_frame(&s, id)
        else {
            panic!()
        };
        assert_eq!(e.frame_id(), id);
        assert!(yams_diagnostics::find_source::<codec_jpeg::decode::DecodeError>(&e).is_some());
    }
    let id = FrameId(8);
    assert!(cursor.supports_thumbnail(&s, id));
    assert!(cursor.decode_thumbnail(&s, id, || true).frame().is_none());
    assert!(matches!(cursor.decode_frame(&s, id), DecodeState::Ready(_)));
}

/// Opening the first page and later targeting a byte in another progressive
/// scan must preserve the exact sample and its previously known markers.
#[test]
fn byte_focused_inspection_projects_jpeg_entropy_in_the_owning_record() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    use codec_jpeg::{JpegImage, SegmentData};
    use wire_codec::{BitHit, BitPos, InspectFocus, SyntaxValue, WireDecode};

    let data = vector!("progressive_411").0;
    let image = JpegImage::decode_exact(data).unwrap();
    let segments: Vec<_> = image
        .segments()
        .iter()
        .filter_map(|s| match &s.data {
            SegmentData::Scan { entropy, .. } | SegmentData::Restart(entropy) => {
                Some(entropy.range.clone())
            }
            _ => None,
        })
        .collect();
    assert!(segments.len() > 2);
    let last = segments.last().unwrap();
    let mut damaged = data.to_vec();
    damaged.insert(last.end, 0);
    let s = open(&[data, &damaged, data]);
    for i in [1, 0, 2] {
        let id = s.frames[i].sub_units[0];
        let unit = s.sub_unit(id).unwrap();
        let read = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
        let lineage = s.resolve_lineage(EntityAnchor::SubUnit(id));
        let initial = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
        let region = initial.region_for_unit(&s, id).unwrap();
        let initial_page = read(&s, unit, None, &mut || false).unwrap();
        let first = initial.with_unit_page(&s, region, initial_page).unwrap();
        assert_eq!(first.raw_bytes, initial.raw_bytes);
        assert!(first.unit_loaded(id) && !initial.unit_loaded(id));
        let selected = segments[0].start;
        let first_bit = BitPos::new(selected as u32, 0);
        let BitHit::Node(n) = first.tree.node_at_bit(first_bit) else {
            panic!()
        };
        assert_eq!(first.tree.get(n).unwrap().name(), "prefix");
        assert_eq!(first.unit_error(id).is_some(), i == 1);
        if i == 1 {
            continue;
        }
        let pos = BitPos::new(last.start as u32, 0);
        let BitHit::Node(folded) = first.tree.node_at_bit(pos) else {
            panic!()
        };
        assert!(matches!(
            first.tree.get(folded).unwrap().value,
            SyntaxValue::OmittedRange { .. }
        ));
        let page = read(&s, unit, Some(InspectFocus::Byte(last.start)), &mut || {
            false
        })
        .unwrap();
        let detail = first
            .with_unit_page(&s, first.region_for_unit(&s, id).unwrap(), page)
            .unwrap();
        let BitHit::Node(owner) = detail.tree.node_at_bit(pos) else {
            panic!()
        };
        assert!(detail.tree.node_path(owner).contains("data.mcu["));
        assert_eq!(detail.raw_bytes, initial.raw_bytes);
        assert!(detail.tree.find_by_path("segment[0].marker").is_some());
        assert!(detail.unit_error(id).is_none());
        let mut wrong = unit.clone();
        wrong.byte_range.end -= 1;
        assert!(read(&s, &wrong, None, &mut || false).is_err());
        assert!(
            read(&s, unit, Some(InspectFocus::Byte(data.len())), &mut || {
                false
            })
            .is_err()
        );
        assert!(read(&s, unit, None, &mut || true).is_err());
    }
}

#[test]
fn inspection_budget_is_not_a_jpeg_unit_error() {
    let mut data = vector!("rgb").0.to_vec();
    let end = data.len() - 2;
    data.splice(
        end..end,
        std::iter::repeat_n([0xff, 0xfe, 0, 2], 32768).flatten(),
    );
    let s = open(&[&data]);
    let id = s.frames[0].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let read = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let page = read(&s, unit, None, &mut || false).unwrap();
    assert_eq!(page.error_message, None);
    assert!(page.tree.output_budget_exhausted);
    assert_eq!(page.tree.diagnostics.len(), 1);
}
