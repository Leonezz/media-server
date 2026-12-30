//! Exercise file planning, assembly, reordering and the real TS writer.
use std::fs;

use codec_common::video::VideoFrameUnit;
use codec_vvc::{VvcAnnexB, VvcNaluType};
use media_core::MediaFrame;
use mpegts_adapter::{DemuxTraceEvent, MpegTsDemuxConfig, MpegTsStreamDemuxEngine};
use wire_codec::{
    WireDecode,
    ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp},
};

use super::local_ivf::pipe;

const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
const B: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const B_ORDER: [u64; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];

fn check(bytes: &[u8], raw: &[u8], at: impl Fn(u64) -> u64, positions: &[u64]) {
    let mut reader = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut times = vec![];
    let mut slices = vec![];
    let mut collect = |event: DemuxTraceEvent<'_>| {
        if let DemuxTraceEvent::Frame(frame) = event
            && let MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } = &frame.frame
        {
            times.push((frame.dts_ticks_rel, frame.pts_ticks_rel));
            slices.extend(
                unit.units()
                    .iter()
                    .filter(|(n, _)| n.header().nal_unit_type.is_vcl())
                    .map(|(n, _)| n.clone()),
            );
        }
    };
    for packet in bytes.chunks(113) {
        reader.push_bytes_traced(packet, &mut collect).unwrap();
    }
    reader.finish_eof_traced(&mut collect).unwrap();
    let expected = positions
        .iter()
        .enumerate()
        .map(|(i, p)| (at(i as u64), at(*p)))
        .collect::<Vec<_>>();
    assert_eq!(times, expected);
    let original = VvcAnnexB::decode_exact(raw).unwrap();
    let vcl = original
        .units()
        .iter()
        .map(|u| &u.nal)
        .filter(|n| n.header().nal_unit_type.is_vcl())
        .collect::<Vec<_>>();
    // A mux may insert an AUD. It may not alter or reorder coded pictures.
    assert_eq!(
        slices.iter().collect::<Vec<_>>(),
        vcl.iter()
            .copied()
            .cycle()
            .take(positions.len())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn raw_vvc_preserves_each_coded_picture_and_uses_display_order_at_complete_eof() {
    for (raw, rate, ticks, positions) in [
        (VTM, "30000/1001", 3003, &[0, 1, 2][..]),
        (B, "30", 3000, &B_ORDER[..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.vvc");
        let output = dir.path().join("out.ts");
        fs::write(&input, raw).unwrap();
        let result = pipe(
            &input,
            &output,
            &["--in-format", "vvc", "--input-rate", rate],
        )
        .await
        .unwrap();
        let stats = result.sinks[1].stats.as_ref().unwrap();
        assert_eq!(stats.video_codec.as_deref(), Some("VVC"));
        assert_eq!(stats.video_frames, positions.len() as u64);
        assert_eq!(stats.video_keyframes, 1);
        check(&fs::read(output).unwrap(), raw, |i| i * ticks, positions);
    }
}

// VTM SPS, timing-present at NAL bit 895. The NAL HRD has one valid
// 1,048,576-bit/s schedule with one 1/30-second elemental period per frame.
#[tokio::test]
async fn vvc_loops_round_each_boundary_from_the_original_clock() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.266");
    let output = dir.path().join("out.ts");
    fs::write(&input, VTM).unwrap();
    let result = pipe(
        &input,
        &output,
        &[
            "--in-format",
            "vvc",
            "--input-rate",
            "24000/1001",
            "--loop",
            "--max-frames",
            "13",
        ],
    )
    .await
    .unwrap();
    assert_eq!(result.frames_forwarded, 13);
    check(
        &fs::read(output).unwrap(),
        VTM,
        |i| (i * 15_015 + 2) / 4,
        &(0..13).collect::<Vec<_>>(),
    );
}

fn fixed_30hz() -> Vec<u8> {
    let annex = VvcAnnexB::decode_exact(VTM).unwrap();
    let sps = annex
        .units()
        .iter()
        .find(|u| u.nal.header().nal_unit_type == VvcNaluType::SpsNut)
        .unwrap();
    let mut rbsp = unescape_ebsp_to_rbsp(sps.nal.payload()).into_owned();
    assert_eq!(rbsp.split_off(109), [0x88, 0x10]);
    rbsp.push(0x89);
    rbsp.extend(1_u32.to_be_bytes());
    rbsp.extend(30_u32.to_be_bytes());
    rbsp.extend_from_slice(&[0x83, 0x4e, 0, 0x20, 0, 0, 0x20, 0, 0x10]);
    [
        &VTM[..sps.nal_range.start + 2],
        rbsp_vec_to_ebsp_bytes(rbsp).as_ref(),
        &VTM[sps.nal_range.end..],
    ]
    .concat()
}

#[tokio::test]
async fn incompatible_fixed_interval_and_incomplete_last_nal_fail_before_opening_the_sink() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.h266");
    let output = dir.path().join("out.ts");
    fs::write(&input, fixed_30hz()).unwrap();
    let args = ["--in-format", "vvc", "--input-rate", "60/2"];
    pipe(&input, &output, &args).await.unwrap();
    let written = fs::read(&output).unwrap();
    check(&written, &fixed_30hz(), |i| i * 3000, &[0, 1, 2]);
    for (raw, options) in [
        (
            fixed_30hz(),
            &["--in-format", "vvc", "--input-rate", "30000/1001"][..],
        ),
        ([VTM, &[0, 0, 1, 0]].concat(), &args),
        (VTM[364..].to_vec(), &args),
        (vec![], &args),
        (VTM.to_vec(), &[]),
        (VTM.to_vec(), &["--in-format", "vvc"]),
        (VTM.to_vec(), &["--input-rate", "30"]),
    ] {
        fs::write(&input, raw).unwrap();
        let opts = [options, &["--max-frames", "1"]].concat();
        assert!(pipe(&input, &output, &opts).await.is_err(), "{options:?}");
        assert_eq!(fs::read(&output).unwrap(), written);
    }
}

#[tokio::test]
async fn vvc_annex_b_loops_through_an_rtsp_publication() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("video.266");
    fs::write(&input, VTM).unwrap();
    super::local_ts::verify_rtsp_push(&input, "vvc", &["--input-rate", "25"]).await;
}
