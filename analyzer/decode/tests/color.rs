//! One synthetic 10-bit 4:2:0 pattern, encoded as 64×64 intra pictures.
//! The upper row has neutral patches. The bottom row includes out-of-gamut
//! colours. RGB expectations use a separate double-precision calculation
//! of BT.2100, BT.2446-1 Method A and the D65 primary transforms.
use analyzer_core::{ByteSource, FrameKind, InputFormat, VideoColor};
use analyzer_inputs::{Inputs, formats};
use analyzer_playback::{ChannelView, DecodedVideoFrame, DisplayMapping, VideoDecoder};
use tokio_util::bytes::Bytes;

fn decode(bytes: impl Into<Bytes>, format: InputFormat) -> DecodedVideoFrame {
    let session =
        Inputs::from_source(ByteSource::from_bytes("bars", bytes.into()), format).unwrap();
    let id = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    let mut cursor = analyzer_decode::playback().video();
    let state = cursor.decode_frame(&session, id);
    let frame = state.frame().unwrap().clone();
    let indexed = analyzer_inputs::indexed_video_color(&session, id).unwrap_or_default();
    assert_eq!(
        indexed,
        frame.color.coded(),
        "display and native must use the active colour description"
    );
    let thumb = cursor.decode_thumbnail(&session, id, || false);
    let rgba = frame.to_rgba(ChannelView::Rgb).unwrap();
    assert_eq!(
        rgba,
        thumb.frame().unwrap().to_rgba(ChannelView::Rgb).unwrap()
    );
    for i in 0..16 {
        let (x, y) = ((i % 8) * 8, (i / 8) * 32);
        let p = frame.probe_pixel(x, y).unwrap();
        let offset = (y * 64 + x) as usize * 4;
        assert_eq!(rgba[offset..offset + 4], {
            let [r, g, b] = p.rgb.unwrap();
            [r, g, b, 255]
        });
    }
    assert_eq!(frame.probe_pixel(32, 0).unwrap().luma_y, 509);
    frame
}

fn check(f: &DecodedVideoFrame, mapping: DisplayMapping, neutral: [u8; 8], color: [u8; 3]) {
    assert_eq!(f.color.mapping().unwrap(), mapping);
    for (i, expected) in neutral
        .into_iter()
        .map(|v| [v; 3])
        .chain([color])
        .enumerate()
    {
        let (x, y) = if i == 8 { (56, 32) } else { (i as u32 * 8, 0) };
        let p = f.probe_pixel(x, y).unwrap();
        for (actual, target) in p.rgb.unwrap().into_iter().zip(expected) {
            assert!(
                actual.abs_diff(target) <= 1,
                "{mapping:?} patch {i} expected {target}, got {actual}"
            );
        }
    }
}

#[test]
fn the_same_codes_in_pq_and_hlg_produce_different_sdr_previews() {
    let pq = decode(
        include_bytes!("pq-hevc.h265").as_slice(),
        formats::HEVC_ANNEX_B,
    );
    let hlg = decode(
        include_bytes!("hlg-hevc.h265").as_slice(),
        formats::HEVC_ANNEX_B,
    );
    assert_eq!(pq.planes, hlg.planes);
    check(
        &pq,
        DisplayMapping::Bt2020Pq,
        [0, 0, 9, 47, 131, 171, 255, 255],
        [196, 118, 116],
    );
    check(
        &hlg,
        DisplayMapping::Bt2020Hlg,
        [0, 0, 21, 58, 102, 118, 172, 255],
        [125, 99, 98],
    );
    assert_eq!(hlg.color.coded(), VideoColor::new(9, 18, 9, false));
    for (bytes, format) in [
        (
            include_bytes!("pq-avc.h264").as_slice(),
            formats::AVC_ANNEX_B,
        ),
        (include_bytes!("pq-vp9.mp4").as_slice(), formats::MP4),
        (include_bytes!("nclx-hevc.mp4").as_slice(), formats::MP4),
    ] {
        let f = decode(bytes, format);
        assert_eq!(f.planes, pq.planes);
        assert_eq!(f.color.effective(), VideoColor::new(9, 16, 9, false));
        assert!(!f.color.conflicting());
        assert_eq!(
            f.to_rgba(ChannelView::Rgb).unwrap(),
            pq.to_rgba(ChannelView::Rgb).unwrap()
        );
    }
}

#[test]
fn vp9_uses_the_bitstream_matrix_even_when_vpcc_disagrees() {
    let mut mp4 = include_bytes!("pq-vp9.mp4").to_vec();
    let matrix = mp4.windows(4).position(|s| s == b"vpcC").unwrap() + 13;
    assert_eq!(mp4[matrix], 9);
    mp4[matrix] = 1;
    let frame = decode(mp4, formats::MP4);
    assert_eq!(frame.color.coded(), VideoColor::new(9, 16, 9, false));
}

#[test]
fn the_sample_entry_only_fills_missing_colour_fields() {
    let f = decode(include_bytes!("nclx-hevc.mp4").as_slice(), formats::MP4);
    assert!(f.color.coded().transfer.is_none_or(|c| c == 2));
    assert_eq!(f.color.container(), Some(VideoColor::new(9, 16, 9, false)));
    assert_eq!(f.color.mapping().unwrap(), DisplayMapping::Bt2020Pq);

    // Keep the vpcC and the VP9 access unit. Change only the nclx transfer.
    let mut mp4 = include_bytes!("pq-vp9.mp4").to_vec();
    let field = mp4.windows(4).position(|b| b == b"nclx").unwrap() + 6;
    mp4[field..field + 2].copy_from_slice(&18u16.to_be_bytes());
    let f = decode(mp4, formats::MP4);
    assert_eq!(f.color.coded().transfer, Some(16));
    assert_eq!(f.color.container().unwrap().transfer, Some(18));
    assert!(f.color.conflicting());
    assert_eq!(f.color.mapping().unwrap(), DisplayMapping::Bt2020Pq);
}

#[test]
fn av1_p3_and_bt2020_sdr_use_the_signalled_primaries_and_transfer() {
    let bt = decode(include_bytes!("2020-av1.ivf").as_slice(), formats::IVF);
    let p3 = decode(include_bytes!("p3-av1.ivf").as_slice(), formats::IVF);
    assert_eq!(bt.planes, p3.planes);
    check(
        &bt,
        DisplayMapping::Bt2020Sdr,
        [0, 0, 22, 65, 123, 142, 188, 255],
        [154, 119, 117],
    );
    check(
        &p3,
        DisplayMapping::DisplayP3,
        [0, 1, 34, 75, 130, 148, 192, 255],
        [153, 129, 124],
    );
}
