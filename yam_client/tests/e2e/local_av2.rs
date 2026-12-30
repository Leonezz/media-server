//! Raw AV2 input. Check the sample clocks and bytes at the mux boundary.

use std::{fs, io::Cursor, path::Path};

use media_core::{MediaFrame, sample::SamplePayload};
use mp4_adapter::demux::Mp4Demuxer;
use mp4_formats::fourcc::FourCC;

use super::local_ivf::pipe;

const SVT: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
const ORDER: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-order-projection.obu");
const LAYERS: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-ordering.obu");
const TIE: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-tie.obu");
const TIP: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-tip.obu");
const GRAY: &[u8] = include_bytes!("../../../codec/av2/tests/data/gray.obu");
const SLOT_ONE: &[u8] = &[1, 8, 3, 0x30, 0xc8, 0x0c];
const FIXED_25: &[u8] = &[11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0xa4];
const VARIABLE_50: &[u8] = &[11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20];

// DTS, PTS, duration at 90 kHz and the original frame OBUs. The default
// av02 entry moves configuration to av2C and omits the TD and CI.
type Sample<'a> = (u64, i128, u32, &'a [u8]);

async fn check(raw: &[u8], rate: &str, expected: &[Sample<'_>]) {
    verify(raw, rate, &[], expected).await;
}

async fn verify(raw: &[u8], rate: &str, options: &[&str], expected: &[Sample<'_>]) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.obu");
    fs::write(&input, raw).unwrap();
    for ext in ["mp4", "fmp4"] {
        let output = dir.path().join(format!("recording.{ext}"));
        let report = pipe(
            &input,
            &output,
            &[&["--in-format", "av2", "--input-rate", rate][..], options].concat(),
        )
        .await
        .unwrap_or_else(|e| panic!("{ext} at {rate}: {e:?}"));
        assert_eq!(report.frames_forwarded, expected.len() as u64);
        let stats = report.sinks[1].stats.as_ref().unwrap();
        assert_eq!(stats.video_codec.as_deref(), Some("AV2"));
        assert_eq!(stats.video_frames, expected.len() as u64);
        let file = fs::read(&output).unwrap();
        let mut reader = Mp4Demuxer::open(Cursor::new(&file[..]), Default::default()).unwrap();
        assert_eq!(
            reader.boxes().iter().any(|b| b.box_type == FourCC::MOOF),
            ext == "fmp4"
        );
        let mut actual = Vec::new();
        while let Some(item) = reader.next_frame_with_source().unwrap() {
            if let MediaFrame::Video { .. } = item.frame {
                let SamplePayload::Data { clock, span } = item.source.unwrap().payload else {
                    panic!("no physical video sample");
                };
                assert_eq!(clock.timescale.get(), 90_000);
                let start = (reader.boxes()[item.media_box.unwrap()].start + span.offset) as usize;
                actual.push((
                    clock.dts,
                    clock.pts(),
                    clock.duration,
                    &file[start..start + span.size as usize],
                ));
            }
        }
        assert_eq!(actual, expected, "{ext} at {rate}");
    }
}

#[tokio::test]
async fn reordered_pictures_and_a_redisplay_keep_their_own_tu_timestamps() {
    // Two IVF records hold three TUs. In both streams the output order is
    // TU 0, 2, 1. The SEF shows slot 1 just before its own implicit release.
    for last in [&SVT[530..551], SLOT_ONE] {
        let raw = [&SVT[44..286], &SVT[298..530], last].concat();
        check(
            &raw,
            "25",
            &[
                (0, 0, 3600, &SVT[68..286]),
                (3600, 7200, 3600, &SVT[300..530]),
                (7200, 3600, 3600, &last[2..]),
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn reordered_obus_keep_the_fractional_clock_across_file_loops() {
    let raw = [&SVT[44..286], &SVT[298..530], &SVT[530..551]].concat();
    let at = |i: u64| (i * 15_015 + 2) / 4;
    let expected = (0..9_u64)
        .map(|i| {
            let (p, bytes) = match i % 3 {
                0 => (i, &SVT[68..286]),
                1 => (i + 1, &SVT[300..530]),
                _ => (i - 1, &SVT[532..551]),
            };
            (at(i), i128::from(at(p)), (at(i + 1) - at(i)) as u32, bytes)
        })
        .collect::<Vec<_>>();
    verify(
        &raw,
        "24000/1001",
        &["--loop", "--max-frames", "9"],
        &expected,
    )
    .await;
}

#[tokio::test]
async fn eof_releases_the_last_two_pending_pictures_in_reverse_order() {
    // TU 0 contains a hidden key and an overlay. The output order is
    // 0, 3, 2, 4, 1, 7, then 6 and 5 only at complete EOF.
    check(
        ORDER,
        "25",
        &[
            (0, 0, 3600, &ORDER[27..170]),
            (3600, 14400, 3600, &ORDER[172..200]),
            (7200, 7200, 3600, &ORDER[202..231]),
            (10800, 3600, 3600, &ORDER[233..264]),
            (14400, 10800, 3600, &ORDER[266..297]),
            (18000, 25200, 3600, &ORDER[299..332]),
            (21600, 21600, 3600, &ORDER[334..365]),
            (25200, 18000, 3600, &ORDER[367..]),
        ],
    )
    .await;
}

#[tokio::test]
async fn fixed_intervals_follow_the_tu_clock_across_hidden_pictures_and_sparse_layers() {
    // Each present layer in the second TU ends with immediate output after
    // two hidden frames. M1 is either absent or shares M0's clock.
    for end in [187, 220] {
        let raw = [&LAYERS[..42], FIXED_25, &LAYERS[42..end]].concat();
        check(
            &raw,
            "25",
            &[
                (0, 0, 3600, &LAYERS[42..140]),
                (3600, 3600, 3600, &LAYERS[142..end]),
            ],
        )
        .await;
    }
    // Two ticks of 1001/48000 seconds. Repeating an old picture still
    // consumes one full interval at the SEF's own decoding position.
    let ci = &[11, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0xbb, 0x80, 0xa4];
    let repeat = &[1, 8, 3, 0x30, 0xc0, 0x0c];
    let raw = [&GRAY[..24], ci, &GRAY[24..], repeat].concat();
    check(
        &raw,
        "24000/1001",
        &[(0, 0, 3754, &GRAY[24..]), (3754, 3754, 3754, &repeat[2..])],
    )
    .await;
}

#[tokio::test]
async fn layered_redisplays_share_the_sef_temporal_unit_clock() {
    // The two SEFs in TU 2 redisplay different pictures decoded in TU 1.
    let raw = [&LAYERS[..42], FIXED_25, &LAYERS[42..229]].concat();
    let expected = [
        (0, 0, 3600, &LAYERS[42..140]),
        (3600, 3600, 3600, &LAYERS[142..220]),
        (7200, 7200, 3600, &LAYERS[222..229]),
    ];
    check(&LAYERS[..229], "25", &expected).await;
    check(&raw, "25", &expected).await;
}

#[tokio::test]
async fn sparse_layers_keep_distinct_clocks_even_when_order_hints_tie() {
    // M0 and M1 both start at hint 0 in separate TUs. The full AVM
    // output order is 0, 1, 5, 4, 3, 2, with the last three at EOF.
    check(
        &TIE[..258],
        "25",
        &[
            (0, 0, 3600, &TIE[42..143]),
            (3600, 3600, 3600, &TIE[145..166]),
            (7200, 18000, 3600, &TIE[168..224]),
            (10800, 14400, 3600, &TIE[226..243]),
            (14400, 10800, 3600, &TIE[245..251]),
            (18000, 7200, 3600, &TIE[253..258]),
        ],
    )
    .await;
}

// Preserve both AVM tile payloads. Set TU 1's two order hints to 2 and
// signal implicit output for M1, which adds one bit and realigns its header.
fn delayed_pair() -> Vec<u8> {
    let mut raw = TIP[..100].to_vec();
    raw[91] = 0x11;
    raw.extend_from_slice(&[
        0x0d, 0x9c, 0x20, 0xf4, 8, 0xa8, 0x86, 0x90, 0xf8, 0x17, 0x86, 0,
    ]);
    raw.extend_from_slice(&TIP[111..113]);
    raw
}

#[tokio::test]
async fn a_layer_released_at_eof_or_by_the_next_sef_keeps_its_own_tu_time() {
    let pair = delayed_pair();
    let first = (0, 0, 3600, &TIP[42..86]);
    let second = (3600, 3600, 3600, &pair[88..]);
    check(&pair, "25", &[first, second]).await;
    let variable = [&pair[..42], VARIABLE_50, &pair[42..]].concat();
    check(&variable, "25", &[first, second]).await;

    // M1's hint 3 SEF releases the pending picture before showing slot 1.
    // AVM outputs belong to TUs 0, 0, 1, 1, 2.
    let next = [&pair[..], &[1, 8, 4, 0xb0, 0x20, 0xc8, 0x1c]].concat();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("layers.obu");
    fs::write(&input, &next).unwrap();
    let args = ["--in-format", "av2", "--input-rate", "25"];
    let report = pipe(&input, Path::new("discard"), &args).await.unwrap();
    assert_eq!(report.sinks[1].stats.as_ref().unwrap().video_frames, 3);
    check(
        &next,
        "25",
        &[first, second, (7200, 7200, 3600, &next[116..])],
    )
    .await;
}

#[tokio::test]
async fn fixed_rate_reordering_is_inspectable_but_the_mux_must_preserve_the_ci_clock() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("timed.obu");
    let raw = [&SVT[44..68], FIXED_25, &SVT[68..286], &SVT[298..551]].concat();
    fs::write(&input, raw).unwrap();
    let args = ["--in-format", "av2", "--input-rate", "25"];
    let report = pipe(&input, Path::new("discard"), &args).await.unwrap();
    let stats = report.sinks[1].stats.as_ref().unwrap();
    assert_eq!((stats.video_frames, stats.video_pts_regressions), (3, 1));
    let backstep = stats.first_video_pts_regression.unwrap();
    assert_eq!(
        (backstep.previous.pts_ns, backstep.current.pts_ns),
        (80_000_000, 40_000_000)
    );
    assert_eq!(
        (backstep.previous.dts_ns, backstep.current.dts_ns),
        (40_000_000, 80_000_000)
    );
    for ext in ["mp4", "fmp4"] {
        let output = dir.path().join(format!("timed.{ext}"));
        assert!(pipe(&input, &output, &args).await.is_err());
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn temporal_points_use_display_order_including_redisplay_and_leading_frames() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("points.obu");
    let args = ["--in-format", "av2", "--input-rate", "25"];
    let sink = Path::new("discard");
    let point = |t| [5, 0x20, 0x22, 9, t, 0x80];
    // At 50 ticks/s, TU 1 is presented at 4 and the SEF at 2.
    // They display the same reconstructed picture at different times.
    let repeat = |ci: &[u8], last| {
        [
            &SVT[44..68],
            ci,
            &SVT[68..286],
            &SVT[298..300],
            &point(4),
            &SVT[300..530],
            &SLOT_ONE[..2],
            &point(last),
            &SLOT_ONE[2..],
        ]
        .concat()
    };
    for ci in [VARIABLE_50, FIXED_25] {
        fs::write(&input, repeat(ci, 2)).unwrap();
        let report = pipe(&input, sink, &args).await.unwrap();
        assert_eq!(report.frames_forwarded, 3);
        let step = report.sinks[1]
            .stats
            .as_ref()
            .unwrap()
            .first_video_pts_regression
            .unwrap();
        assert_eq!(
            (step.previous.pts_ns, step.current.pts_ns),
            (80_000_000, 40_000_000)
        );
    }
    // The OLK at 4 and its leading frame at 2 both use the prior
    // RAP. The next regular frame at 6 measures 2 ticks from the OLK.
    let src = include_bytes!("../../../codec/av2/tests/data/avm-olk-warm.obu");
    let open = |last| {
        [
            &src[..26],
            VARIABLE_50,
            &src[26..72],
            VARIABLE_50,
            &point(4),
            &src[72..96],
            &point(2),
            &src[96..113],
            &point(last),
            &src[113..],
        ]
        .concat()
    };
    fs::write(&input, open(2)).unwrap();
    assert_eq!(pipe(&input, sink, &args).await.unwrap().frames_forwarded, 4);
    for wrong in [repeat(VARIABLE_50, 4), repeat(&[], 2), open(6)] {
        fs::write(&input, wrong).unwrap();
        let err = pipe(&input, sink, &[&args[..], &["--max-frames", "1"]].concat())
            .await
            .unwrap_err();
        assert!(err.public_message().contains("temporal point"), "{err:?}");
    }
}

#[tokio::test]
async fn hidden_and_cancelled_temporal_points_do_not_request_a_display_clock() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("no-clock.obu");
    let hidden = [&ORDER[..27], &[5, 0x20, 0x22, 9, 3, 0x80], &ORDER[27..170]].concat();
    let cancel = [
        &TIP[..88],
        &[5, 0x20, 0x21, 9, 3, 0x80],
        &[4, 0x20, 0x28, 9, 0x80],
        &TIP[88..],
    ]
    .concat();
    let timed = [&cancel[..42], VARIABLE_50, &cancel[42..]].concat();
    check(
        &timed,
        "25",
        &[
            (0, 0, 3600, &TIP[42..86]),
            (3600, 3600, 3600, &cancel[88..124]),
            (7200, 7200, 3600, &TIP[115..]),
        ],
    )
    .await;
    let timed = [&hidden[..27], VARIABLE_50, &hidden[27..]].concat();
    check(&timed, "25", &[(0, 0, 3600, &hidden[27..])]).await;
    for (data, count) in [(hidden, 1), (cancel, 3)] {
        fs::write(&input, data).unwrap();
        let report = pipe(
            &input,
            Path::new("discard"),
            &["--in-format", "av2", "--input-rate", "25"],
        )
        .await
        .unwrap();
        assert_eq!(report.frames_forwarded, count);
    }
}

#[tokio::test]
async fn preflight_preserves_the_destination_even_with_a_one_frame_limit() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("bad.obu");
    let missing = [&SVT[44..286], SLOT_ONE].concat();
    let truncated = [&SVT[44..286], &SVT[298..550]].concat();
    let no_td = [&SVT[44..286], &SVT[300..530]].concat();
    let no_sequence = [&SVT[44..46], &SVT[68..286]].concat();
    let wrong_rate = [&GRAY[..24], FIXED_25, &GRAY[24..]].concat();
    let pair = delayed_pair();
    // Hint 1 instead of 3 puts the SEF between TU 1's two layers.
    // AVM displays 0, 0, 1, 2, 1. One sample cannot carry two CTS values.
    let split = [&pair[..], &[1, 8, 4, 0xb0, 0x20, 0xc8, 0x0c]].concat();
    let wrong_hint = [&TIP[..100], &pair[100..]].concat(); // M0 hint 1, M1 hint 2
    // §6.16.11. Explicit times of 2 and 3 ticks for the same TU cannot
    // share a clock, even when the underlying pictures are consecutive.
    let points = [
        &pair[..88],
        &[5, 0x20, 0x22, 9, 2, 0x80],
        &pair[88..100],
        &[6, 0xa0, 0x20, 0x22, 9, 3, 0x80],
        &pair[100..],
    ]
    .concat();
    let timed = [&points[..42], VARIABLE_50, &points[42..]].concat();
    for (raw, rate) in [
        (&truncated[..], "25"),
        (&missing[..], "25"), // slot 1 was never populated
        (&no_td[..], "25"),
        (&no_sequence[..], "25"),
        (&SVT[46..286], "25"),  // missing initial TD
        (&LAYERS[..214], "25"), // M1 ends with a hidden picture
        (&split[..], "25"),
        (&wrong_hint[..], "25"),
        (&points[..], "25"),
        (&timed[..], "25"),
        (&wrong_rate[..], "30"),
    ] {
        fs::write(&input, raw).unwrap();
        let args = [
            "--in-format",
            "av2",
            "--input-rate",
            rate,
            "--max-frames",
            "1",
        ];
        // The source must reject these even with no container validator.
        assert!(
            pipe(&input, Path::new("discard"), &args).await.is_err(),
            "discard, {} bytes",
            raw.len()
        );
        for ext in ["mp4", "fmp4"] {
            let output = dir.path().join(format!("existing.{ext}"));
            fs::write(&output, b"existing").unwrap();
            assert!(
                pipe(&input, &output, &args).await.is_err(),
                "{ext}, {} bytes",
                raw.len()
            );
            assert_eq!(fs::read(&output).unwrap(), b"existing");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layered_obus_reach_http_fmp4_hls_and_dash_via_cmaf() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("layers.obu");
    let body = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    fs::write(&input, body.repeat(24)).unwrap();
    super::local_ivf::verify_cmaf_routes(
        &input,
        "av2",
        ["--input-rate", "10"],
        [&body[..168], &body[168..278], &body[278..]],
    )
    .await;
}
