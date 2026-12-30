use std::{fs, io::Cursor, path::Path, time::Duration};

use bytes::Bytes;
use clap::Parser;
use codec_common::video::VideoFrameUnit;
use ivf_formats::{IvfFrame, IvfHeader};
use media_core::{MediaFrame, sample::SamplePayload};
use mp4_adapter::demux::{Av2AnnexBExtractor, Mp4Demuxer};
use mp4_formats::{boxes::moov::MovieInventory, fourcc::FourCC};
use tokio::time::timeout;
use wire_codec::{ByteReader, WireDecode, WireEncode};
use yam_client::{
    cli::{ClientCli, Command},
    commands,
    errors::ClientResult,
    pipeline::PipelineReport,
};

const TILES: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-tiles.ivf");
const GROUPS: &[u8] = include_bytes!("../../../codec/av2/tests/data/avm-tile-groups.ivf");
const TEN_BIT: &[u8] = include_bytes!("../../../codec/av2/tests/data/ten-bit.ivf");
const CLOCK: &[&str] = &["--in-format", "ivf", "--ivf-pts-as-dts", "4"];

fn unpack(data: &[u8]) -> (IvfHeader, Vec<IvfFrame>) {
    let mut input = ByteReader::from_slice(data);
    let header = IvfHeader::decode(&mut input).unwrap();
    let mut frames = Vec::new();
    while !input.is_empty() {
        frames.push(IvfFrame::decode(&mut input).unwrap());
    }
    (header, frames)
}

fn pack(header: &IvfHeader, frames: &[IvfFrame]) -> Vec<u8> {
    let mut out = header.encode_to_vec().unwrap();
    for frame in frames {
        out.extend(frame.encode_to_vec().unwrap());
    }
    out
}

pub(super) fn key_sequence(count: u32) -> Vec<u8> {
    let (mut header, records) = unpack(TILES);
    header.timebase_denominator = 10;
    header.frame_count = count;
    let keys = (0..count)
        .map(|i| IvfFrame {
            timestamp: u64::from(i),
            payload: records[0].payload.clone(),
        })
        .collect::<Vec<_>>();
    pack(&header, &keys)
}

pub(super) fn fractional_keys(count: u32) -> Vec<u8> {
    use codec_av2::obu::{Av2Obu, Av2ObuHeader, Av2ObuType};

    // AV2 §6.4.12. Two display ticks of 1001/48000 s per picture.
    let ci = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::ContentInterpretation),
        Bytes::from_static(&[4, 0, 0, 3, 0xe9, 0, 0, 0xbb, 0x80, 0xa4]),
    )
    .unwrap();
    let (mut header, frames) = unpack(include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf"));
    let mut reader = ByteReader::from_slice(&frames[0].payload);
    let mut payload = Vec::new();
    while !reader.is_empty() {
        let obu = Av2Obu::decode(&mut reader).unwrap();
        payload.extend(obu.encode_to_vec().unwrap());
        if obu.sequence_header().is_some() {
            payload.extend(ci.encode_to_vec().unwrap());
        }
    }
    let payload = Bytes::from(payload);
    header.frame_count = count;
    header.timebase_numerator = 1;
    header.timebase_denominator = 72_000;
    let keys = (0..count)
        .map(|i| IvfFrame {
            timestamp: 8 + u64::from(i) * 3003,
            payload: payload.clone(),
        })
        .collect::<Vec<_>>();
    pack(&header, &keys)
}

pub(super) async fn pipe(
    input: &Path,
    output: &Path,
    options: &[&str],
) -> ClientResult<PipelineReport> {
    let cli = ClientCli::try_parse_from(
        [
            "yam_client",
            "pipe",
            "-i",
            input.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
            "-o",
            "stats",
            "--pace",
            "asap",
        ]
        .into_iter()
        .chain(options.iter().copied()),
    )
    .unwrap();
    let Command::Pipe(args) = cli.command else {
        unreachable!()
    };
    commands::pipe::execute(cli.global, args).await
}

// Read the real stsd and mdat extents, including all initialization data.
// A fresh extractor and decoder must work without the input assembler.
fn extract(path: &Path) -> Vec<((u64, u64), Bytes)> {
    let data = Bytes::from(fs::read(path).unwrap());
    let mut demux = Mp4Demuxer::open(Cursor::new(data.clone()), Default::default()).unwrap();
    let location = demux
        .boxes()
        .iter()
        .find(|b| b.box_type == FourCC::MOOV)
        .unwrap();
    let moov = data.slice(location.payload_start as usize..location.end as usize);
    let inventory = MovieInventory::read(moov.clone()).unwrap();
    let entry = &inventory.tracks[0].entries[0];
    let mut reader = Av2AnnexBExtractor::decode_exact(moov.slice(entry.range.clone())).unwrap();
    let mut pictures = Vec::new();
    let mut config = None;
    while let Some(item) = demux.next_frame_with_source().unwrap() {
        match item.frame {
            MediaFrame::Metadata { .. } => {}
            MediaFrame::VideoConfig { .. } => config = Some(item.frame),
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Av2 { .. },
            } => {
                let time = frame_info.timestamp;
                assert_eq!(time.pts(), time.dts());
                let SamplePayload::Data { span, clock } = item.source.unwrap().payload else {
                    unreachable!()
                };
                let at = demux.boxes()[item.media_box.unwrap()].start + span.offset;
                let raw = data.slice(at as usize..at as usize + span.size as usize);
                let payload = reader
                    .extract_sample(config.as_ref().unwrap(), at, clock, raw)
                    .unwrap();
                pictures.push((
                    (time.dts(), time.decode_duration_ns().unwrap().get()),
                    payload,
                ));
            }
            _ => panic!("unexpected media"),
        }
    }
    pictures
}

