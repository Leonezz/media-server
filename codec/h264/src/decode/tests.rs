use std::{collections::BTreeMap, env, fs, path::Path};

use tokio_util::bytes::Bytes;
use wire_codec::nalu::split_annexb_nalus;

use super::*;
use crate::{
    picture::{NalPlacement, PictureBoundary},
    slice::AvcParameterSets,
};

#[derive(Default)]
struct AccessUnit(Vec<(Bytes, AvcParameterSets)>);

impl AccessUnit {
    fn slices(&self) -> Vec<Slice<'_>> {
        self.0
            .iter()
            .map(|(nal, parameters)| Slice { nal, parameters })
            .collect()
    }
}

fn stream(data: Bytes) -> Vec<AccessUnit> {
    let mut units = Vec::new();
    let mut current = AccessUnit::default();
    let mut boundary = PictureBoundary::default();
    let mut sets = AvcParameterSets::default();
    for nal in split_annexb_nalus(data) {
        if boundary.observe(nal.clone()) != NalPlacement::SamePicture && !current.0.is_empty() {
            units.push(std::mem::take(&mut current));
        }
        match nal[0] & 31 {
            1 | 5 => current.0.push((nal, sets.clone())),
            7 | 8 => {
                sets.observe_bytes(nal);
            }
            _ => {}
        }
    }
    if !current.0.is_empty() {
        units.push(current);
    }
    units
}

// One 16×16 baseline frame. mb_type ue(25), alignment and raw I420.
// Insert a single escaped 00 00 01 into the luma samples.
fn pcm() -> Vec<u8> {
    let mut data = vec![
        0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xdd, 0xe8, 0x40, 0, 0, 3, 0, 0x40, 0, 0, 0x0c, 0x83,
        0xc4, 0x89, 0xe0, 0, 0, 1, 0x68, 0xce, 6, 0x4b, 0x20, 0, 0, 1, 0x65, 0x88, 0x84, 0xa0,
        0xd0,
    ];
    data.extend([0, 0, 3, 1]);
    data.extend([74; 253]);
    data.extend([96; 64]);
    data.extend([147; 64]);
    data.push(0x80);
    data
}

#[test]
fn pcm_observation_uses_physical_nal_positions() {
    let aus = stream(pcm().into());
    let slices = aus[0].slices();
    let plain = Decoder::default()
        .decode(0, &slices, Capture::default(), || false)
        .unwrap();
    let report = Decoder::default().inspect(
        0,
        &slices,
        0,
        Capture {
            blocks: true,
            point: Some((1, 2)),
        },
        || false,
    );
    let observed = report.parsed.unwrap();
    assert_eq!(plain.pixels, observed.pixels);
    assert_eq!(plain.ready, observed.ready);
    assert!(plain.blocks.is_none() && plain.sample.is_none());
    assert_eq!(observed.blocks.unwrap()[0].mode, Mode::Pcm);
    let sample = observed.sample.unwrap();
    assert_eq!(sample.unit.method, Method::Pcm);
    assert_eq!(&sample.planes[0].pre_filter[..4], &[0, 0, 1, 74]);
    assert_eq!(sample.planes[1].pre_filter, [96; 64]);
    assert_eq!(sample.planes[2].pre_filter, [147; 64]);
    assert!(
        sample
            .planes
            .iter()
            .all(|p| p.prediction.is_empty() && p.transform.is_none())
    );
    let pcm = report
        .tree
        .find_by_path("slice_data.macroblock[0].pcm_plane[0]")
        .unwrap();
    assert_eq!(pcm.span.byte_range(), 5..262);
    assert_eq!(pcm.span.effective_bits, 256 * 8);
    assert_eq!(report.tree.ebsp_escapes, [7]);
    assert!(matches!(
        report
            .tree
            .node_at_bit(wire_codec::BitPos { byte: 7, bit: 0 }),
        wire_codec::BitHit::EmulationPreventionByte { .. }
    ));
    let mb_type = report
        .tree
        .find_by_path("slice_data.macroblock[0].mb_type.code_num")
        .unwrap();
    assert_eq!(
        report.tree.node_at_bit(mb_type.span.start),
        wire_codec::BitHit::Node(mb_type.id)
    );
    assert_eq!(
        report.tree.root().unwrap().span.byte_range(),
        0..slices[0].nal.len()
    );
    assert_eq!(
        report
            .tree
            .find_by_path("nal_header.nal_unit_type")
            .unwrap()
            .span
            .start
            .to_wire_bits(),
        3
    );
}

fn compare(path: &Path) {
    let stream = stream(fs::read(path).unwrap().into());
    let expected = fs::read(path.with_extension("yuv")).unwrap();
    assert!(!stream.is_empty());
    let mut decoded = BTreeMap::new();
    let mut order = Vec::new();
    let mut decoder = Decoder::default();
    for (id, au) in stream.iter().enumerate() {
        let picture = decoder
            .decode(id as u32, &au.slices(), Capture::default(), || false)
            .unwrap_or_else(|e| panic!("{path:?} picture {id}: {e:?}"));
        decoded.insert(picture.id, picture.pixels);
        for id in picture.discarded {
            decoded.remove(&id);
        }
        order.extend(picture.ready);
    }
    order.extend(decoder.drain());
    assert!(decoder.drain().is_empty());
    let mut offset = 0;
    for id in order {
        for (component, plane) in decoded.remove(&id).unwrap().planes.iter().enumerate() {
            for (row, samples) in plane.visible_rows().enumerate() {
                let next = &expected[offset..offset + samples.len()];
                if let Some((x, (got, want))) = samples
                    .iter()
                    .zip(next)
                    .enumerate()
                    .find(|(_, (x, y))| x != y)
                {
                    panic!(
                        "{path:?} picture {id}, plane {component}, ({x},{row}) decoded {got}, expected {want}"
                    );
                }
                offset += samples.len();
            }
        }
    }
    assert_eq!(offset, expected.len(), "{path:?}");
    assert!(decoded.is_empty());
}

