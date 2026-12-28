mod fields;
mod groups;
mod pairs;
mod planes;

use std::{collections::BTreeMap, env, fs, path::Path};

use bytes::Bytes;
use wire_codec::nalu::find_annexb_nalu_ranges;

use super::*;
use crate::{
    picture::{NalPlacement, PictureBoundary},
    slice::AvcParameterSets,
};

#[derive(Default)]
struct AccessUnit(Vec<(Bytes, AvcParameterSets)>);

impl AccessUnit {
    fn first_header(&self) -> SliceHeader {
        let (nal, parameters) = &self.0[0];
        parameters.parse_slice(nal).unwrap().0
    }

    fn slices(&self) -> Vec<Slice<'_>> {
        self.0
            .iter()
            .map(|(nal, parameters)| Slice { nal, parameters })
            .collect()
    }
}

// Annex B separates fields into access units. The decoder accepts one
// complete display picture, including both fields' parameter snapshots.
fn display_slices(units: &[AccessUnit]) -> impl Iterator<Item = Vec<Slice<'_>>> {
    let mut units = units.iter().peekable();
    std::iter::from_fn(move || {
        let first = units.next()?;
        let mut slices = first.slices();
        let header = first.first_header();
        if header.field_pic_flag == Some(true)
            && let Some(second) =
                units.next_if(|unit| header.complementary_field(&unit.first_header()))
        {
            slices.extend(second.slices());
        }
        Some(slices)
    })
}

