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

use rtsp_client::errors::RtspClientError;
use yam_client::errors::ClientError;

use super::local_ivf::pipe;

const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
const B: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
// VTM 24.0 Main 10, GOP16 on a synthetic 64x64 ramp, BP + PT, 30 Hz.
// The test encoder initialized displayElementalPeriods to 1. The stock
// decoder reports POC 0,4,2,1,3,5 and PT output delays 4,7,4,2,3,4.
const HRD: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-hrd-6.vvc");
// TemporalId <= 2 of a 38-picture VTM 24.0 GOP16 sequence (same
// setup as HRD), with an OPI selecting Htid 2. The first BP has an
// indexed table. The second one changes the table and signals direct
// delays on the IDR. The original post-IDR PTs are checked below.
#[path = "../../../codec/vvc/tests/support/hrd.rs"]
mod hrd;
// Decoded picture 3 is the first one displayed. A 3-frame delay is the
// smallest constant offset that keeps all presentation times at or after DTS.
const B_PRESENTATION: [u64; 12] = [10, 6, 4, 3, 5, 8, 7, 9, 14, 12, 11, 13];

fn check(bytes: &[u8], raw: &[u8], at: impl Fn(u64) -> u64, positions: &[u64]) {
    check_clock(bytes, raw, at, positions, 0)
}