/// Point AVC_TEST_STREAMS at a directory of paired .264 and planar .yuv
/// files (ITU-T H.264.1 or independently decoded reference pictures).
#[test]
#[ignore = "external AVC conformance bitstreams"]
fn compare_all_visible_samples_in_display_order() {
    let folder = env::var_os("AVC_TEST_STREAMS").expect("set AVC_TEST_STREAMS");
    let mut count = 0;
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "264") {
            compare(&path);
            count += 1;
        }
    }
    assert!(count > 0);
}

// Two squares, encoded independently by libx264 (threads=1, ipratio=1,
// qp=32, keyint=1, deblock=1,1). Reference rows are independent FFmpeg
// output. The first square is Y/Cb/Cr 64/96/170, the second 72/104/162.
const TWO: [&[u8]; 2] = [
    &[
        0, 0, 0, 1, 103, 66, 192, 10, 220, 186, 16, 0, 0, 3, 0, 16, 0, 0, 3, 0, 32, 241, 34, 120,
        0, 0, 0, 1, 104, 206, 6, 75, 32, 0, 0, 1, 101, 136, 132, 210, 17, 138, 0, 2, 5, 177, 192,
        0, 220, 112, 0, 16, 4, 136, 197, 12, 115, 28, 28,
    ],
    &[
        0, 0, 0, 1, 103, 77, 64, 10, 220, 186, 16, 0, 0, 3, 0, 16, 0, 0, 3, 0, 32, 241, 34, 120, 0,
        0, 0, 1, 104, 238, 6, 75, 32, 0, 0, 1, 101, 136, 132, 210, 254, 94, 30, 4, 254, 52, 129,
        58, 26, 91, 35, 80, 111, 160, 225,
    ],
];

#[test]
fn both_entropy_modes_preserve_the_filter_inputs_and_output() {
    for (index, bytes) in TWO.into_iter().enumerate() {
        let units = stream(Bytes::from_static(bytes));
        let slices = units[0].slices();
        let capture = Capture {
            blocks: true,
            point: Some((16, 0)),
        };
        let plain = Decoder::default()
            .decode(2, &slices, capture, || false)
            .unwrap();
        let report = Decoder::default().inspect(2, &slices, 0, capture, || false);
        let frame = report.parsed.unwrap();
        assert_eq!(plain.pixels, frame.pixels);
        assert_eq!(plain.sample, frame.sample);
        assert_eq!(plain.blocks, frame.blocks);
        assert_eq!(frame.slices[0].cabac, index == 1);
        assert_eq!(frame.slices[0].macroblocks, 2);
        assert_eq!(
            report.tree.root().unwrap().span.byte_range(),
            0..slices[0].nal.len()
        );
        let mut y = [65; 32];
        y[13..19].copy_from_slice(&[66, 67, 68, 69, 70, 71]);
        y[19..].fill(72);
        assert!(frame.pixels.planes[0].visible_rows().all(|row| row == y));
        assert!(frame.pixels.planes[1].visible_rows().all(|row| row
            == [
                97, 97, 97, 97, 97, 97, 97, 99, 102, 104, 104, 104, 104, 104, 104, 104
            ]));
        assert!(frame.pixels.planes[2].visible_rows().all(|row| row
            == [
                171, 171, 171, 171, 171, 171, 171, 169, 164, 162, 162, 162, 162, 162, 162, 162
            ]));
        let selected = frame.sample.unwrap();
        assert_eq!(
            selected.planes[0].filter.before[..8],
            [65, 65, 65, 65, 72, 72, 72, 72]
        );
        assert_eq!(
            selected.planes[0].filter.after[..8],
            [65, 66, 67, 68, 69, 70, 71, 72]
        );
        assert!(selected.planes[0].inputs.iter().any(|g| matches!(
            g.source,
            Source::Deblock {
                strength: 4,
                vertical: true,
                before: 72,
                after: 69,
                ..
            }
        )));
    }
}

#[test]
fn failure_and_cancellation_do_not_install_a_partial_picture() {
    for bytes in TWO {
        let units = stream(Bytes::from_static(bytes));
        let slices = units[0].slices();
        for n in 1..slices[0].nal.len() {
            let short = [Slice {
                nal: &slices[0].nal[..n],
                ..slices[0]
            }];
            let mut a = Decoder::default();
            let mut b = Decoder::default();
            let plain = a
                .decode(0, &short, Capture::default(), || false)
                .unwrap_err();
            let traced = b
                .inspect(0, &short, 0, Capture::default(), || false)
                .parsed
                .unwrap_err();
            assert_eq!(
                std::mem::discriminant(&plain),
                std::mem::discriminant(&traced)
            );
            assert!(a.drain().is_empty() && b.drain().is_empty());
        }
        let mut decoder = Decoder::default();
        let mut polls = 0;
        let cancelled = decoder.decode(1, &slices, Capture::default(), || {
            polls += 1;
            polls >= 5
        });
        assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
        assert!(decoder.tracker.retained_references().next().is_none());
        assert!(
            decoder
                .decode(1, &slices, Capture::default(), || false)
                .is_ok()
        );
    }
}