fn times(path: &Path) -> Vec<(u64, u64)> {
    extract(path).into_iter().map(|(time, _)| time).collect()
}

// Inspect the actual stts/trun ticks and stsd slots, without first rounding
// them to the nanosecond timestamps exposed by the delivery pipeline.
fn sample_table(path: &Path) -> Vec<(u32, u64, u32)> {
    let mut reader = Mp4Demuxer::open(fs::File::open(path).unwrap(), Default::default()).unwrap();
    let mut records = Vec::new();
    while let Some(item) = reader.next_frame_with_source().unwrap() {
        if matches!(item.frame, MediaFrame::Video { .. }) {
            let source = item.source.unwrap();
            let SamplePayload::Data { clock, .. } = source.payload else {
                unreachable!()
            };
            assert_eq!(clock.timescale.get(), 90_000);
            assert_eq!(clock.composition_offset, 0);
            records.push((source.description_index, clock.dts, clock.duration));
        }
    }
    records
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layered_ivf_published_as_cmaf_reaches_all_three_mp4_playback_routes() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("layers.ivf");
    let body = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    let units = [&body[..168], &body[168..278], &body[278..]];
    let (mut header, _) = unpack(TILES);
    header.width = 64;
    header.height = 64;
    header.frame_count = 72;
    header.timebase_numerator = 1;
    header.timebase_denominator = 10;
    let records = units
        .into_iter()
        .cycle()
        .take(header.frame_count as usize)
        .enumerate()
        .map(|(i, payload)| IvfFrame {
            timestamp: i as u64,
            payload: Bytes::from_static(payload),
        })
        .collect::<Vec<_>>();
    fs::write(&input, pack(&header, &records)).unwrap();
    verify_cmaf_routes(&input, "ivf", ["--ivf-pts-as-dts", "1"], units).await;
}

pub(super) async fn verify_cmaf_routes(
    input: &Path,
    source: &str,
    clock: [&str; 2],
    units: [&[u8]; 3],
) {
    let dir = tempfile::tempdir().unwrap();
    let server = super::TestServer::start().await;
    let base = server.http_base();
    let ingest = format!("{base}/cmaf/v1/live/layers");
    let cli = ClientCli::try_parse_from([
        "yam_client",
        "push",
        &ingest,
        "--protocol",
        "cmaf",
        "--source",
        source,
        "--input",
        input.to_str().unwrap(),
        clock[0],
        clock[1],
    ])
    .unwrap();
    let Command::Push(push) = cli.command else {
        unreachable!()
    };
    let publish = commands::push::execute(cli.global, push);
    let pull = async |protocol: &str, route: &str| {
        let path = dir.path().join(format!("{protocol}.mp4"));
        let source = format!("{base}/{route}");
        let cli = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            &source,
            "--protocol",
            protocol,
            "--max-frames",
            "3",
            "-o",
            path.to_str().unwrap(),
        ])
        .unwrap();
        let Command::Pull(args) = cli.command else {
            unreachable!()
        };
        commands::pull::execute(cli.global, *args)
            .await
            .unwrap_or_else(|e| panic!("{protocol}: {e:?}"));
        let samples = extract(&path);
        assert_eq!(samples.len(), 3, "{protocol}");
        for (i, ((dts, duration), bytes)) in samples.into_iter().enumerate() {
            assert_eq!(dts, i as u64 * 100_000_000, "{protocol}");
            assert_eq!(duration, 100_000_000, "{protocol}");
            assert_eq!(bytes.as_ref(), units[i], "{protocol}");
        }
    };
    let play = async {
        server.wait_stream_active("layers").await;
        tokio::join!(
            pull("httpfmp4", "fmp4/v1/live/layers.mp4"),
            pull("hls", "hls/v1/live/layers/master.m3u8"),
            pull("dash", "dash/v1/live/layers/manifest.mpd"),
        );
    };
    timeout(Duration::from_secs(15), async {
        tokio::pin!(publish);
        tokio::select! {
            result = &mut publish => panic!("upload ended before playback: {:?}", result.err()),
            () = play => {}
        }
        publish.await.unwrap();
    })
    .await
    .unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn layered_ivf_preserves_tu_boundaries_when_layers_move_between_samples() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("layered.ivf");
    let options = ["--in-format", "ivf", "--ivf-pts-as-dts", "1"];
    let (mut header, _) = unpack(TILES);
    header.width = 64;
    header.height = 64;
    header.frame_count = 3;
    header.timebase_numerator = 1;
    header.timebase_denominator = 25;
    let body = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    // In the sparse case move M1 to the next TU, update its presentation
    // hint, then advance M0 independently. Both layers use the same SH.
    let mut upper = [&body[..2], &body[85..168]].concat();
    upper[6] |= 8;
    let ci = [11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0xa4];
    for (first, second, last) in [
        (&body[..168], &body[168..278], &body[278..]),
        (&body[..85], &upper[..], &body[168..204]),
    ] {
        let mut records = [
            IvfFrame {
                timestamp: 0,
                payload: [&first[..42], &ci, &first[42..]].concat().into(),
            },
            IvfFrame {
                timestamp: 1,
                payload: Bytes::copy_from_slice(second),
            },
            IvfFrame {
                timestamp: 2,
                payload: Bytes::copy_from_slice(last),
            },
        ];
        fs::write(&input, pack(&header, &records)).unwrap();
        for ext in ["mp4", "m4s"] {
            let output = dir.path().join(format!("{}.{ext}", first.len()));
            pipe(&input, &output, &options).await.unwrap();
            assert_eq!(
                sample_table(&output),
                [(1, 0, 3600), (1, 3600, 3600), (1, 7200, 3600)]
            );
            for ((_, payload), expected) in extract(&output).into_iter().zip([first, second, last])
            {
                assert_eq!(payload.as_ref(), expected);
            }
        }
        records[2].timestamp += 1;
        fs::write(&input, pack(&header, &records)).unwrap();
        let output = dir.path().join("late.mp4");
        let error = pipe(&input, &output, &options).await.unwrap_err();
        assert!(
            error.public_message().contains("equal_picture_interval"),
            "{error}"
        );
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn ivf_origin_does_not_change_the_rounding_of_mp4_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("phase.ivf");
    let options = ["--in-format", "ivf", "--ivf-pts-as-dts", "1"];
    for (bytes, n, d, expected) in [
        (
            TILES,
            1001,
            24_000,
            &[(1, 0, 3754), (1, 3754, 3754), (1, 7508, 3753)][..],
        ),
        (TEN_BIT, 1, 180_000, &[(1, 0, 1)][..]),
    ] {
        let (mut header, mut frames) = unpack(bytes);
        header.timebase_numerator = n;
        header.timebase_denominator = d;
        for shift in 0..=2 {
            for (i, frame) in frames.iter_mut().enumerate() {
                frame.timestamp = shift + i as u64;
            }
            fs::write(&input, pack(&header, &frames)).unwrap();
            for ext in ["mp4", "m4s"] {
                let file = dir.path().join(format!("{d}-{shift}.{ext}"));
                pipe(&input, &file, &options).await.unwrap();
                assert_eq!(sample_table(&file), expected);
            }
        }
    }
}