fn check_clock(
    bytes: &[u8],
    raw: &[u8],
    at: impl Fn(u64) -> u64,
    positions: &[u64],
    pts_offset: u64,
) {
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
        .map(|(i, p)| (at(i as u64), at(*p) + pts_offset))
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
        (B, "30", 3000, &B_PRESENTATION[..]),
        // Minimal reordering would only add two frames here.
        (HRD, "30", 3000, &[4, 8, 6, 5, 7, 9][..]),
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

#[tokio::test]
async fn vvc_byte_limits_report_the_crossing_nal_even_at_eof_before_opening_the_sink() {
    // Three VTM AUs. The earlier boundary is discovered by the next
    // prefix SEI. The third AU is committed only at EOF.
    let data = include_bytes!("../../../codec/vvc/tests/vtm-mincr-nal.vvc");
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("limit.vvc");
    let out = dir.path().join("out.ts");
    let args = [
        "--in-format",
        "vvc",
        "--input-rate",
        "27000000/225052",
        "--max-frames",
        "1",
    ];
    for (suffix, size, limit, stage) in [
        (336, 366, 3840, "raw.vvc_assemble"),
        (827, 368, 4320, "raw.vvc_hrd"),
    ] {
        assert_eq!(&data[suffix..suffix + 4], &[0, 0, 1, 0]);
        assert_eq!(data[suffix + 4] >> 3, VvcNaluType::SuffixSeiNut as u8);
        let mut clip = data[..suffix].to_vec();
        clip.extend_from_slice(&[0, 0, 1, 0, (VvcNaluType::FdNut as u8) << 3 | 1]);
        clip.resize(clip.len() + limit + 1 - size - 3, 0xff);
        clip.push(0x80);
        let crossing = clip.len() + 3;
        clip.extend_from_slice(&data[suffix..]);
        fs::write(&input, &clip).unwrap();
        fs::write(&out, b"keep").unwrap();
        let error = pipe(&input, &out, &args)
            .await
            .unwrap_err()
            .public_message();
        assert!(
            error.contains(stage) && error.contains(&format!("offset={crossing} ")),
            "{error}"
        );
        assert_eq!(fs::read(&out).unwrap(), b"keep");
        clip.remove(suffix + 5);
        fs::write(&input, &clip).unwrap();
        // Stay in the original NAL domain. The TS muxer must insert
        // an AUD, which would push a full NAL HRD AU over its limit.
        pipe(&input, std::path::Path::new("discard"), &args)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn vvc_picture_timing_must_match_both_clocks_before_opening_the_sink() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.vvc");
    let output = dir.path().join("out.ts");
    fs::write(&output, b"keep").unwrap();
    let args = [
        "--in-format",
        "vvc",
        "--input-rate",
        "30",
        "--max-frames",
        "1",
    ];
    // The final T4 PT has two six-bit delays and no lower sublayer fields.
    assert_eq!(&HRD[1161..1166], &[1, 3, 0x10, 0x40, 0x08]);
    for (offset, bit) in [(1163, 0x04), (1164, 0x10)] {
        let mut bad = HRD.to_vec();
        bad[offset] ^= bit;
        fs::write(&input, bad).unwrap();
        assert!(pipe(&input, &output, &args).await.is_err(), "{offset}");
        assert_eq!(fs::read(&output).unwrap(), b"keep");
    }
}

#[tokio::test]
async fn vvc_picture_timing_uses_the_selected_removal_and_output_sublayer_across_periods() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("sub.vvc");
    let output = dir.path().join("out.ts");
    let args = ["--in-format", "vvc", "--input-rate", "30/4"];

    let mut aligned = hrd::corrected_t2().to_vec();
    // On the second BP the Htid 2 removal base is tick 20, three ticks
    // later than the full stream's. The encoder's following four PTs still
    // give the old output delays. A declared constant rate cannot fit both.
    fs::write(&input, &aligned).unwrap();
    fs::write(&output, b"keep").unwrap();
    assert!(pipe(&input, &output, &args).await.is_err());
    assert_eq!(fs::read(&output).unwrap(), b"keep");

    for (offset, old, new) in [
        (2096, 0xa0, 0x70),
        (2500, 0x14, 0x08),
        (2783, 0x60, 0x30),
        (3107, 0x70, 0x40),
    ] {
        assert_eq!(aligned[offset], old);
        aligned[offset] = new;
    }
    fs::write(&input, &aligned).unwrap();
    pipe(&input, &output, &args).await.unwrap();
    // POC 0,16,8,4,12,32,24,20,28,36 and lead 4 + bp_dpb_output_tid_offset[2].
    check_clock(
        &fs::read(&output).unwrap(),
        &aligned,
        |i| i * 12_000,
        &[0, 4, 2, 1, 3, 8, 6, 5, 7, 9],
        24_000,
    );
}

/// H.266 C.1 and C.2.3. A later BP uses the previous BP as origin.
/// The unmodified first delay of one tick would go backwards on lap two.
#[tokio::test]
async fn vvc_picture_timing_checks_the_loop_seam_on_the_original_clock() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("loop.vvc");
    let output = dir.path().join("out.ts");
    let args = [
        "--in-format",
        "vvc",
        "--input-rate",
        "30",
        "--loop",
        "--max-frames",
        "13",
    ];
    fs::write(&output, b"keep").unwrap();
    fs::write(&input, HRD).unwrap();
    assert!(pipe(&input, &output, &args).await.is_err());
    assert_eq!(fs::read(&output).unwrap(), b"keep");
    // The delay is ignored on initialization. On subsequent laps make the
    // first picture's removal exactly six ticks after the preceding IDR.
    let mut repeat = HRD.to_vec();
    assert_eq!(&repeat[255..258], &[1, 7, 2]);
    repeat[257] |= 5 << 2;
    // The new PT is consistent with the file grid, but D.3.2 also
    // requires its BP to signal a six-tick increment at the seam.
    fs::write(&input, &repeat).unwrap();
    assert!(pipe(&input, &output, &args).await.is_err());
    assert_eq!(fs::read(&output).unwrap(), b"keep");
    assert_eq!(&repeat[229..231], &[0x80, 0x24]);
    repeat[229..231].copy_from_slice(&[0x81, 0x64]);
    fs::write(&input, &repeat).unwrap();
    pipe(&input, &output, &args).await.unwrap();
    check(
        &fs::read(output).unwrap(),
        &repeat,
        |i| i * 3000,
        &[4, 8, 6, 5, 7, 9, 10, 14, 12, 11, 13, 15, 16],
    );
}

