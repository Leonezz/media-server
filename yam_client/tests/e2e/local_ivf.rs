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

async fn pipe(input: &Path, output: &Path, options: &[&str]) -> ClientResult<PipelineReport> {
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
    for name in ["synthetic", "-", "rtsp://127.0.0.1/live/av2"] {
        assert!(pipe(Path::new(name), stats, CLOCK).await.is_err());
    }
    for options in [
        &["--in-protocol", "rtsp"],
        &["--video-track", "1"],
        &["--audio-track", "1"],
        &[
            "--cenc-key",
            "00000000000000000000000000000000:00000000000000000000000000000000",
        ],
    ] {
        assert!(
            pipe(&input, stats, &[CLOCK, options].concat())
                .await
                .is_err()
        );
    }
    for output in ["bad.ts", "bad.flv"] {
        let path = dir.path().join(output);
        assert!(pipe(&input, &path, CLOCK).await.is_err());
        assert!(!path.exists());
    }
    let url = "http://127.0.0.1/cmaf/v1/live/clock";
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