#[tokio::test]
async fn ivf_loop_checks_every_reachable_phase_before_starting_any_sink() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("repeat.ivf");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "http://{}/cmaf/v1/live/input",
        listener.local_addr().unwrap()
    );
    for (sample, rate, pts, tail) in [
        (TEN_BIT, 150_000, &[0][..], "1"),
        (TILES, 1_000_000, &[0, 33_333, 66_666][..], "7"),
    ] {
        let (mut header, mut frames) = unpack(sample);
        header.timebase_denominator = rate;
        header.timebase_numerator = 1;
        for (frame, &timestamp) in frames.iter_mut().zip(pts) {
            frame.timestamp = timestamp;
        }
        fs::write(&input, pack(&header, &frames)).unwrap();
        let options = [
            "--in-format",
            "ivf",
            "--ivf-pts-as-dts",
            tail,
            "--loop",
            "--max-frames",
            "1",
        ];
        for ext in ["mp4", "m4s"] {
            let file = dir.path().join(format!("out.{ext}"));
            fs::write(&file, b"existing").unwrap();
            assert!(pipe(&input, &file, &options).await.is_err());
            assert_eq!(fs::read(&file).unwrap(), b"existing");
        }
        let options = [&options[..], &["--out-protocol", "cmaf"]].concat();
        assert!(pipe(&input, Path::new(&url), &options).await.is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    // A 3½-tick cycle visits only two phases. Its ¾-tick step is safe at both.
    let (mut header, mut records) = unpack(TILES);
    header.timebase_numerator = 1;
    header.timebase_denominator = 360_000;
    for (frame, pts) in records.iter_mut().zip([0, 5, 8]) {
        frame.timestamp = pts;
    }
    fs::write(&input, pack(&header, &records)).unwrap();
    for ext in ["mp4", "m4s"] {
        let file = dir.path().join(format!("safe.{ext}"));
        pipe(
            &input,
            &file,
            &[
                "--in-format",
                "ivf",
                "--ivf-pts-as-dts",
                "6",
                "--loop",
                "--max-frames",
                "6",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            sample_table(&file),
            [
                (1, 0, 1),
                (1, 1, 1),
                (1, 2, 2),
                (1, 4, 1),
                (1, 5, 1),
                (1, 6, 1)
            ]
        );
    }
}

#[tokio::test]
async fn wide_ivf_ticks_are_limited_by_the_destination_clock() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("wide.ivf");
    let (mut header, mut frames) = unpack(TEN_BIT);
    header.timebase_numerator = 1;
    header.timebase_denominator = 2_000_000_000;
    // The final boundary can exceed the on-wire u64 even in the first
    // pass. The timestamp in nanoseconds and every sample_delta still fit.
    for (first, tail) in [
        (u64::MAX, 33_333_333_u64),
        (u64::MAX - 33_333_333, 33_333_333),
        (0, 95_443_717_666_666), // the longest representable whole-ns duration
    ] {
        frames[0].timestamp = first;
        fs::write(&input, pack(&header, &frames)).unwrap();
        let length = tail.to_string();
        let opts = [
            "--in-format",
            "ivf",
            "--ivf-pts-as-dts",
            &length,
            "--loop",
            "--max-frames",
            "3",
        ];
        let tick =
            |i: u128| ((i * u128::from(tail) * 90_000 + 1_000_000_000) / 2_000_000_000) as u64;
        let expected: Vec<_> = (0..3)
            .map(|i| (1, tick(i), (tick(i + 1) - tick(i)) as u32))
            .collect();
        pipe(&input, Path::new("discard"), &opts).await.unwrap();
        for ext in ["mp4", "m4s"] {
            let output = dir.path().join(format!("wide.{ext}"));
            pipe(&input, &output, &opts).await.unwrap();
            assert_eq!(sample_table(&output), expected);
        }
    }
}

#[tokio::test]
async fn a_half_tick_boundary_can_advance_the_mp4_clock_when_absolute_nanos_collapse() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("half-tick.ivf");
    let (mut header, mut frames) = unpack(&key_sequence(2));
    header.timebase_numerator = 1;
    header.timebase_denominator = 1_800_000_000;
    frames[1].timestamp = 29_999;
    fs::write(&input, pack(&header, &frames)).unwrap();
    let opts = ["--in-format", "ivf", "--ivf-pts-as-dts", "1"];
    // Both 29,999 and 30,000 truncate to 16,666 ns. Only the latter
    // rounds to two ticks at 90 kHz. The next loop loses this step.
    assert!(pipe(&input, Path::new("discard"), &opts).await.is_err());
    for ext in ["mp4", "m4s"] {
        let output = dir.path().join(format!("half-tick.{ext}"));
        pipe(&input, &output, &opts).await.unwrap();
        assert_eq!(sample_table(&output), [(1, 0, 1), (1, 1, 1)]);
        let looping = [&opts[..], &["--loop", "--max-frames", "1"]].concat();
        let invalid = dir.path().join(format!("loop.{ext}"));
        assert!(pipe(&input, &invalid, &looping).await.is_err());
        assert!(!invalid.exists());
    }
}

