//! FFmpeg 9.1, libvpx-vp9 1.17.0, three 35×29 frames at 10 fps.
//! For plane p and frame t, X=x+t*(p+1), Y=y+t*(1+(p>0)).
//! Samples: (19+(5*X+3*Y+41*((X/9+Y/11+t/2+p)%2)+87*p)%211)<<(depth-8).
//! Encode with -threads 1 -cpu-used 3 -deadline good -lag-in-frames 0
//! -auto-alt-ref 0 -g 21 -b:v 0 -crf 31, BT.709/tv or RGB/pc.
//! Checksums come from ffmpeg -c:v libvpx-vp9 -i <file>.ivf
//! -fps_mode passthrough -pix_fmt <native> -f rawvideo -, in display order.

use super::*;
use crate::header::{Vp9ColorSpace, Vp9Profile};

fn packets<const N: usize>(ivf: &[u8]) -> [&[u8]; N] {
    let mut data = &ivf[32..];
    let frames = std::array::from_fn(|_| {
        let size = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        let (packet, next) = data[12..].split_at(size);
        data = next;
        packet
    });
    assert!(data.is_empty());
    frames
}

fn compare(ivf: &[u8], depth: u8, chroma: (usize, usize), rgb: bool, expected: [u64; 3]) {
    let mut decoder = Decoder::new();
    let mut reader = SyntaxReader::default();
    let mut sums = [0u64; 3];
    for (id, raw) in packets::<3>(ivf).into_iter().enumerate() {
        let symbols = ParsedFrame::inspect_slice_with(
            raw,
            SyntaxRequest {
                reader: &mut reader,
                cancelled: &mut || false,
            },
        );
        let image =
            Decoded::inspect_slice_with(raw, request(&mut decoder, id as u32, &mut || false));
        let parsed = symbols.parsed.unwrap();
        let decoded = image.parsed.unwrap();
        assert_eq!(parsed.header, decoded.header);
        assert_eq!(parsed.used_slots, decoded.used_slots);
        assert_eq!(symbols.tree.nodes, image.tree.nodes);
        check_coverage(&symbols.tree, raw.len());
        assert_eq!(
            parsed.header.profile,
            if depth == 8 {
                Vp9Profile::Profile1
            } else {
                Vp9Profile::Profile3
            }
        );
        if id == 1 {
            assert_eq!(parsed.used_slots, 1);
        }
        let map = decoded.inspection.unwrap();
        assert!(!map.samples_limited());
        let color = decoded.frame.color;
        assert_eq!(color.bit_depth.as_u8(), depth);
        assert_eq!(
            color.color_space,
            if rgb {
                Vp9ColorSpace::Srgb
            } else {
                Vp9ColorSpace::Bt709
            }
        );
        assert_eq!(color.color_range.is_full_range(), rgb);
        for (i, plane) in decoded.frame.planes.iter().enumerate() {
            let (w, h) = if i == 0 { (35, 29) } else { chroma };
            assert_eq!((plane.width, plane.height), (w, h));
            let samples = map.samples.as_ref().unwrap();
            assert!(
                samples
                    .cell(i, plane.stride - 1, plane.data.len() / plane.stride - 1)
                    .is_some()
            );
            assert!(samples.cell(i, plane.stride, 0).is_none());
            for (y, row) in plane.visible().enumerate() {
                for (x, &value) in row.iter().enumerate() {
                    sums[i] = sums[i].wrapping_mul(31).wrapping_add(u64::from(value));
                    if x % 5 == 0 && y % 7 == 0 || (x, y) == (w - 1, h - 1) {
                        assert!(
                            map.prediction(i, x, y).is_some(),
                            "frame {id}, plane {i}, ({x},{y})"
                        );
                    }
                }
            }
            assert!(map.prediction(i, w, h - 1).is_none());
            assert!(map.prediction(i, w - 1, h).is_none());
        }
    }
    assert_eq!(sums, expected);
}

