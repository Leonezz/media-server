use bytes::Bytes;
use codec_jpeg::{
    HuffmanClass, JpegImage, Precision,
    decode::{DecodeError, Token, decode, trace_block},
};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, typed_causes};

use super::grey;

fn root(error: &DecodeError) -> &DecodeError {
    typed_causes::<DecodeError>(error).last().unwrap()
}

fn difference() -> Vec<u8> {
    let mut image = grey();
    image[110] = 4; // DC difference category.
    image[158] = 0x43; // Huffman 0, difference +8, EOB 0, two padding bits.
    image[161] = 0x43;
    image
}

#[test]
fn restart_resets_dc_and_preserves_the_location_of_both_intervals() {
    let raw = Bytes::from(difference());
    let result = decode(raw.clone(), &mut || false).unwrap();
    assert_eq!(result.planes[0].samples, [129; 128]);
    for (index, byte) in [158, 161].into_iter().enumerate() {
        let trace = trace_block(raw.clone(), 1, 8 * index + 7, 7, &mut || false).unwrap();
        assert_eq!(trace.table_segment, 20..89);
        assert_eq!(trace.precision, Precision::Eight);
        assert_eq!(trace.coefficients[0], 8);
        assert_eq!(trace.samples(), [[129; 8]; 8]);
        let step = &trace.scans[0];
        assert_eq!((step.scan, step.interval, step.mcu), (0, index, index));
        assert_eq!(step.source, byte * 8..byte * 8 + 6);
        assert_eq!(step.dc_predictor, Some(0));
        let [
            Token::Dc { code, magnitude },
            Token::Ac {
                code: eob,
                start: 1,
                ..
            },
        ] = step.tokens.as_slice()
        else {
            panic!()
        };
        assert_eq!((code.symbol, code.length, code.prefix), (4, 1, 0));
        assert_eq!((magnitude.width, magnitude.raw), (4, 8));
        assert_eq!(magnitude.source, byte * 8 + 1..byte * 8 + 5);
        assert_eq!(eob.source, byte * 8 + 5..byte * 8 + 6);
        assert_eq!(eob.symbol, 0);
    }
    let mut bytes = difference();
    bytes.splice(158..162, [0x41, 0x0f]); // Two +8 differences with shared prediction.
    bytes.drain(142..148);
    let trace = trace_block(bytes.into(), 1, 8, 0, &mut || false).unwrap();
    assert_eq!(trace.scans[0].dc_predictor, Some(8));
    assert_eq!(trace.coefficients[0], 16);
    assert_eq!(trace.samples(), [[130; 8]; 8]);
}

pub(super) fn progressive_header() -> Vec<u8> {
    let mut bytes = grey();
    bytes.truncate(142);
    bytes[130] = 0xc2;
    bytes
}

pub(super) fn scan(bytes: &mut Vec<u8>, band: [u8; 3], data: &[u8]) {
    bytes.extend([0xff, 0xda, 0, 8, 1, 1, 0]);
    bytes.extend(band);
    bytes.extend(data);
}

#[test]
fn progressive_zero_run_has_one_source_and_stops_at_the_last_block() {
    let mut bytes = progressive_header();
    bytes[128] = 0x10; // EOBRUN with one extension bit.
    scan(&mut bytes, [0, 0, 0], &[0x3f]);
    scan(&mut bytes, [1, 63, 0], &[0x3f]);
    let extension = bytes.len() - 1;
    bytes.extend([0xff, 0xd9]);
    let raw = Bytes::copy_from_slice(&bytes);
    let first = trace_block(raw.clone(), 1, 0, 0, &mut || false).unwrap();
    let second = trace_block(raw.clone(), 1, 15, 0, &mut || false).unwrap();
    let range = extension * 8..extension * 8 + 2;
    assert_eq!(first.scans[1].source, range);
    assert_eq!(second.scans[1].source, range.end..range.end);
    assert_eq!(second.scans[1].inherited_eob.as_ref(), Some(&range));
    assert!(second.scans[1].tokens.is_empty());
    assert_eq!(
        decode(raw, &mut || false).unwrap().planes[0].samples,
        [128; 128]
    );
    bytes[extension] = 0x7f; // Three blocks in a two-block interval.
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        root(&error),
        DecodeError::Invalid {
            field: "eob_run_past_interval",
            ..
        }
    ));
}