#[tokio::test]
async fn inspection_checks_subnanosecond_steps_at_every_reachable_loop_phase() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("phase.ivf");
    let (mut header, mut frames) = unpack(&key_sequence(2));
    header.timebase_numerator = 1;
    let opts = ["--in-format", "ivf", "--ivf-pts-as-dts", "1"];
    let sink = Path::new("discard");
    for (rate, pts, safe) in [(1_200_000_000, 3, true), (1_500_000_000, 4, false)] {
        header.timebase_denominator = rate;
        frames[1].timestamp = pts;
        fs::write(&input, pack(&header, &frames)).unwrap();
        pipe(&input, sink, &opts).await.unwrap();
        // The first pass is valid for both. In the second case the next
        // pass would truncate its last record to zero. Reject up front.
        let run = [
            &opts[..],
            &["--loop", "--max-frames", if safe { "13" } else { "1" }],
        ]
        .concat();
        let result = pipe(&input, sink, &run).await;
        if safe {
            assert_eq!(result.unwrap().frames_forwarded, 13);
        } else {
            assert!(
                result
                    .unwrap_err()
                    .public_message()
                    .contains("collapses to zero")
            );
        }
    }
}

#[tokio::test]
async fn one_ivf_pts_cannot_override_two_distinct_layer_presentation_times() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("temporal-points.ivf");
    let (mut header, _) = unpack(TILES);
    header.width = 64;
    header.height = 64;
    header.frame_count = 2;
    header.timebase_numerator = 1;
    header.timebase_denominator = 25;
    let body = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    // §6.16.11. At 50 ticks/s the two immediate outputs in TU 1
    // request 40 and 60 ms. The IVF frame has only one timestamp.
    let variable = [11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20];
    let records = [
        IvfFrame {
            timestamp: 0,
            payload: [&body[..42], &variable, &body[42..86]].concat().into(),
        },
        IvfFrame {
            timestamp: 1,
            payload: [
                &body[86..88],
                &[5, 0x20, 0x22, 9, 2, 0x80],
                &body[88..100],
                &[6, 0xa0, 0x20, 0x22, 9, 3, 0x80],
                &body[100..113],
            ]
            .concat()
            .into(),
        },
    ];
    fs::write(&input, pack(&header, &records)).unwrap();
    let options = [
        "--in-format",
        "ivf",
        "--ivf-pts-as-dts",
        "1",
        "--max-frames",
        "1",
    ];
    for output in [
        "discard".into(),
        dir.path().join("clip.mp4"),
        dir.path().join("clip.m4s"),
    ] {
        let err = pipe(&input, &output, &options).await.unwrap_err();
        assert!(err.public_message().contains("temporal point"), "{err:?}");
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn temporal_points_measure_exact_ivf_ticks_from_the_active_rap() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("points.ivf");
    let sink = Path::new("discard");
    let (mut header, _) = unpack(TILES);
    header.width = 64;
    header.height = 64;
    header.frame_count = 2;
    header.timebase_numerator = 1;
    header.timebase_denominator = 100;
    let body = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let ci = [11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20];
    let point = |ticks| [6, 0xa0, 0x20, 0x22, 9, ticks, 0x80];
    let records = |initial: Option<u8>, next| {
        let (m0, m1) = match initial {
            Some(t) => (vec![5, 0x20, 0x22, 9, 0, 0x80], point(t).to_vec()),
            None => (vec![], vec![]),
        };
        pack(
            &header,
            &[
                IvfFrame {
                    timestamp: 42,
                    payload: [&body[..42], &ci, &m0, &body[42..74], &m1, &body[74..86]]
                        .concat()
                        .into(),
                },
                // Only M1 declares a time. 2 display ticks = 4 IVF ticks.
                IvfFrame {
                    timestamp: next,
                    payload: [&body[86..100], &point(2), &body[100..113]].concat().into(),
                },
            ],
        )
    };
    let looping = [CLOCK, &["--loop", "--max-frames", "4"]].concat();
    for initial in [None, Some(0)] {
        fs::write(&input, records(initial, 46)).unwrap();
        assert_eq!(pipe(&input, sink, CLOCK).await.unwrap().frames_forwarded, 2);
        let replay = pipe(&input, sink, &looping).await;
        if initial.is_none() {
            assert_eq!(replay.unwrap().frames_forwarded, 4);
        } else {
            // The second pass no longer starts at the first presentation.
            assert!(
                replay
                    .unwrap_err()
                    .public_message()
                    .contains("temporal point")
            );
        }
    }
    for bad in [records(Some(1), 46), records(None, 47)] {
        fs::write(&input, bad).unwrap();
        let err = pipe(&input, sink, CLOCK).await.unwrap_err();
        assert!(err.public_message().contains("temporal point"), "{err:?}");
    }
}