#[test]
fn non_420_planes_and_srgb_match_native_libvpx_samples() {
    compare(
        include_bytes!("../../../tests/data/422-8.ivf"),
        8,
        (18, 29),
        false,
        [0xcd74f196334a2e90, 0xe2035f41384c08af, 0xb6bd8affc3c5d9d0],
    );
    compare(
        include_bytes!("../../../tests/data/422-10.ivf"),
        10,
        (18, 29),
        false,
        [0x6c03a6873a94cbda, 0x1a0996f879e7c766, 0xff422835fe8da96e],
    );
    compare(
        include_bytes!("../../../tests/data/422-12.ivf"),
        12,
        (18, 29),
        false,
        [0x4468f25238fd9329, 0x85ce518ef7a0f378, 0xab7ce72371493245],
    );
    compare(
        include_bytes!("../../../tests/data/440-8.ivf"),
        8,
        (35, 15),
        false,
        [0x80a92dec030dd9a4, 0xc8f73727edda22a3, 0x55572642c6f6dac3],
    );
    compare(
        include_bytes!("../../../tests/data/440-10.ivf"),
        10,
        (35, 15),
        false,
        [0x878fbe40209199ff, 0x372d580957e63227, 0x5b826c08dfcd324d],
    );
    compare(
        include_bytes!("../../../tests/data/440-12.ivf"),
        12,
        (35, 15),
        false,
        [0x743591dc94bbe91a, 0x1193972ab9f427d9, 0xbec8ea636f3ba4da],
    );
    compare(
        include_bytes!("../../../tests/data/444-8.ivf"),
        8,
        (35, 29),
        false,
        [0xf9a6e14b9ab0b03d, 0xbbb7c4173ed7af36, 0x868ed927ac404c42],
    );
    compare(
        include_bytes!("../../../tests/data/444-10.ivf"),
        10,
        (35, 29),
        false,
        [0x9649ceedb213b67a, 0x97309b3e96582acf, 0x7d17829c4bf303c2],
    );
    compare(
        include_bytes!("../../../tests/data/444-12.ivf"),
        12,
        (35, 29),
        false,
        [0x10b12657a4bc22d6, 0xa6fa8ba6c88ac4fb, 0xdafc3e1d762f097c],
    );
    compare(
        include_bytes!("../../../tests/data/gbr-8.ivf"),
        8,
        (35, 29),
        true,
        [0x7946cfad07435416, 0xece5a48fcecd1a50, 0x9c1e3bc16c06e464],
    );
    compare(
        include_bytes!("../../../tests/data/gbr-10.ivf"),
        10,
        (35, 29),
        true,
        [0x885ee0fdb8723752, 0x908b6f228024ee79, 0xc3aadcc3a30381e2],
    );
    compare(
        include_bytes!("../../../tests/data/gbr-12.ivf"),
        12,
        (35, 29),
        true,
        [0x39600ca9910cde4, 0xe7f0ce7c90a5f6a3, 0x7403dfd7849883dc],
    );
}

#[test]
fn high_depth_hidden_refresh_survives_a_cancelled_or_truncated_inter_tile() {
    let [key, inter, _] = packets::<3>(include_bytes!("../../../tests/data/440-12.ivf"));
    let mut hidden = key.to_vec();
    hidden[0] &= !1; // profile 3: show_frame follows reserved_zero and frame_type
    let mut decoder = Decoder::new();
    let mut reader = SyntaxReader::default();
    let image =
        Decoded::decode_with_exact(&hidden[..], request(&mut decoder, 1, &mut || false)).unwrap();
    assert!(!image.header.shown());
    assert_eq!(image.after, [Some(1); 8]);
    let parsed = ParsedFrame::decode_with_exact(
        &hidden[..],
        SyntaxRequest {
            reader: &mut reader,
            cancelled: &mut || false,
        },
    )
    .unwrap();
    assert_eq!(image.header, parsed.header);
    for cancel in [true, false] {
        let raw = if cancel {
            inter
        } else {
            &inter[..inter.len() / 2]
        };
        let mut checks = 0;
        let full = Decoded::inspect_slice_with(
            raw,
            request(&mut decoder, 2, &mut || {
                checks += 1;
                cancel && checks == 3
            }),
        );
        let mut checks = 0;
        let syntax = ParsedFrame::inspect_slice_with(
            raw,
            SyntaxRequest {
                reader: &mut reader,
                cancelled: &mut || {
                    checks += 1;
                    cancel && checks == 3
                },
            },
        );
        if cancel {
            assert!(matches!(full.parsed, Err(DecodeError::Cancelled)));
            assert!(matches!(syntax.parsed, Err(DecodeError::Cancelled)));
        } else {
            assert!(matches!(full.parsed, Err(DecodeError::Truncated)));
            assert!(matches!(syntax.parsed, Err(DecodeError::Truncated)));
            assert_eq!(syntax.tree.nodes, full.tree.nodes);
            assert!(!syntax.tree.diagnostics.is_empty());
        }
        assert_eq!(decoder.origins, [Some(1); 8]);
        let show = &[0xb4, 0][..]; // profile 3, show_existing_frame(0)
        let display =
            Decoded::decode_with_exact(show, request(&mut decoder, 3, &mut || false)).unwrap();
        let repeat = ParsedFrame::decode_with_exact(
            show,
            SyntaxRequest {
                reader: &mut reader,
                cancelled: &mut || false,
            },
        )
        .unwrap();
        assert_eq!(display.header, repeat.header);
        assert!(display.header.shown());
        assert!(display.inspection.is_none());
        assert!(Arc::ptr_eq(&image.frame, &display.frame));
    }
    let next = Decoded::decode_with_exact(inter, request(&mut decoder, 4, &mut || false)).unwrap();
    let parsed = ParsedFrame::decode_with_exact(
        inter,
        SyntaxRequest {
            reader: &mut reader,
            cancelled: &mut || false,
        },
    )
    .unwrap();
    assert_eq!(next.header, parsed.header);
    assert_eq!(next.after[0], Some(4));
    assert_eq!(next.used_slots, 1);
}