#[test]
fn negative_dc_and_ac_use_different_refinement_rules_and_physical_stuffing() {
    let mut bytes = progressive_header();
    bytes[137] = 8;
    bytes[110] = 3;
    bytes[92] = 39;
    bytes[113] = 1;
    bytes.insert(128, 1); // AC 0 -> (0,1) and 10 -> EOB.
    scan(&mut bytes, [0, 0, 1], &[0x2f]); // -5 << 1
    scan(&mut bytes, [1, 63, 1], &[0x2f]); // -1 << 1
    scan(&mut bytes, [0, 0, 0x10], &[0xff, 0]);
    let ff = bytes.len() - 2;
    scan(&mut bytes, [1, 63, 0x10], &[0xbf]); // EOB then one correction.
    bytes.extend([0xff, 0xd9]);
    let trace = trace_block(bytes.into(), 1, 0, 0, &mut || false).unwrap();
    assert_eq!(&trace.coefficients[..2], &[-9, -3]);
    assert_eq!(trace.scans.len(), 4);
    assert_eq!(trace.scans[2].source, ff * 8..ff * 8 + 1);
    assert_eq!(trace.scans[3].source, (ff + 12) * 8..(ff + 12) * 8 + 3);
    let [Token::Ac { .. }, Token::Correction(c)] = trace.scans[3].tokens.as_slice() else {
        panic!()
    };
    assert_eq!((c.index, c.bit, c.offset), (1, true, (ff + 12) * 8 + 2));
}

#[test]
fn plans_require_local_tables_restart_counts_and_bounded_dimensions() {
    let mut bytes = grey();
    bytes.drain(20..89);
    JpegImage::decode_exact(bytes.as_slice()).unwrap();
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        root(&error),
        DecodeError::MissingQuantizer { component: 1, .. }
    ));
    let mut bytes = grey();
    bytes.drain(89..129);
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        root(&error),
        DecodeError::MissingHuffman {
            class: HuffmanClass::Dc,
            ..
        }
    ));
    let mut bytes = grey();
    bytes[147] = 2;
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        root(&error),
        DecodeError::Invalid {
            field: "restart_count",
            ..
        }
    ));
    let mut bytes = grey();
    bytes[134..138].fill(0xff);
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Limit {
            resource: "image pixels",
            ..
        }
    ));
}

#[test]
fn entropy_errors_do_not_escape_the_interval_or_change_the_next_picture() {
    for (replacement, field) in [
        (&[0][..], "alignment_bit"),
        (&[0x80, 0][..], "huffman_code"),
        (&[0x3f, 0][..], "trailing_entropy_at_bit"),
    ] {
        let mut bytes = grey();
        bytes.splice(158..159, replacement.iter().copied());
        let error = decode(bytes.into(), &mut || false).unwrap_err();
        assert!(matches!(error, DecodeError::Interval(_)));
        assert!(error.diagnostic().is_some());
        assert!(matches!(root(&error), DecodeError::Invalid {field: f, ..} if *f == field));
    }
    let raw = Bytes::from(difference());
    for n in 0..raw.len() {
        assert!(
            matches!(
                decode(raw.slice(..n), &mut || false),
                Err(DecodeError::Syntax(_))
            ),
            "{n}"
        );
    }
    assert!(matches!(
        decode([grey(), grey()].concat().into(), &mut || false),
        Err(DecodeError::Syntax(_))
    ));
    let result = decode(raw, &mut || false).unwrap();
    assert_eq!(result.planes[0].samples, [129; 128]);
}

#[test]
fn cancellation_is_distinct_before_allocation_between_mcus_and_at_output() {
    let raw = Bytes::from(grey());
    let mut checks = 0;
    decode(raw.clone(), &mut || {
        checks += 1;
        false
    })
    .unwrap();
    assert!(checks >= 6);
    for stop in 1..=checks {
        let mut i = 0;
        let error = decode(raw.clone(), &mut || {
            i += 1;
            i == stop
        })
        .unwrap_err();
        assert!(matches!(error, DecodeError::Cancelled));
        assert_eq!(i, stop);
    }
    for (id, x, y) in [(2, 0, 0), (1, 16, 0), (1, 0, 8), (1, usize::MAX, 0)] {
        assert!(matches!(
            trace_block(raw.clone(), id, x, y, &mut || false),
            Err(DecodeError::Invalid { .. })
        ));
    }
    let mut i = 0;
    assert!(matches!(
        trace_block(raw, 1, 0, 0, &mut || {
            i += 1;
            i == 4
        }),
        Err(DecodeError::Cancelled)
    ));
}