#[tokio::test]
async fn operating_point_decoder_models_cannot_be_retimed_even_without_ci() {
    use codec_av2::obu::Av2Obu;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("model.ivf");
    let (mut header, frames) = unpack(include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf"));
    header.frame_count = 1;
    let mut key = frames[0].clone();
    let td = Av2Obu::decode(&mut ByteReader::from_slice(&key.payload))
        .unwrap()
        .encoded_len();
    // §6.10.5. An OPS with a decoder model for its only operating point.
    let ops = [0x0a, 0x48, 9, 0, 0, 4, 0x94, 0x90, 8, 0x80, 0x40];
    key.payload = [&key.payload[..td], &ops, &key.payload[td..]]
        .concat()
        .into();
    fs::write(&input, pack(&header, &[key])).unwrap();
    for output in [
        "discard".into(),
        dir.path().join("a.mp4"),
        dir.path().join("a.m4s"),
    ] {
        let error = pipe(&input, &output, CLOCK).await.unwrap_err();
        assert!(error.public_message().contains("decoder model"));
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn fixed_interval_applies_to_the_loop_seam_and_not_to_the_end_of_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("fixed.ivf");
    fs::write(&input, fractional_keys(3)).unwrap();
    let short = ["--in-format", "ivf", "--ivf-pts-as-dts", "1224"];
    let looping = ["--loop", "--max-frames", "13"];
    for ext in ["mp4", "m4s"] {
        let path = dir.path().join(format!("timed.{ext}"));
        pipe(&input, &path, &short).await.unwrap();
        let expected = [(1, 0, 3754), (1, 3754, 3754), (1, 7508, 1530)];
        assert_eq!(sample_table(&path), expected);
        let invalid = [&short[..], &looping].concat();
        let err = pipe(&input, &path, &invalid).await.unwrap_err();
        assert!(err.public_message().contains("equal_picture_interval"));
        assert_eq!(sample_table(&path), expected);
        let mut valid = invalid;
        valid[3] = "3003";
        pipe(&input, &path, &valid).await.unwrap();
        let tick = |i: u64| (i * 15_015 + 2) / 4;
        let expected: Vec<_> = (0..13)
            .map(|i| (1, tick(i), (tick(i + 1) - tick(i)) as u32))
            .collect();
        assert_eq!(sample_table(&path), expected);
    }
}

#[tokio::test]
async fn oversized_late_ivf_frame_fails_before_any_recording_or_upload() {
    use client_utils::errors::ClientUtilsError;
    use codec_av2::obu::{Av2Obu, Av2ObuHeader, Av2ObuType};
    use media_core::delivery::{DeliveryError, DeliveryPolicy};
    use yam_client::errors::ClientError;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("large.ivf");
    let (header, mut frames) = unpack(TILES);
    let mut padding = vec![0; DeliveryPolicy::ordered().limits().max_bytes()];
    *padding.last_mut().unwrap() = 0x80;
    let padding = Av2Obu::try_new(Av2ObuHeader::new(Av2ObuType::Padding), padding.into()).unwrap();
    let last = frames.last_mut().unwrap();
    let mut payload = last.payload.to_vec();
    payload.extend(padding.encode_to_vec().unwrap());
    last.payload = payload.into();
    fs::write(&input, pack(&header, &frames)).unwrap();
    pipe(&input, Path::new("discard"), CLOCK).await.unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "http://{}/cmaf/v1/live/large",
        listener.local_addr().unwrap()
    );
    let mixed = [CLOCK, &["-o", &url, "--out-protocol", "cmaf"]].concat();
    for (ext, options) in [("mp4", CLOCK), ("m4s", CLOCK), ("mp4", &mixed)] {
        let file = dir.path().join(format!("out.{ext}"));
        fs::write(&file, b"existing").unwrap();
        let result = pipe(&input, &file, options).await;
        assert!(
            matches!(
                result,
                Err(ClientError::ClientUtils(ClientUtilsError::Delivery(
                    DeliveryError::FrameTooLarge
                )))
            ),
            "{result:?}"
        );
        assert_eq!(fs::read(file).unwrap(), b"existing");
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn ivf_only_freezes_the_sequence_for_fragmented_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("switch.ivf");
    let file = dir.path().join("switch.mp4");
    let (mut header, a) = unpack(TEN_BIT);
    let (_, b) = unpack(include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf"));
    header.frame_count = 3;
    header.timebase_numerator = 1;
    header.timebase_denominator = 30;
    let frames = [a[0].clone(), b[0].clone(), a[0].clone()];
    let frames: Vec<_> = frames
        .into_iter()
        .enumerate()
        .map(|(i, mut f)| {
            f.timestamp = i as u64;
            f
        })
        .collect();
    fs::write(&input, pack(&header, &frames)).unwrap();
    let options = ["--in-format", "ivf", "--ivf-pts-as-dts", "1"];
    pipe(&input, &file, &options).await.unwrap();
    assert_eq!(
        sample_table(&file),
        [(1, 0, 3000), (2, 3000, 3000), (1, 6000, 3000)]
    );
    assert_eq!(
        pipe(&input, Path::new("discard"), &options)
            .await
            .unwrap()
            .frames_forwarded,
        3
    );
    let fragmented = dir.path().join("out.m4s");
    let mixed = [&options[..], &["-o", fragmented.to_str().unwrap()]].concat();
    fs::write(&file, b"existing").unwrap();
    assert!(pipe(&input, &file, &mixed).await.is_err());
    assert_eq!(fs::read(&file).unwrap(), b"existing");
    assert!(!fragmented.exists());
}

#[tokio::test]
async fn vfr_clocks_and_explicit_tail_survive_both_recordings() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("explicit.bin");
    let mp4 = dir.path().join("out.mp4");
    let fmp4 = dir.path().join("out.m4s");
    let (mut header, mut records) = unpack(TILES);
    // Neither the usual header size nor a known frame count is required.
    header.extension = Bytes::from(records[0].encode_to_vec().unwrap());
    header.frame_count = 0;
    header.timebase_numerator = 1001;
    header.timebase_denominator = 30_000;
    for (frame, pts) in records.iter_mut().zip([0, 2, 5]) {
        frame.timestamp = pts;
    }
    let data = pack(&header, &records);
    fs::write(&input, &data).unwrap();
    let options = [CLOCK, &["-o", fmp4.to_str().unwrap()]].concat();
    let report = pipe(&input, &mp4, &options).await.unwrap();
    assert_eq!(report.source.kind, "ivf");
    assert_eq!(report.source.bytes_received, Some(data.len() as u64));
    assert_eq!(report.frames_forwarded, 3);
    assert_eq!(report.source.frames_emitted, 3);
    for sink in &report.sinks {
        assert_eq!(sink.frames_consumed, 3);
    }
    let stats = report.sinks[1].stats.as_ref().unwrap();
    assert_eq!(stats.video_codec.as_deref(), Some("AV2"));
    assert_eq!((stats.video_frames, stats.audio_frames), (3, 0));
    for file in [&mp4, &fmp4] {
        assert_eq!(
            times(file),
            [
                (0, 66_733_333),
                (66_733_333, 100_100_000),
                (166_833_333, 133_466_667)
            ]
        );
    }
}

#[tokio::test]
async fn loop_and_early_stop_drain_the_last_accepted_picture() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.ivf");
    let output = dir.path().join("loop.mp4");
    fs::write(&input, GROUPS).unwrap();
    let options = [CLOCK, &["--loop", "--max-frames", "5"]].concat();
    let report = timeout(Duration::from_secs(3), pipe(&input, &output, &options))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.frames_forwarded, 5);
    assert_eq!(
        times(&output),
        [
            (0, 33_333_333),
            (33_333_333, 33_333_333),
            (66_666_666, 133_333_334),
            (200_000_000, 33_333_333),
            (233_333_333, 33_333_333)
        ]
    );
    fs::write(&input, TEN_BIT).unwrap();
    let one = dir.path().join("single.m4s");
    pipe(&input, &one, CLOCK).await.unwrap();
    assert_eq!(times(&one), [(0, 133_333_333)]);
}