#[test]
fn surface_limits_charge_both_native_chroma_dimensions() {
    let mut color = Vp9ColorConfig::default();
    assert!(Frame::fits(8192, 4352, color));
    assert!(!Frame::fits(8193, 4352, color));
    color.subsampling_y = false;
    assert!(Frame::fits(6144, 4352, color));
    assert!(!Frame::fits(6145, 4352, color));
    color.subsampling_x = false;
    assert!(Frame::fits(4096, 4352, color));
    assert!(!Frame::fits(4097, 4352, color));

    let [key, ..] = packets::<3>(include_bytes!("../../../tests/data/444-8.ivf"));
    let mut header = Vp9FrameHeader::inspect(key).unwrap();
    let Vp9FrameHeaderKind::KeyFrame { ref mut info, .. } = header.kind else {
        unreachable!()
    };
    info.width = 4097u32.try_into().unwrap();
    info.height = 4352u32.try_into().unwrap();
    let huge = header.encode_prefix_with_tail(&[]).unwrap();
    let mut decoder = Decoder::new();
    assert!(matches!(
        Decoded::decode_with_exact(&huge[..], request(&mut decoder, 1, &mut || false)),
        Err(DecodeError::Dimensions {
            width: 4097,
            height: 4352
        })
    ));
    assert!(decoder.origin(0).is_none());
}

// Replace the independently encoded error-resilient frame's found_ref
// with explicit 47×51 dimensions, and use a hidden 35×29 reference.
// Both libvpx and FFmpeg's native VP9 decoder produced these checksums.
#[test]
fn scaled_prediction_samples_each_axis_on_the_referenced_plane() {
    for (data, uv_size, expected) in [
        (
            include_bytes!("../../../tests/data/scaled-422-10.ivf").as_slice(),
            (24, 51),
            [0x091d0ddb630287f9, 0xdf1dc8d28d1b9fee, 0xd75930a7f7eabc6a],
        ),
        (
            include_bytes!("../../../tests/data/scaled-440-12.ivf").as_slice(),
            (47, 26),
            [0xdb8e5097396bab5b, 0x87353e9b80228b95, 0x96a4430ff18a0545],
        ),
    ] {
        let [key, inter] = packets(data);
        let mut decoder = Decoder::new();
        let reference =
            Decoded::decode_with_exact(key, request(&mut decoder, 0, &mut || false)).unwrap();
        assert!(!reference.header.shown());
        let next =
            Decoded::decode_with_exact(inter, request(&mut decoder, 1, &mut || false)).unwrap();
        assert_eq!(next.used_slots, 1);
        let map = next.inspection.unwrap();
        for (i, plane) in next.frame.planes.iter().enumerate() {
            assert_eq!(
                (plane.width, plane.height),
                if i == 0 { (47, 51) } else { uv_size }
            );
            let checksum = plane.visible().flatten().fold(0u64, |sum, &v| {
                sum.wrapping_mul(31).wrapping_add(u64::from(v))
            });
            assert_eq!(checksum, expected[i]);
            let source = &reference.frame.planes[i];
            let mut observed = false;
            for y in (0..plane.height).step_by(4) {
                for x in (0..plane.width).step_by(4) {
                    for prediction in map.prediction(i, x, y).unwrap() {
                        if prediction.source.is_some() {
                            for read in prediction.reads {
                                let (x, y) = read.at.unwrap();
                                assert!(
                                    (x as usize) < source.width && (y as usize) < source.height
                                );
                                assert_eq!(
                                    read.value,
                                    source.data[y as usize * source.stride + x as usize]
                                );
                                observed = true;
                            }
                        }
                    }
                }
            }
            assert!(observed);
        }
    }
}