// Two 30 Hz elemental periods per picture; the nine-tick initial output
// delay is 4.5 frames. These six PT edits preserve the VTM decoded planes.
#[tokio::test]
async fn vvc_picture_timing_preserves_subframe_lead_in_the_transport_clock() {
    let mut stream = HRD.to_vec();
    for (i, (first, last, delay)) in [
        (257, 263, 9),
        (620, 624, 15),
        (802, 805, 9),
        (941, 943, 5),
        (1066, 1068, 7),
        (1163, 1165, 9),
    ]
    .into_iter()
    .enumerate()
    {
        // The highest removal delay occupies six leading bits. The last
        // two bytes hold the low output-delay nibble, period count and pad.
        stream[first] = (stream[first] & 3) | ((2 * i as u8).saturating_sub(1) << 2);
        stream[last - 1] = delay << 4;
        stream[last] = 0x18;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("repeated.vvc");
    let output = dir.path().join("out.ts");
    fs::write(&input, &stream).unwrap();
    pipe(
        &input,
        &output,
        &["--in-format", "vvc", "--input-rate", "15"],
    )
    .await
    .unwrap();
    check_clock(
        &fs::read(&output).unwrap(),
        &stream,
        |i| i * 6000,
        &[4, 8, 6, 5, 7, 9],
        3000,
    );
}

// VTM SPS, timing-present at NAL bit 895. The NAL HRD has one valid
// 1,048,576-bit/s schedule with one 1/30-second elemental period per frame.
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
async fn a_late_rtp_incompatible_nal_is_rejected_before_opening_any_sink() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("application.vvc");
    // An application-specific suffix is legal in Annex B. Its NAL type
    // cannot be sent as an RFC 9328 video payload.
    let mut clip = VTM.to_vec();
    clip.extend_from_slice(&[0, 0, 1, 0, (VvcNaluType::Unspec30 as u8) << 3 | 1, 0x80]);
    fs::write(&input, clip).unwrap();
    let args = ["--in-format", "vvc", "--input-rate", "25"];
    pipe(&input, std::path::Path::new("discard"), &args)
        .await
        .unwrap();
    let out = dir.path().join("existing.ts");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    for scheme in ["rtsp", "rtsps"] {
        let url = format!("{scheme}://{}/live/bad", listener.local_addr().unwrap());
        fs::write(&out, b"existing").unwrap();
        let opts = [&args[..], &["--max-frames", "1", "-o", &url]].concat();
        let result = pipe(&input, &out, &opts).await;
        assert!(
            matches!(
                result,
                Err(ClientError::Rtsp(RtspClientError::RtpAdapter(_)))
            ),
            "{scheme}: {result:?}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&out).unwrap(), b"existing");
    }
}

#[tokio::test]
async fn a_late_filler_counts_against_each_destinations_own_frame_limit() {
    use client_utils::errors::ClientUtilsError;
    use media_core::delivery::{DeliveryError, DeliveryPolicy};
    use rtp_adapter::errors::RtpAdapterError;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("filler.vvc");
    let out = dir.path().join("out.ts");
    let mut clip = VTM.to_vec();
    clip.extend_from_slice(&[0, 0, 1, 0, (VvcNaluType::FdNut as u8) << 3 | 1]);
    let start = clip.len();
    clip.resize(
        start + DeliveryPolicy::ordered().limits().max_bytes() - 1,
        0xff,
    );
    clip.push(0x80);
    fs::write(&input, &clip).unwrap();
    let args = [
        "--in-format",
        "vvc",
        "--input-rate",
        "25",
        "--max-frames",
        "1",
    ];
    fs::write(&out, b"existing").unwrap();
    let result = pipe(&input, &out, &args).await;
    assert!(
        matches!(
            result,
            Err(ClientError::ClientUtils(ClientUtilsError::Delivery(
                DeliveryError::FrameTooLarge
            )))
        ),
        "{result:?}"
    );
    assert_eq!(fs::read(&out).unwrap(), b"existing");

    clip.truncate(start + rtp_adapter::engine::MAX_SAMPLE_BYTES);
    clip.push(0x80);
    fs::write(&input, clip).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("rtsp://{}/live/filler", listener.local_addr().unwrap());
    let result = pipe(&input, std::path::Path::new(&url), &args).await;
    assert!(
        matches!(
            result,
            Err(ClientError::Rtsp(RtspClientError::RtpAdapter(
                RtpAdapterError::SampleTooLarge
            )))
        ),
        "{result:?}"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn vvc_annex_b_loops_through_an_rtsp_publication() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("video.266");
    fs::write(&input, VTM).unwrap();
    super::local_ts::verify_rtsp_push(&input, "vvc", &["--input-rate", "25"]).await;
}