fn stream(data: Bytes) -> Vec<AccessUnit> {
    let mut units = Vec::new();
    let mut current = AccessUnit::default();
    let mut boundary = PictureBoundary::default();
    let mut sets = AvcParameterSets::default();
    for (_, range) in find_annexb_nalu_ranges(&data) {
        let nal = data.slice(range);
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
fn conformance_inputs_preserve_nals_with_annex_b_padding() {
    // Byte stream inputs may pad every SPS, PPS and slice, including
    // the final NAL. Those bytes are never part of the parameter set RBSP.
    let original = Bytes::from(pcm());
    let mut padded = Vec::new();
    for (_, range) in find_annexb_nalu_ranges(&original) {
        padded.extend([0, 0, 0, 1]);
        padded.extend(&original[range]);
        padded.extend([0; 3]);
    }
    let expected = stream(original);
    let actual = stream(padded.into());
    assert_eq!(actual.len(), 1);
    let slices = actual[0].slices();
    assert_eq!(slices[0].nal, expected[0].slices()[0].nal);
    let frame = Decoder::default()
        .decode(0, &slices, Capture::default(), || false)
        .unwrap();
    assert_eq!(frame.slices[0].macroblocks, 1);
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
    assert!(plain.observations.is_empty());
    assert_eq!(
        observed.observations[0].blocks.as_ref().unwrap()[0].mode,
        Mode::Pcm
    );
    let sample = observed.observations[0].sample.as_ref().unwrap();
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
        .find_by_path("body.symbols.macroblock[0].pcm_plane[0]")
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
        .find_by_path("body.symbols.macroblock[0].mb_type.code_num")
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
            .find_by_path("header.bits.nal_unit_type")
            .unwrap()
            .span
            .start
            .to_wire_bits(),
        3
    );
}

// One 16×16 Baseline I_PCM IDR. The SPS allows frame_num gaps and the
// VUI limits both reordering and DPB capacity to three frames.
fn frame_num_gap(p: &[u8]) -> Vec<AccessUnit> {
    let mut bytes = vec![
        0, 0, 1, 103, 66, 192, 10, 217, 62, 128, 109, 14, 28, 66, 64, 0, 0, 1, 104, 206, 56, 128,
        0, 0, 1, 101, 184, 72, 104,
    ];
    bytes.extend([74; 256]);
    bytes.extend([96; 64]);
    bytes.extend([147; 64]);
    bytes.extend([128, 0, 0, 1]);
    bytes.extend(p);
    stream(bytes.into())
}

#[test]
fn inferred_frames_never_acquire_pixels_or_output_identities() {
    // A skipped P macroblock, frame_num 2. Subtracting 2 selects the IDR
    // past the inferred slot. FFmpeg also produces two identical I420 frames.
    let units = frame_num_gap(&[0x41, 0xe4, 0xd1, 0x15]);
    let mut decoder = Decoder::default();
    let first = decoder
        .decode(42, &units[0].slices(), Capture::default(), || false)
        .unwrap();
    let capture = Capture {
        blocks: true,
        point: Some((0, 0)),
    };
    let mut trace = decoder.clone();
    let slices = units[1].slices();
    let second = decoder.decode(7, &slices, capture, || false).unwrap();
    let report = trace.inspect(7, &slices, 0, capture, || false);
    let observed = report.parsed.unwrap();
    assert!(report.tree.diagnostics.is_empty());
    assert_eq!(second.picture.prediction_poc, 4);
    assert_eq!(second.picture.slices[0].lists[0].len(), 1);
    assert_eq!(second.picture.slices[0].lists[0][0].unwrap().id, 42);
    assert_eq!(second.pixels, first.pixels);
    assert_eq!(second.pixels, observed.pixels);
    assert_eq!(
        second.observations[0].sample,
        observed.observations[0].sample
    );
    assert_eq!(
        second.observations[0].blocks.as_ref().unwrap()[0].mode,
        Mode::Skip
    );
    for (plane, expected) in second.pixels.planes.iter().zip([74, 96, 147]) {
        assert!(plane.visible_rows().flatten().all(|&v| v == expected));
    }
    assert_eq!(
        first
            .ready
            .into_iter()
            .chain(second.ready)
            .chain(decoder.drain())
            .collect::<Vec<_>>(),
        [42, 7]
    );

    // No modification would read the inferred L0[0]. Explicitly selecting
    // that slot (subtract 1) is itself forbidden by §8.2.5.2.
    for (suffix, explicit) in [
        (&[0x41, 0xe4, 0x2a][..], false),
        (&[0x41, 0xe4, 0xe4, 0x54], true),
    ] {
        let units = frame_num_gap(suffix);
        decoder
            .decode(42, &units[0].slices(), Capture::default(), || false)
            .unwrap();
        let error = decoder
            .decode(7, &units[1].slices(), capture, || false)
            .unwrap_err();
        if explicit {
            assert!(matches!(error, DecodeError::Header(_)));
        } else {
            assert!(
                matches!(error, DecodeError::Macroblock { address: 0, source, .. } if matches!(*source, DecodeError::MissingReference { list: 0, index: 0 }))
            );
        }
        assert!(decoder.tracker.retained_references().next().is_none());
        assert!(decoder.drain().is_empty());
    }
}

#[test]
fn gap_storage_bumps_pending_output_before_the_current_picture_marks_references() {
    // Non-reference P (frame_num 1), then reference P (frame_num 3).
    // Two inferred short-term frames force output of 0 and 1. The current
    // picture then forgets both inferred entries with MMCO 1.
    let units = frame_num_gap(&[1, 226, 84, 0, 0, 1, 65, 230, 217, 42, 150, 160]);
    let mut decoder = Decoder::default();
    let mut decode = |id: usize| {
        decoder
            .decode(id as u32, &units[id].slices(), Capture::default(), || false)
            .unwrap()
    };
    assert!(decode(0).ready.is_empty());
    assert!(decode(1).ready.is_empty());
    let third = decode(2);
    assert_eq!(third.picture.poc, 6);
    assert_eq!(third.ready, [0, 1]);
    assert_eq!(decoder.tracker.reference_count(), 2);
    assert_eq!(decoder.drain(), [2]);
}

fn compare(path: &Path) {
    let stream = stream(fs::read(path).unwrap().into());
    let expected = fs::read(path.with_extension("yuv")).unwrap();
    assert!(!stream.is_empty());
    let mut decoded = BTreeMap::new();
    let mut order = Vec::new();
    let mut decoder = Decoder::default();
    for (id, slices) in display_slices(&stream).enumerate() {
        let picture = decoder
            .decode(id as u32, &slices, Capture::default(), || false)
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
        let pixels = decoded.remove(&id).unwrap();
        let bytes = if pixels.geometry.bit_depth > 8 { 2 } else { 1 };
        for (component, plane) in pixels.planes.iter().enumerate() {
            for (row, samples) in plane.visible_rows().enumerate() {
                let next = &expected[offset..offset + samples.len() * bytes];
                let reference = next.chunks_exact(bytes).map(|b| match b {
                    [lo, hi] => u16::from_le_bytes([*lo, *hi]),
                    _ => u16::from(b[0]),
                });
                if let Some((x, (got, want))) = samples
                    .iter()
                    .copied()
                    .zip(reference)
                    .enumerate()
                    .find(|(_, (x, y))| x != y)
                {
                    panic!(
                        "{path:?} picture {id}, plane {component}, ({x},{row}) decoded {got}, expected {want}"
                    );
                }
                offset += next.len();
            }
        }
    }
    assert_eq!(offset, expected.len(), "{path:?}");
    assert!(decoded.is_empty());
}

/// Point AVC_TEST_STREAMS at a directory of paired .264 and planar .yuv
/// files (ITU-T H.264.1 or independently decoded reference pictures).
/// Samples above 8 bits use little-endian 16-bit storage.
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

// Six cropped testsrc2 pictures at 50×34, libx264 with threads=1,
// keyint=6, B-adapt off and two B pictures. QP 3 (CABAC and monochrome),
// 38 (CAVLC), or 0 (lossless). FNV-1a over each visible plane of FFmpeg's
// native little-endian output in display order. Monochrome has no Cb/Cr.
#[test]
fn high10_reconstruction_matches_independent_display_order_samples() {
    for (bytes, cabac, qp, expected) in [
        (
            include_bytes!("../../tests/fixtures/high10-cabac.264").as_slice(),
            true,
            -12,
            [0x79c71701832222c2, 0x2a3325f885b0f6bb, 0x5ba7db4347599f47],
        ),
        (
            include_bytes!("../../tests/fixtures/high10-cavlc.264").as_slice(),
            false,
            23,
            [0x6a46d96094de04ed, 0x9ed8ee49bae76c32, 0x5d47159814e4eb76],
        ),
        (
            include_bytes!("../../tests/fixtures/high10-lossless.264").as_slice(),
            true,
            -12,
            [0xbf6d321f71f878e4, 0x59a3bde97e9695b0, 0x0a9ebdc0df50467f],
        ),
        (
            include_bytes!("../../tests/fixtures/high10-mono.264").as_slice(),
            true,
            -12,
            [0x4af45e95d489ba76, INIT, INIT],
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 6);
        let mut decoder = Decoder::default();
        let mut pictures = BTreeMap::new();
        let mut order = Vec::new();
        for (id, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            let point = Capture {
                blocks: true,
                point: Some((0, 0)),
            };
            let frame = decoder.decode(id as u32, &slices, point, || false).unwrap();
            let p = &frame.pixels;
            assert_eq!(p.geometry.bit_depth, 10);
            assert_eq!(p.planes.len(), if expected[1] == INIT { 1 } else { 3 });
            assert_eq!((p.geometry.crop.width, p.geometry.crop.height), (50, 34));
            assert_eq!(frame.slices[0].cabac, cabac);
            if id == 0 {
                assert_eq!(frame.slices[0].initial_qp, qp);
                let mb = &frame.observations[0].blocks.as_ref().unwrap()[0];
                assert_eq!(mb.qp[0], qp);
                let mut traced = Decoder::default();
                let report = traced.inspect(0, &slices, 0, point, || false);
                let observed = report.parsed.unwrap();
                assert_eq!(observed.pixels, frame.pixels);
                assert_eq!(
                    observed.observations[0].sample,
                    frame.observations[0].sample
                );
                let field = report
                    .tree
                    .find_by_path("body.symbols.macroblock[0].qp_y")
                    .unwrap();
                assert_eq!(field.value, wire_codec::SyntaxValue::Int(qp.into()));
                assert_eq!(field.span.effective_bits, 0);
                let y = &observed.observations[0].sample.as_ref().unwrap().planes[0];
                assert_eq!(y.prediction[0], 512);
                assert_eq!(y.transform.as_ref().unwrap().qp, (qp + 12) as u8);
            }
            order.extend(frame.ready);
            pictures.insert(frame.id, frame.pixels);
        }
        order.extend(decoder.drain());
        assert_eq!(order.len(), 6);
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

const INIT: u64 = 0xcbf29ce484222325;

fn visible_hashes(
    order: Vec<u32>,
    mut pictures: BTreeMap<u32, std::sync::Arc<Pixels>>,
) -> [u64; 3] {
    let mut hashes = [INIT; 3];
    for id in order {
        let pixels = pictures.remove(&id).unwrap();
        let depth = pixels.geometry.bit_depth;
        for (hash, plane) in hashes.iter_mut().zip(&pixels.planes) {
            for &value in plane.visible_rows().flatten() {
                assert!(value < (1 << depth));
                for &b in &value.to_le_bytes()[..if depth == 8 { 1 } else { 2 }] {
                    *hash = (*hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    assert!(pictures.is_empty());
    hashes
}

// libx264 testsrc2 at 50×35, 7 fps, keyint 18. CABAC at QP 26 (8-bit),
// 3 (10-bit) and 0 (10-bit lossless with I_PCM), and CAVLC at QP 36.
// Independent FFmpeg rawvideo goldens include the last chroma row.
#[test]
fn high422_prediction_residuals_and_filters_match_full_height_chroma() {
    for (bytes, depth, cabac, pcm, expected) in [
        (
            include_bytes!("../../tests/fixtures/422-cabac.264").as_slice(),
            8,
            true,
            false,
            [0x4c78144f641f893d, 0x10df135c50d9375f, 0xfe0c7156f50d5e19],
        ),
        (
            include_bytes!("../../tests/fixtures/422-cavlc.264").as_slice(),
            10,
            false,
            false,
            [0x56dc978d94d4c2e3, 0xb991b05408c092bb, 0x8f0c17d81954bf5f],
        ),
        (
            include_bytes!("../../tests/fixtures/422-ten.264").as_slice(),
            10,
            true,
            false,
            [0xe2afbd07b0cb6541, 0x2f9bf9a087661ff4, 0x4bde60963e40897b],
        ),
        (
            include_bytes!("../../tests/fixtures/422-lossless.264").as_slice(),
            10,
            true,
            true,
            [0xc8086aeccb5bffe3, 0x77da9e94253d55b7, 0xd78b020c6a7fb968],
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 6);
        let mut decoder = Decoder::default();
        let mut pictures = BTreeMap::new();
        let mut order = Vec::new();
        for (id, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            let point = Capture {
                blocks: true,
                point: Some((9, 13)),
            };
            let frame = decoder.decode(id as u32, &slices, point, || false).unwrap();
            assert_eq!(frame.pixels.geometry.bit_depth, depth);
            for plane in &frame.pixels.planes[1..] {
                assert_eq!((plane.crop.width, plane.crop.height), (25, 35));
            }
            if id == 0 {
                assert_eq!(frame.slices[0].cabac, cabac);
                let report = Decoder::default().inspect(0, &slices, 0, point, || false);
                let observed = report.parsed.unwrap();
                assert_eq!(observed.pixels, frame.pixels);
                assert_eq!(
                    observed.observations[0].sample,
                    frame.observations[0].sample
                );
                let sample = observed.observations[0].sample.as_ref().unwrap();
                let cb = &sample.planes[1];
                assert_eq!(cb.point, (4, 13));
                if pcm {
                    assert!(frame.slices[0].nonzero_cabac_alignment);
                    assert_eq!(sample.unit.method, Method::Pcm);
                    assert_eq!((cb.rect.width, cb.rect.height), (8, 16));
                    let node = report
                        .tree
                        .find_by_path("body.symbols.macroblock[0].pcm_plane[1]")
                        .unwrap();
                    assert_eq!(node.span.effective_bits, 1280);
                } else {
                    let dc = cb.dc.as_ref().unwrap();
                    assert_eq!((dc.columns, dc.selected), (2, 7));
                    assert_eq!(dc.scan_to_raster, [0, 2, 1, 4, 6, 3, 5, 7]);
                    assert_eq!(
                        dc.scaled[7],
                        cb.transform.as_ref().unwrap().dequantized.as_ref().unwrap()[0]
                    );
                    assert!(
                        report
                            .tree
                            .find_by_path("body.symbols.macroblock[0].residual.residual_block[26]")
                            .is_some()
                    );
                }
            }
            pictures.insert(frame.id, frame.pixels);
            order.extend(frame.ready);
        }
        order.extend(decoder.drain());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

// libx264 testsrc2, 51×35 at 7 fps. Plane order and golden samples
// were taken from FFmpeg's native-depth raw output in display order.
#[test]
fn high444_separate_residuals_follow_the_common_prediction_grid() {
    for (bytes, depth, expected) in [
        (
            include_bytes!("../../tests/fixtures/444-cabac.264").as_slice(),
            8,
            [0x380c82c5df4a9ff9, 0x14a525a73ade28ca, 0xb695c4766b4df5f7],
        ),
        (
            include_bytes!("../../tests/fixtures/444-cavlc.264").as_slice(),
            10,
            [0xf839874a60a70a61, 0xe05b2b82bd8c934, 0x9763a27fc34e2dfe],
        ),
        (
            include_bytes!("../../tests/fixtures/444-ten.264").as_slice(),
            10,
            [0x94fa3c066b06952e, 0xaf0dab6473856e93, 0xc46ed0937193fbc3],
        ),
        (
            include_bytes!("../../tests/fixtures/444-lossless.264").as_slice(),
            10,
            [0x778f8f4186ad7244, 0x6f2540b22850af18, 0x4eb549339d2c8eb0],
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 6);
        let mut decoder = Decoder::default();
        let mut pictures = BTreeMap::new();
        let mut order = Vec::new();
        for (id, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            let capture = Capture {
                blocks: true,
                point: Some((50, 34)),
            };
            let frame = decoder
                .decode(id as u32, &slices, capture, || false)
                .unwrap();
            assert_eq!(frame.pixels.geometry.bit_depth, depth);
            let point = frame.observations[0].sample.as_ref().unwrap();
            assert_eq!(point.planes.len(), 3);
            for (plane, sample) in frame.pixels.planes.iter().zip(&point.planes) {
                assert_eq!((plane.crop.width, plane.crop.height), (51, 35));
                assert_eq!(sample.point, (50, 34));
            }
            if id == 0 {
                let report = Decoder::default().inspect(0, &slices, 0, capture, || false);
                let observed = report.parsed.unwrap();
                assert_eq!(observed.pixels, frame.pixels);
                assert_eq!(
                    observed.observations[0].sample,
                    frame.observations[0].sample
                );
                assert!(
                    report
                        .tree
                        .find_by_path("body.symbols.macroblock[0].residual.residual_block[35]")
                        .is_some()
                );
            }
            pictures.insert(frame.id, frame.pixels);
            order.extend(frame.ready);
        }
        order.extend(decoder.drain());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

#[test]
fn pcm_alignment_exception_is_limited_to_the_last_spare_cabac_bit() {
    let mut malformed = pcm();
    let byte = malformed
        .windows(5)
        .position(|v| v == [0x65, 0x88, 0x84, 0xa0, 0xd0])
        .unwrap()
        + 4;
    malformed[byte] |= 1;
    let units = stream(malformed.into());
    let slices = units[0].slices();
    let err = Decoder::default()
        .decode(0, &slices, Capture::default(), || false)
        .unwrap_err();
    assert!(
        matches!(err, DecodeError::Macroblock{ source,.. } if matches!(*source,DecodeError::Invalid("pcm_alignment_zero_bit")))
    );
    let mut cabac = include_bytes!("../../tests/fixtures/422-lossless.264").to_vec();
    let byte = cabac
        .windows(6)
        .position(|v| v == [0x65, 0x88, 0x84, 0xaf, 0xfe, 0xfd])
        .unwrap()
        + 5;
    cabac[byte] |= 2;
    let units = stream(cabac.into());
    let slices = units[0].slices();
    let err = Decoder::default()
        .decode(0, &slices, Capture::default(), || false)
        .unwrap_err();
    assert!(
        matches!(err, DecodeError::Macroblock{ source,.. } if matches!(*source,DecodeError::Invalid("pcm_alignment_zero_bit")))
    );
}

#[test]
fn pcm_reads_the_signalled_depth_and_exposes_unaligned_sample_positions() {
    // Independent CAVLC I_PCM IDR. Each group contains eight samples.
    for (depth, sps, group, expected) in [
        (
            9,
            [0xa4, 0x8b],
            &[0x88, 0xd2, 0x7f, 0x38, 0x78, 0x8d, 0x27, 0xf3, 0x87][..],
            [273, 329, 505, 391],
        ),
        (
            10,
            [0xa6, 0xcb],
            &[0x84, 0x64, 0x9f, 0xe5, 0x87, 0x84, 0x64, 0x9f, 0xe5, 0x87][..],
            [529, 585, 1017, 391],
        ),
    ] {
        let mut data = vec![0, 0, 1, 0x67, 0x6e, 0, 0x0a];
        data.extend(sps);
        data.extend([
            0xbc, 0x80, 0, 0, 1, 0x68, 0xce, 6, 0x4b, 0x20, 0, 0, 1, 0x65, 0x88, 0x84, 0xa0, 0xd0,
        ]);
        data.extend(group.repeat(48));
        data.push(0x80);
        let units = stream(data.into());
        let slices = units[0].slices();
        let report = Decoder::default().inspect(0, &slices, 0, Capture::default(), || false);
        let frame = report.parsed.unwrap();
        assert_eq!(frame.pixels.geometry.bit_depth, depth);
        for plane in &frame.pixels.planes {
            let (groups, tail) = plane.samples.as_chunks::<4>();
            assert!(tail.is_empty() && groups.iter().all(|v| *v == expected));
        }
        check_nal_coverage(&report.tree, slices[0].nal);
        let samples = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "pcm_sample")
            .collect::<Vec<_>>();
        assert_eq!(samples.len(), 384);
        assert_eq!(samples[1].span.start.to_wire_bits(), 40 + u64::from(depth));
        assert_eq!(samples[1].span.effective_bits, u32::from(depth));
        assert_eq!(
            samples[1].value,
            wire_codec::SyntaxValue::UInt(expected[1].into())
        );
    }
}

#[test]
fn high10_qp_wrap_and_transform_bounds_use_the_active_depth() {
    let p = Precision { extra_bits: 2 };
    assert_eq!(p.update_qp(-12, -1), 51);
    assert_eq!(p.update_qp(51, 1), -12);
    assert_eq!(p.update_qp(-12, -32), 20);
    assert_eq!(p.check_level(-131072).unwrap(), -131072);
    assert_eq!(p.check_level(131071).unwrap(), 131071);
    assert!(p.check_level(131072).is_err());
    assert!(p.check_level(-131073).is_err());
    assert!(Precision::default().check_level(32768).is_err());
}

#[test]
fn reference_samples_share_the_existing_420_storage_ceiling() {
    use crate::sps::chroma_format_idc::ChromaFormatIdc;
    let units = stream(Bytes::from_static(include_bytes!(
        "../../tests/fixtures/422-ten.264"
    )));
    let slice = units[0].slices()[0];
    let (_, source) = slice.parameters.parse_slice(slice.nal).unwrap();
    let mut sps = source.clone();
    sps.level_idc = 62;
    sps.pic_width_in_mbs_minus1 = 511;
    sps.pic_height_in_map_units_minus1 = 271;
    sps.frame_cropping = None;
    sps.max_num_ref_frames = 3;
    assert!(Geometry::from_sps(&sps).is_ok());
    sps.max_num_ref_frames = 4;
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("reference sample storage"))
    ));
    sps.profile_idc_related.as_mut().unwrap().chroma_format_idc = ChromaFormatIdc::Chroma420;
    sps.max_num_ref_frames = 5;
    assert!(Geometry::from_sps(&sps).is_ok());
    sps.max_num_ref_frames = u64::MAX;
    assert!(Geometry::from_sps(&sps).is_err());
    sps.max_num_ref_frames = 2;
    let profile = sps.profile_idc_related.as_mut().unwrap();
    profile.chroma_format_idc = ChromaFormatIdc::Chroma444;
    profile.separate_colour_plane_flag = Some(false);
    assert!(Geometry::from_sps(&sps).is_ok());
    sps.max_num_ref_frames = 3;
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("reference sample storage"))
    ));
    sps.profile_idc_related
        .as_mut()
        .unwrap()
        .separate_colour_plane_flag = Some(true);
    assert!(sps.supports_reconstruction());
    assert!(matches!(
        Geometry::from_sps(&sps),
        Err(DecodeError::Limit("reference sample storage"))
    ));
    sps.max_num_ref_frames = 2;
    sps.profile_idc_related
        .as_mut()
        .unwrap()
        .bit_depth_chroma_minus8 = 0;
    assert_eq!(Geometry::from_sps(&sps).unwrap().bit_depth, 10);
}

// JM 19.0, four 32×32 pictures with moving ramps and hard edges.
// Independent FNV-1a hashes cover the encoder's reconstructed little-endian
// planes, including odd bit depths and a mono SPS with bit_depth_chroma_minus8=0.
#[test]
fn reference_encoder_high_depth_pictures_match_after_reordering() {
    for (bytes, depth, planes, expected) in [
        (
            include_bytes!("../../tests/fixtures/jm-mono10.264").as_slice(),
            10,
            1,
            [0xa10d9880fb827c0c, INIT, INIT],
        ),
        (
            include_bytes!("../../tests/fixtures/jm-420-11.264").as_slice(),
            11,
            3,
            [0x66e95d79f1f8208a, 0x5149d413d41ea1cd, 0x926a39c5531f0f5f],
        ),
        (
            include_bytes!("../../tests/fixtures/jm-422-12.264").as_slice(),
            12,
            3,
            [0xea556b609a89335, 0x69d2676937e22cc9, 0xb5fe55f4c461c875],
        ),
        (
            include_bytes!("../../tests/fixtures/jm-444-13.264").as_slice(),
            13,
            3,
            [0xae27fc22ddc0828f, 0xe66541c594744787, 0x667d84b36d03dc24],
        ),
        (
            include_bytes!("../../tests/fixtures/jm-444-14.264").as_slice(),
            14,
            3,
            [0x41afa7dd1e5be95e, 0x5faed9b2c792fde6, 0x74397f4c3d80a5b5],
        ),
    ] {
        let units = stream(Bytes::from_static(bytes));
        assert_eq!(units.len(), 4);
        let mut decoder = Decoder::default();
        let mut pictures = BTreeMap::new();
        let mut order = Vec::new();
        for (id, unit) in units.iter().enumerate() {
            let slices = unit.slices();
            let (_, sps) = slices[0].parameters.parse_slice(slices[0].nal).unwrap();
            if planes == 1 {
                assert_eq!(sps.get_bit_depth_chroma_minus8(), Some(0));
            }
            assert!(sps.supports_reconstruction());
            let capture = Capture {
                blocks: true,
                point: Some((0, 0)),
            };
            let frame = decoder
                .decode(id as u32, &slices, capture, || false)
                .unwrap();
            assert_eq!(
                (frame.pixels.geometry.bit_depth, frame.pixels.planes.len()),
                (depth, planes)
            );
            if id == 0 {
                let result = Decoder::default()
                    .inspect(0, &slices, 0, capture, || false)
                    .parsed
                    .unwrap();
                assert_eq!(result.pixels, frame.pixels);
                assert_eq!(result.observations[0].sample, frame.observations[0].sample);
            }
            pictures.insert(frame.id, frame.pixels);
            order.extend(frame.ready);
        }
        order.extend(decoder.drain());
        assert_eq!(visible_hashes(order, pictures), expected);
    }
}

#[test]
fn qp_updates_wrap_for_every_legal_delta_and_depth() {
    for extra_bits in 0..=6 {
        let precision = Precision { extra_bits };
        let offset = i16::from(precision.qp_offset());
        let range = 52 + offset;
        for qp in -offset..=51 {
            for delta in -(range / 2)..range / 2 {
                let expected = (qp + delta + range + offset) % range - offset;
                assert_eq!(
                    i16::from(precision.update_qp(qp as i8, delta as i8)),
                    expected
                );
            }
        }
    }
}

#[test]
fn unsupported_sample_formats_stay_out_of_both_eligibility_and_reconstruction() {
    let units = stream(Bytes::from_static(include_bytes!(
        "../../tests/fixtures/high10-cabac.264"
    )));
    let slice = units[0].slices()[0];
    let (_, source) = slice.parameters.parse_slice(slice.nal).unwrap();
    assert!(source.supports_reconstruction());
    for (luma, chroma) in [(2, 0), (0, 2), (6, 4), (7, 7)] {
        let mut sps = source.clone();
        let fields = sps.profile_idc_related.as_mut().unwrap();
        fields.bit_depth_luma_minus8 = luma;
        fields.bit_depth_chroma_minus8 = chroma;
        assert!(!sps.supports_reconstruction());
        assert!(matches!(
            Geometry::from_sps(&sps),
            Err(DecodeError::Unsupported("sample bit depth"))
        ));
    }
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
        assert_eq!(plain.observations[0].sample, frame.observations[0].sample);
        assert_eq!(plain.observations[0].blocks, frame.observations[0].blocks);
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
        let selected = frame.observations[0].sample.as_ref().unwrap();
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
fn excessive_slice_counts_stop_before_header_or_picture_allocations() {
    let parameters = AvcParameterSets::default();
    let slices = vec![
        Slice {
            nal: &[],
            parameters: &parameters
        };
        MAX_SLICES + 1
    ];
    let mut decoder = Decoder::default();
    assert!(matches!(
        decoder.decode(0, &slices, Capture::default(), || false),
        Err(DecodeError::Limit("slice count"))
    ));
    assert!(matches!(
        decoder
            .inspect(0, &slices, 0, Capture::default(), || false)
            .parsed,
        Err(DecodeError::Limit("slice count"))
    ));
    assert!(decoder.drain().is_empty());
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
            let report = b.inspect(0, &short, 0, Capture::default(), || false);
            let traced = report.parsed.unwrap_err();
            if n == slices[0].nal.len() / 2 {
                let tree = report.tree;
                let diagnostic = tree.diagnostics.first().unwrap();
                let node = tree.get(diagnostic.node_id).unwrap();
                assert_eq!(node.status, wire_codec::NodeStatus::Truncated, "{traced:?}");
                assert_eq!(node.span, diagnostic.span);
                assert!(node.span.end.to_wire_bits() <= n as u64 * 8);
                assert!(tree.find_by_path("header.bits.nal_unit_type").is_some());
                assert!(tree.find_by_path("body.symbols.macroblock[0]").is_some());
            }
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

// Fourteen pixels of right crop and two rows of bottom crop, two slices
// per frame. libx264: 34x30, qp=24, bframes=1, b-adapt=0, b-pyramid=none,
// ref=1, direct=spatial, weightp=0, weightb=0, no-deblock=1.
const CROPPED: &[u8] = &[
    0, 0, 0, 1, 103, 77, 64, 10, 246, 107, 196, 84, 32, 0, 0, 3, 0, 32, 0, 0, 6, 65, 226, 68, 167,
    0, 0, 0, 1, 104, 238, 11, 44, 128, 0, 0, 1, 101, 136, 132, 3, 175, 254, 109, 11, 204, 178, 58,
    169, 146, 208, 146, 150, 163, 46, 74, 232, 159, 0, 0, 1, 101, 32, 136, 64, 58, 254, 109, 11,
    204, 178, 58, 169, 146, 208, 146, 150, 163, 46, 74, 232, 159, 0, 0, 0, 1, 65, 154, 40, 53, 252,
    174, 83, 224, 122, 254, 105, 205, 9, 44, 41, 79, 25, 125, 201, 220, 0, 0, 1, 65, 33, 162, 131,
    95, 252, 174, 83, 224, 122, 254, 105, 205, 9, 44, 41, 79, 25, 125, 201, 220, 0, 0, 0, 1, 1,
    158, 69, 18, 47, 180, 129, 0, 0, 1, 1, 33, 228, 81, 34, 180, 129,
];

#[test]
fn coded_and_display_order_are_independent_across_multislice_b_and_drain() {
    let units = stream(Bytes::from_static(CROPPED));
    assert_eq!(units.len(), 3);
    let mut plain = Decoder::default();
    let mut traced = Decoder::default();
    let mut output = Vec::new();
    for (i, au) in units.iter().enumerate() {
        let slices = au.slices();
        assert_eq!(slices.len(), 2);
        let id = [43, 23, 81][i];
        let image = plain
            .decode(id, &slices, Capture::default(), || false)
            .unwrap();
        let report = traced.inspect(
            id,
            &slices,
            1,
            Capture {
                blocks: true,
                point: Some((33, 29)),
            },
            || false,
        );
        let observed = report.parsed.unwrap();
        assert_eq!(image.pixels, observed.pixels);
        assert_eq!(image.ready, observed.ready);
        assert_eq!(image.id, id);
        assert_eq!(image.picture.poc, [0, 4, 2][i]);
        assert_eq!(image.slices[1].first_mb, 3);
        let map = observed.observations[0].blocks.as_ref().unwrap();
        for (address, block) in map.iter().enumerate() {
            assert_eq!(block.slice_index, address as u32 / 3);
        }
        assert_eq!(
            image.pixels.geometry.crop,
            Rect {
                x: 0,
                y: 0,
                width: 34,
                height: 30
            }
        );
        for (c, plane) in image.pixels.planes.iter().enumerate() {
            let value = [[16, 176, 96][i], 92, 168][c];
            assert_eq!(plane.visible_rows().count(), if c == 0 { 30 } else { 15 });
            for row in plane.visible_rows() {
                assert_eq!(row.len(), if c == 0 { 34 } else { 17 });
                assert!(row.iter().all(|&v| v == value));
            }
        }
        let field = report
            .tree
            .find_by_path("slice_header.first_mb_in_slice")
            .unwrap();
        assert_eq!(field.value, wire_codec::SyntaxValue::UInt(3));
        assert!(
            report
                .tree
                .find_by_path("body.symbols.macroblock[5]")
                .is_some()
        );
        if i == 2 {
            let probe = observed.observations[0].sample.as_ref().unwrap();
            assert_eq!(map[5].mode, Mode::Skip);
            assert!(
                probe
                    .unit
                    .motion
                    .iter()
                    .all(|m| m.is_some_and(|v| v.difference.is_none() && !v.index_coded))
            );
            for inputs in &probe.planes {
                assert_eq!(
                    inputs
                        .inputs
                        .iter()
                        .filter_map(|g| match g.source {
                            Source::Inter { picture, .. } => Some(picture),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    [43, 23]
                );
            }
        }
        output.extend(image.ready);
    }
    assert_eq!(output, [43, 81]);
    assert_eq!(plain.drain(), [23]);
    assert_eq!(traced.drain(), [23]);
    assert!(plain.drain().is_empty());
}

#[test]
fn incomplete_and_overlapping_slices_clear_prior_references() {
    let units = stream(Bytes::from_static(CROPPED));
    for duplicate in [false, true] {
        let mut decoder = Decoder::default();
        decoder
            .decode(0, &units[0].slices(), Capture::default(), || false)
            .unwrap();
        let mut slices = units[1].slices();
        if duplicate {
            slices[1] = slices[0];
        } else {
            slices.truncate(1);
        }
        let error = decoder
            .decode(1, &slices, Capture::default(), || false)
            .unwrap_err();
        assert!(matches!(
            error,
            DecodeError::Invalid("missing macroblocks" | "overlapping slices")
        ));
        assert!(decoder.tracker.retained_references().next().is_none());
        assert!(matches!(
            decoder.decode(2, &units[2].slices(), Capture::default(), || false),
            Err(DecodeError::Header(_))
        ));
        assert!(decoder.drain().is_empty());
    }
}

fn check_nal_coverage(tree: &wire_codec::SyntaxTree, bytes: &[u8]) {
    use wire_codec::{BitCoding, BitHit};
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert!(tree.omitted_ranges().is_empty());
    let root = tree.root().unwrap();
    assert_eq!(root.span.byte_range(), 0..bytes.len());
    let mut next = 0;
    for n in &tree.nodes {
        if let Some(parent) = n.parent {
            let span = tree.get(parent).unwrap().span;
            assert!(
                n.span.start.to_wire_bits() >= span.start.to_wire_bits(),
                "{}",
                n.name()
            );
            assert!(
                n.span.end.to_wire_bits() <= span.end.to_wire_bits(),
                "{}",
                n.name()
            );
        }
        if n.coding == BitCoding::Computed {
            assert_eq!(n.span.effective_bits, 0);
        }
        if n.span.effective_bits == 0
            || matches!(
                n.coding,
                BitCoding::Group | BitCoding::Computed | BitCoding::Blob
            )
            || tree.nodes.iter().any(|child| child.parent == Some(n.id))
        {
            continue;
        }
        assert_eq!(
            tree.node_at_bit(n.span.start),
            BitHit::Node(n.id),
            "{}",
            tree.node_path(n.id)
        );
        next += n.span.effective_bits as usize;
    }
    assert_eq!(next + 8 * tree.ebsp_escapes.len(), bytes.len() * 8);
    for byte in 0..bytes.len() as u32 {
        for bit in 0..8 {
            match tree.node_at_bit(wire_codec::BitPos::new(byte, bit)) {
                BitHit::Node(id) => {
                    let leaf = tree.get(id).unwrap();
                    assert!(
                        !matches!(
                            leaf.coding,
                            BitCoding::Group | BitCoding::Blob | BitCoding::Computed
                        ),
                        "unattributed bit {byte}:{bit} at {}",
                        tree.node_path(id)
                    );
                }
                BitHit::EmulationPreventionByte { .. } => assert_eq!(bytes[byte as usize], 3),
                BitHit::None => panic!("missing bit {byte}:{bit}"),
            }
        }
    }
}

#[test]
fn selected_macroblock_links_match_physical_ranges_in_both_entropy_modes() {
    use wire_codec::{BitCoding, InspectFocus, InspectOptions};
    for data in [TWO[0].to_vec(), TWO[1].to_vec(), pcm()] {
        let units = stream(data.into());
        let slices = units[0].slices();
        let nal = slices[0].nal;
        let plain = Decoder::default()
            .decode(11, &slices, Capture::default(), || false)
            .unwrap();
        for address in 0..plain.slices[0].macroblocks {
            let capture = Capture {
                blocks: true,
                point: Some((16 * address, 0)),
            };
            let request = || Decoder::default().inspect(11, &slices, 0, capture, || false);
            let report = request();
            let decoded = report.parsed.unwrap();
            assert_eq!(decoded.pixels, plain.pixels);
            check_nal_coverage(&report.tree, nal);
            let element = report
                .tree
                .find_by_path(&format!("body.symbols.macroblock[{address}]"))
                .unwrap();
            let origin = decoded.observations[0]
                .sample
                .as_ref()
                .unwrap()
                .origin
                .clone()
                .unwrap();
            assert_eq!(
                origin,
                element.span.start.to_wire_bits()..element.span.end.to_wire_bits()
            );
            let focus = report.tree.arithmetic_group(element.id).unwrap();
            let InspectFocus::Group { scope, index } = focus else {
                panic!("expected a macroblock")
            };
            assert_eq!((scope, index), (Syntax::F.macroblock, address));
            for focus in [focus, InspectFocus::Byte((origin.start / 8) as usize)] {
                let options = InspectOptions::new().with_arithmetic_page(focus, 4);
                let page = Decoder::default().inspect_with_options(
                    11,
                    &slices,
                    0,
                    capture,
                    options,
                    || false,
                );
                let actual = page.parsed.unwrap();
                assert_eq!(actual.pixels, plain.pixels);
                assert_eq!(
                    actual.observations[0].sample,
                    decoded.observations[0].sample
                );
                assert_eq!(
                    actual.observations[0].blocks,
                    decoded.observations[0].blocks
                );
                assert!(
                    page.tree.diagnostics.is_empty(),
                    "{:?}",
                    page.tree.diagnostics
                );
                let header = page
                    .tree
                    .find_by_path("slice_header.first_mb_in_slice")
                    .unwrap();
                assert_eq!(header.coding, BitCoding::Ue);
                assert_eq!(
                    page.tree.node_at_bit(header.span.start),
                    wire_codec::BitHit::Node(header.id)
                );
                let group = page
                    .tree
                    .find_by_path(&report.tree.node_path(element.id))
                    .unwrap();
                assert_eq!(group.span, element.span);
                assert_eq!(page.tree.ebsp_escapes, report.tree.ebsp_escapes);
            }
            let kind = if plain.slices[0].cabac {
                "cabac_bin"
            } else {
                "code_num"
            };
            let code = report.tree.nodes.iter().find(|n| n.name() == kind).unwrap();
            assert_eq!(
                code.coding,
                if plain.slices[0].cabac {
                    BitCoding::Arithmetic
                } else {
                    BitCoding::Ue
                }
            );
        }
    }
}

// Constant 32×16 I420, Y=83, Cb=Cr=128, repeated unchanged. The two
// substreams differ only in entropy mode, generated with reference count 1.
#[test]
fn skip_links_follow_the_actual_run_or_the_retired_cabac_bits() {
    const CAVLC: &[u8] = &[
        0, 0, 0, 1, 103, 100, 0, 10, 172, 180, 93, 8, 0, 0, 3, 0, 8, 0, 0, 3, 1, 144, 120, 145, 53,
        0, 0, 0, 1, 104, 206, 11, 44, 139, 0, 0, 1, 101, 136, 132, 58, 38, 40, 0, 8, 86, 201, 224,
        0, 0, 0, 1, 65, 154, 34, 156,
    ];
    const CABAC: &[u8] = &[
        0, 0, 0, 1, 103, 100, 0, 10, 172, 180, 93, 8, 0, 0, 3, 0, 8, 0, 0, 3, 1, 144, 120, 145, 53,
        0, 0, 0, 1, 104, 238, 11, 44, 139, 0, 0, 1, 101, 136, 132, 58, 254, 229, 69, 230, 88, 98,
        180, 130, 121, 0, 0, 0, 1, 65, 154, 35, 95, 93, 64,
    ];
    for data in [CAVLC, CABAC] {
        let units = stream(Bytes::from_static(data));
        let mut decoder = Decoder::default();
        let first = decoder
            .decode(1, &units[0].slices(), Capture::default(), || false)
            .unwrap();
        let slices = units[1].slices();
        for address in 0..2 {
            let request = Capture {
                blocks: true,
                point: Some((address * 16, 0)),
            };
            let plain = decoder
                .clone()
                .decode(2, &slices, request, || false)
                .unwrap();
            let report = decoder.clone().inspect(2, &slices, 0, request, || false);
            let observed = report.parsed.unwrap();
            assert_eq!(first.pixels, observed.pixels);
            assert_eq!(
                plain.observations[0].sample,
                observed.observations[0].sample
            );
            assert!(
                observed.observations[0]
                    .blocks
                    .as_ref()
                    .unwrap()
                    .iter()
                    .all(|m| m.mode == Mode::Skip)
            );
            check_nal_coverage(&report.tree, slices[0].nal);
            let origin = observed.observations[0]
                .sample
                .as_ref()
                .unwrap()
                .origin
                .clone();
            let owner = if data == CAVLC {
                let run = report
                    .tree
                    .find_by_path("body.symbols.mb_skip_run")
                    .unwrap();
                assert_eq!(run.value, wire_codec::SyntaxValue::UInt(2));
                assert_eq!(run.span.effective_bits, 3);
                run
            } else {
                report
                    .tree
                    .find_by_path(&format!("body.symbols.macroblock[{address}]"))
                    .unwrap()
            };
            let span = owner.span.start.to_wire_bits()..owner.span.end.to_wire_bits();
            assert_eq!(origin, (!span.is_empty()).then_some(span));
        }
    }
}