// Independent libjpeg-turbo 3.2.1 vectors, no runtime library required.
// P6 19x11, RGB channels from Python Random(457+19+11+depth).randrange(1<<depth).
// cjpeg -optimize with the indicated sampling and precision, respectively
// Q80 -restart 1B, Q73 -progressive -restart 3B, Q40 -scans "0;1;2;".
// jpeg_read_raw_data / jpeg12_read_raw_data with JDCT_ISLOW and no smoothing,
// visible samples only, little-endian u16 in SOF component order.
#[test]
fn independent_sequential_progressive_and_separate_scan_component_samples() {
    for (jpeg, reference, precision, chroma) in [
        (
            include_bytes!("../data/sequential_422.jpg").as_slice(),
            include_bytes!("../data/sequential_422.raw").as_slice(),
            Precision::Eight,
            (10, 11),
        ),
        (
            include_bytes!("../data/progressive_420.jpg").as_slice(),
            include_bytes!("../data/progressive_420.raw").as_slice(),
            Precision::Twelve,
            (10, 6),
        ),
        (
            include_bytes!("../data/split_444.jpg").as_slice(),
            include_bytes!("../data/split_444.raw").as_slice(),
            Precision::Eight,
            (19, 11),
        ),
    ] {
        let raw = Bytes::from_static(jpeg);
        let result = decode(raw.clone(), &mut || false).unwrap();
        assert_eq!(result.image.frame().precision, precision);
        assert_eq!(result.planes.len(), 3);
        let (samples, tail) = reference.as_chunks::<2>();
        assert!(tail.is_empty());
        let mut expected = samples.iter().copied().map(u16::from_le_bytes);
        for (i, plane) in result.planes.iter().enumerate() {
            let id = result.image.frame().components[i].id;
            assert_eq!(
                (plane.width, plane.height),
                if i == 0 { (19, 11) } else { chroma }
            );
            assert_eq!(plane.samples.len(), plane.width * plane.height);
            for sample in &plane.samples {
                assert_eq!(Some(*sample), expected.next());
            }
            for y in (0..plane.height).step_by(8) {
                for x in (0..plane.width).step_by(8) {
                    let block = trace_block(raw.clone(), id, x, y, &mut || false).unwrap();
                    assert_eq!((block.block_x, block.block_y), (x / 8, y / 8));
                    assert_eq!(
                        block.quantization.destination,
                        result.image.frame().components[i].quantizer
                    );
                    assert!(!block.scans.is_empty());
                    let (levels, scaled) = block.transform_input();
                    for (i, &pos) in codec_jpeg::decode::BlockTrace::SCAN_TO_RASTER
                        .iter()
                        .enumerate()
                    {
                        assert_eq!(levels[pos], i32::from(block.coefficients[i]));
                        assert_eq!(
                            scaled[pos],
                            levels[pos] * i32::from(block.quantization.values[i])
                        );
                    }
                    let mid = 1i64 << (precision as u8 - 1);
                    assert_eq!(
                        block
                            .residual()
                            .map(|row| row.map(|v| (v + mid).clamp(0, 2 * mid - 1) as u16)),
                        block.samples()
                    );
                    for (v, row) in block.samples().iter().take(plane.height - y).enumerate() {
                        let start = (y + v) * plane.width + x;
                        let n = (plane.width - x).min(8);
                        assert_eq!(&row[..n], &plane.samples[start..start + n]);
                    }
                }
            }
        }
        assert!(expected.next().is_none());
    }
}

#[test]
fn repeating_a_quantizer_is_distinct_from_altering_it_between_scans() {
    let mut bytes = progressive_header();
    scan(&mut bytes, [0, 0, 0], &[0x3f]);
    let repeated = bytes.len();
    bytes.extend_from_within(20..89);
    scan(&mut bytes, [1, 63, 0], &[0x3f]);
    bytes.extend([0xff, 0xd9]);
    let trace = trace_block(Bytes::copy_from_slice(&bytes), 1, 0, 0, &mut || false).unwrap();
    assert_eq!(trace.table_segment, 20..89);
    bytes[repeated + 5] = 2;
    let error = decode(bytes.into(), &mut || false).unwrap_err();
    assert!(matches!(
        root(&error),
        DecodeError::Invalid {
            field: "redefined_component_quantizer",
            ..
        }
    ));
}

#[test]
fn raw_planes_keep_rgb_order_and_gray_precision() {
    for (jpeg, reference, count, precision) in [
        (
            include_bytes!("../data/rgb.jpg").as_slice(),
            include_bytes!("../data/rgb.raw").as_slice(),
            3,
            Precision::Eight,
        ),
        (
            include_bytes!("../data/gray12.jpg").as_slice(),
            include_bytes!("../data/gray12.raw").as_slice(),
            1,
            Precision::Twelve,
        ),
    ] {
        let result = decode(Bytes::from_static(jpeg), &mut || false).unwrap();
        assert_eq!(result.image.frame().precision, precision);
        assert_eq!(result.planes.len(), count);
        let actual: Vec<_> = result
            .planes
            .iter()
            .flat_map(|p| p.samples.iter().flat_map(|v| v.to_le_bytes()))
            .collect();
        assert_eq!(actual, reference);
    }
}