#[tokio::test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
async fn avm_pixels_match_after_a_fresh_recording_and_extract() {
    fn pixels(path: &Path, depth: &str) -> Vec<u8> {
        let result = std::process::Command::new("avmdec")
            .args([
                "--codec=av2",
                "--i420",
                "--rawvideo",
                "--threads=1",
                &format!("--output-bit-depth={depth}"),
                "-o",
                "-",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    for (source, depth) in [(TILES, "8"), (GROUPS, "8"), (TEN_BIT, "10")] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.ivf");
        let replay = dir.path().join("extracted.ivf");
        fs::write(&input, source).unwrap();
        let (header, mut frames) = unpack(source);
        let expected = pixels(&input, depth);
        let samples = usize::from(header.width) * usize::from(header.height) * 3 / 2 * frames.len();
        assert_eq!(expected.len(), samples * if depth == "10" { 2 } else { 1 });
        for name in ["out.mp4", "out.m4s"] {
            let recording = dir.path().join(name);
            pipe(&input, &recording, CLOCK).await.unwrap();
            let extracted = extract(&recording);
            assert_eq!(extracted.len(), frames.len());
            for (frame, (_, payload)) in frames.iter_mut().zip(extracted) {
                frame.payload = payload;
            }
            fs::write(&replay, pack(&header, &frames)).unwrap();
            assert!(pixels(&replay, depth) == expected);
        }
    }
}

#[tokio::test]
async fn invalid_sources_cannot_publish_a_prefix_or_replace_a_recording() {
    use codec_av2::obu::Av2Obu;

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("bad.ivf");
    let output = dir.path().join("out.mp4");
    let original = b"existing recording";
    fs::write(&output, original).unwrap();
    let (header, frames) = unpack(TILES);
    let mut bad = vec![
        TILES[..20].to_vec(),
        TILES[..TILES.len() - 1].to_vec(),
        pack(&header, &frames[..2]),
        [TILES, &[0; 1]].concat(),
        [TILES, &[0; ivf_formats::IVF_FRAME_HEADER_LEN]].concat(),
        [TILES, &[u8::MAX; ivf_formats::IVF_FRAME_HEADER_LEN]].concat(),
        include_bytes!("../../../codec/av2/tests/data/reordered.ivf").to_vec(),
        include_bytes!("../../../codec/av2/tests/data/reordered-ten-bit.ivf").to_vec(),
        include_bytes!("../../../codec/av2/tests/data/avm-overlay.ivf").to_vec(),
        include_bytes!("../../../codec/av2/tests/data/wide.ivf").to_vec(),
    ];
    for modified in [
        IvfHeader {
            version: 1,
            ..header.clone()
        },
        IvfHeader {
            reserved: 1,
            ..header.clone()
        },
        IvfHeader {
            fourcc: *b"AV01",
            ..header.clone()
        },
        IvfHeader {
            width: header.width - 1,
            ..header.clone()
        },
        IvfHeader {
            timebase_numerator: 0,
            ..header.clone()
        },
        IvfHeader {
            timebase_denominator: 0,
            ..header.clone()
        },
        IvfHeader {
            timebase_denominator: 1_000_000,
            ..header.clone()
        },
        IvfHeader {
            timebase_denominator: u32::MAX,
            ..header.clone()
        },
        IvfHeader {
            frame_count: 2,
            ..header.clone()
        },
    ] {
        bad.push(pack(&modified, &frames));
    }
    let mut extended = IvfHeader {
        extension: Bytes::from_static(b"future"),
        ..header.clone()
    }
    .encode_to_vec()
    .unwrap();
    extended.pop();
    bad.push(extended);
    for pts in [0, 1, u64::MAX] {
        let mut records = frames.clone();
        records[2].timestamp = pts;
        bad.push(pack(&header, &records));
    }
    // Even a valid prefix of a record is not a frame if its final OBU
    // is truncated. Nor can a record imply a delimiter.
    let mut records = frames.clone();
    let delimiter = Av2Obu::decode(&mut ByteReader::from_slice(&records[2].payload))
        .unwrap()
        .encoded_len();
    for payload in [
        records[2].payload.slice(delimiter..),
        records[2].payload.slice(..delimiter),
        records[2].payload.slice(..records[2].payload.len() - 1),
    ] {
        records[2].payload = payload;
        bad.push(pack(&header, &records));
    }
    let (header, frames) = unpack(TEN_BIT);
    bad.push(pack(
        &IvfHeader {
            timebase_denominator: 1_000_000,
            ..header
        },
        &frames,
    ));
    for (i, data) in bad.into_iter().enumerate() {
        fs::write(&input, data).unwrap();
        // A caller limiting output to a single frame cannot bypass the
        // whole-file check or hide corrupt data after a valid first frame.
        let options = [CLOCK, &["--max-frames", "1"]].concat();
        assert!(pipe(&input, &output, &options).await.is_err(), "case {i}");
        assert_eq!(fs::read(&output).unwrap(), original);
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "http://{}/cmaf/v1/live/no-prefix",
        listener.local_addr().unwrap()
    );
    fs::write(&input, [TILES, &[0]].concat()).unwrap();
    let error = pipe(
        &input,
        Path::new(&url),
        &[CLOCK, &["--out-protocol", "cmaf"]].concat(),
    )
    .await
    .unwrap_err();
    assert!(error.public_message().contains("trailing bytes"));
    // SVT-AV2 key with seq_profile_idc=5 (reserved). See the independent
    // sample in adapters/mp4/tests/adapter_tests/av2.rs. A CMAF track
    // cannot announce this sequence even if regular file syntax accepts it.
    let (mut header, mut frames) =
        unpack(include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf"));
    let mut payload = frames[0].payload.to_vec();
    payload[4] = 0x94;
    header.frame_count = 1;
    frames[0].payload = payload.into();
    fs::write(&input, pack(&header, &frames[..1])).unwrap();
    let error = pipe(
        &input,
        Path::new(&url),
        &[CLOCK, &["--out-protocol", "cmaf"]].concat(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            error, yam_client::errors::ClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::UnsupportedCodec(ref why)
            ) if why.contains("CMAF")
        ),
        "{error}"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn svt_multi_unit_and_repacked_implicit_output_are_both_rejected() {
    use codec_av2::obu::{Av2Obu, Av2ObuType};

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("svt.ivf");
    let output = dir.path().join("out.mp4");
    let svt = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    fs::write(&input, svt).unwrap();
    let error = pipe(&input, &output, CLOCK).await.unwrap_err();
    assert!(error.public_message().contains("temporal delimiter"));
    let (mut header, mut frames) = unpack(svt);
    let mut body = ByteReader::from_bytes(frames[1].payload.clone());
    let split = loop {
        let pos = frames[1].payload.len() - body.remaining();
        let obu = Av2Obu::decode(&mut body).unwrap();
        if pos != 0 && obu.header().obu_type == Av2ObuType::TemporalDelimiter {
            break pos;
        }
    };
    header.frame_count = 3;
    let payload = frames[1].payload.split_off(split);
    frames.push(IvfFrame {
        timestamp: 2,
        payload,
    });
    fs::write(&input, pack(&header, &frames)).unwrap();
    let error = pipe(&input, &output, CLOCK).await.unwrap_err();
    assert!(
        error.public_message().contains("immediate output"),
        "{error}"
    );
    assert!(!output.exists());
}

#[tokio::test]
async fn elementary_input_options_are_checked_before_accessing_files_or_endpoints() {
    use yam_client::errors::ClientError;
    let dir = tempfile::tempdir().unwrap();
    let stats = Path::new("stats");
    for (format, clock, extensions, incompatible) in [
        ("ivf", CLOCK, &["ivf"][..], "ts"),
        (
            "vvc",
            &["--in-format", "vvc", "--input-rate", "25"],
            &["vvc", "h266", "266"],
            "mp4",
        ),
        (
            "av2",
            &["--in-format", "av2", "--input-rate", "25"],
            &["av2", "obu"],
            "ts",
        ),
    ] {
        for ext in extensions {
            let name = dir.path().join(format!("unknown.{ext}"));
            let err = pipe(&name, stats, &[]).await.unwrap_err();
            assert!(
                err.public_message()
                    .contains(&format!("--in-format {format} {}", clock[2]))
            );
        }
        for name in ["synthetic", "-", "rtsp://127.0.0.1/live/av2"] {
            assert!(matches!(
                pipe(Path::new(name), stats, clock).await,
                Err(ClientError::InvalidArgument(_))
            ));
        }
        let input = dir.path().join("absent");
        for options in [
            &["--in-protocol", "rtsp"],
            &["--video-track", "1"],
            &["--audio-track", "1"],
            &[
                "--cenc-key",
                "00000000000000000000000000000000:00000000000000000000000000000000",
            ],
            if format == "ivf" {
                &["--input-rate", "25"]
            } else {
                &["--ivf-pts-as-dts", "1"]
            },
        ] {
            let result = pipe(&input, stats, &[clock, options].concat()).await;
            assert!(
                matches!(result, Err(ClientError::InvalidArgument(_))),
                "{format} {options:?}: {result:?}"
            );
        }
        for ext in [incompatible, "flv"] {
            let path = dir.path().join(format!("bad.{ext}"));
            assert!(matches!(
                pipe(&input, &path, clock).await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!path.exists());
        }
        let push = ["yam_client", "push", "rtsp://127.0.0.1/live/test"];
        let named = format!("sample.{}", extensions[0]);
        for opts in [
            vec!["--source", format, clock[2], clock[3]],
            vec!["--input", named.as_str()],
        ] {
            let cli = ClientCli::try_parse_from(push.into_iter().chain(opts)).unwrap();
            let Command::Push(args) = cli.command else {
                unreachable!()
            };
            let err = commands::push::execute(cli.global, args).await.unwrap_err();
            assert!(matches!(err, ClientError::InvalidArgument(_)), "{err:?}");
        }
    }
}

#[tokio::test]
async fn clock_opt_in_is_required_and_cannot_leak_to_other_sources_or_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.ivf");
    fs::write(&input, TILES).unwrap();
    let stats = Path::new("stats");
    let mixed = dir.path().join("mixed.IvF");
    let err = pipe(&mixed, stats, &[]).await.unwrap_err();
    assert!(
        err.public_message()
            .contains("--in-format ivf --ivf-pts-as-dts")
    );
    // An explicit container still wins over the misleading extension.
    pipe(&input, &mixed, &[CLOCK, &["--out-format", "mp4"]].concat())
        .await
        .unwrap();
    assert_eq!(
        pipe(&mixed, stats, &["--in-format", "mp4"])
            .await
            .unwrap()
            .frames_forwarded,
        3
    );
    let err = pipe(&input, stats, &["--in-format", "ivf"])
        .await
        .unwrap_err();
    assert!(err.public_message().contains("--ivf-pts-as-dts"));
    for selected in [
        vec![],
        vec!["--in-format", "mp4"],
        vec!["--in-format", "ts"],
    ] {
        let err = pipe(&input, stats, &[selected.as_slice(), &CLOCK[2..]].concat())
            .await
            .unwrap_err();
        assert!(err.public_message().contains("--in-format ivf"));
    }
    let url = "http://127.0.0.1/cmaf/v1/live/clock";
    for name in ["sample.bit", "picture.data", "video"] {
        let cli = ClientCli::try_parse_from([
            "yam_client",
            "push",
            url,
            "--protocol",
            "cmaf",
            "--input",
            name,
        ])
        .unwrap();
        let Command::Push(args) = cli.command else {
            unreachable!()
        };
        let err = commands::push::execute(cli.global, args).await.unwrap_err();
        assert!(err.public_message().contains("--source"), "{err:?}");
    }
    let push = [
        "yam_client",
        "push",
        url,
        "--protocol",
        "cmaf",
        "--input",
        input.to_str().unwrap(),
    ];
    for (opts, expected) in [
        (&["--source", "ivf"][..], "--ivf-pts-as-dts"),
        (&[], "--source ivf --ivf-pts-as-dts"),
        (&["--ivf-pts-as-dts", "1"], "--source ivf"),
        (&["--source", "ts", "--ivf-pts-as-dts", "1"], "--source ivf"),
    ] {
        let cli = ClientCli::try_parse_from(push.into_iter().chain(opts.iter().copied())).unwrap();
        let Command::Push(args) = cli.command else {
            unreachable!()
        };
        let error = commands::push::execute(cli.global, args).await.unwrap_err();
        assert!(error.public_message().contains(expected));
    }
    for opts in [
        &["--source", "ivf", "--ivf-pts-as-dts", "0"][..],
        &["--source", "ivf", "--in-format", "ivf"],
    ] {
        assert!(ClientCli::try_parse_from(push.into_iter().chain(opts.iter().copied())).is_err());
    }
}
