//! Keep the transport bytes independent of installed encoders. Run the
//! optional reader matrix with --ignored --nocapture to retain its JSON lines.
use std::{
    collections::BTreeMap,
    env, fs,
    io::Cursor,
    path::Path,
    process::{Command, Output},
};

use bytes::Bytes;
use flv_adapter::FlvDemuxState;
use flv_formats::{
    file::{self, RecordEnd},
    tag::flv_tag_header::{FLVTagHeader, FLVTagType},
};
use mp4_adapter::{
    demux::{Mp4DemuxConfig, Mp4Demuxer},
    mux::Mp4Muxer,
};
use serde_json::{Value, json};

use super::{
    CancellationToken, ClientError,
    FlvOutputMode::{self, Enhanced, Standard},
    MediaFrame, write_flv,
};

const VIDEO: &[u8] = include_bytes!("../../../../../analyzer/decode/tests/paff-samples.mp4");
const AUDIO: &[u8] = include_bytes!("../../../../../analyzer/decode/tests/audio.mp4");
const AAC: &[u8] = include_bytes!("../../../../../analyzer/decode/src/demo.flv");
const OPUS: &[u8] = include_bytes!("../../../../../analyzer/decode/src/test_opus.flv");

struct Case {
    codec: &'static str,
    mode: FlvOutputMode,
    channels: u8,
    packets: usize,
    sequence: Option<&'static [u8]>,
    coded: &'static [u8],
    sha256: &'static str,
}

// Hash the complete H.264 + audio file, including tag sizes and interleaving.
// Independently assembled from the fixtures' original samples and avcC.
const CASES: &[Case] = &[
    Case {
        codec: "aac",
        mode: Standard,
        channels: 2,
        packets: 6,
        sequence: Some(b"\xaf\0\x11\x90"),
        coded: b"\xaf\x01",
        sha256: "9be310af202300f4add70a127b2fb3f5203148b2b85203b93dafb46481a50381",
    },
    Case {
        codec: "mp3",
        mode: Standard,
        channels: 2,
        packets: 17,
        sequence: None,
        coded: b"\x2f",
        sha256: "346b8ae41f4ac81c7fc18b90485dec348733f6621054b11b3c3d89381f984eed",
    },
    Case {
        codec: "mp3",
        mode: Enhanced,
        channels: 2,
        packets: 17,
        sequence: None,
        coded: b"\x91.mp3",
        sha256: "be662bca8b63cd1578068c6048df31d7ab2e40a672cde80205b9fa6ed77a3366",
    },
    Case {
        codec: "ac3",
        mode: Enhanced,
        channels: 6,
        packets: 13,
        sequence: None,
        coded: b"\x91ac-3",
        sha256: "7a81743a4505e7cfa68ea5e237692a0ca66bfce6592151ab3011d5002ee0891f",
    },
    Case {
        codec: "eac3",
        mode: Enhanced,
        channels: 1,
        packets: 13,
        sequence: None,
        coded: b"\x91ec-3",
        sha256: "a56489b63ba12641c7fce55862dd3f94db1fe17e7b8ee07140a63390d64dde94",
    },
    Case {
        codec: "opus",
        mode: Enhanced,
        channels: 2,
        packets: 8,
        sequence: Some(b"\x90OpusOpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0"),
        coded: b"\x91Opus",
        sha256: "3ac3df8de82affcb4eeb2fb1d291b377e767228636d0643a20511be8f59c53fc",
    },
];

// Parse file framing only. Compare the tag bodies below against literal wire
// headers and the original access units without calling the audio demuxer.
fn audio_tags(mut data: &[u8]) -> Vec<(u32, &[u8])> {
    let header = file::preamble(data).unwrap().unwrap();
    assert_eq!(header.end, RecordEnd::Complete);
    data = &data[header.wire_len()..];
    let mut tags = Vec::new();
    while !data.is_empty() {
        let tag = file::tag(data).unwrap().unwrap();
        assert_eq!(tag.end, RecordEnd::Complete);
        let h = &tag.prefix.header;
        if h.tag_type == FLVTagType::Audio {
            assert_eq!(tag.prefix.stream_id, 0);
            assert!(!h.filter_enabled);
            tags.push((h.timestamp, &data[FLVTagHeader::LEN..tag.content_len]));
        }
        data = &data[tag.wire_len()..];
    }
    tags
}

fn movie(data: &[u8], audio_track_id: Option<u32>) -> Vec<MediaFrame> {
    let config = Mp4DemuxConfig {
        audio_track_id,
        include_video: audio_track_id.is_none(),
        ..Default::default()
    };
    let mut movie = Mp4Demuxer::open(Cursor::new(data), config).unwrap();
    std::iter::from_fn(|| movie.next_frame().unwrap())
        .filter(|f| !f.is_metadata())
        .collect()
}

impl Case {
    fn audio(&self) -> Vec<MediaFrame> {
        let data = match self.codec {
            "mp3" => return movie(AUDIO, Some(1)),
            "ac3" => return movie(AUDIO, Some(2)),
            "eac3" => return movie(AUDIO, Some(3)),
            "aac" => AAC,
            "opus" => OPUS,
            _ => unreachable!(),
        };
        let mut demux = FlvDemuxState::default();
        audio_tags(data)
            .into_iter()
            .flat_map(|(ms, body)| {
                demux
                    .demux_body(FLVTagType::Audio, ms, Bytes::copy_from_slice(body))
                    .unwrap()
            })
            .collect()
    }

    fn recording(&self, audio: &[MediaFrame]) -> Vec<u8> {
        let mut frames = movie(VIDEO, None);
        frames.extend_from_slice(audio);
        frames.sort_by_key(MediaFrame::get_decode_timestamp_ns);
        let mut bytes = Vec::new();
        let report = write_flv(&mut bytes, frames, self.mode, &CancellationToken::new()).unwrap();
        assert_eq!(report.frames_consumed, 14 + self.packets as u64);
        let mut tags = audio_tags(&bytes).into_iter();
        if let Some(sequence) = self.sequence {
            assert_eq!(tags.next(), Some((0, sequence)));
        }
        assert_eq!(tags.len(), self.packets);
        for frame in audio {
            if let MediaFrame::Audio { payload, .. } = frame {
                let (ms, body) = tags.next().unwrap();
                assert_eq!(u64::from(ms), frame.get_decode_timestamp_ms());
                assert_eq!(body.strip_prefix(self.coded), Some(payload.as_ref()));
            }
        }
        assert!(tags.next().is_none());
        bytes
    }
}

#[test]
fn flv_audio_wire_and_legacy_rejections() {
    for case in CASES {
        let audio = case.audio();
        case.recording(&audio);
        if matches!(case.codec, "opus" | "ac3" | "eac3") {
            let mut bytes = Vec::new();
            let error =
                write_flv(&mut bytes, audio, Standard, &CancellationToken::new()).unwrap_err();
            assert!(matches!(error, ClientError::FlvAdapter(_)));
            let message = error.public_message();
            assert!(message.contains("--flv-mode enhanced"), "{message}");
            assert!(message.contains("--audio-track none"), "{message}");
            assert!(bytes.is_empty());
        }
    }
}

fn tool(name: &str) -> Command {
    Command::new(env::var_os(name.to_ascii_uppercase()).unwrap_or_else(|| name.into()))
}

fn checked(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn probe(input: &Path) -> Value {
    let mut cmd = tool("ffprobe");
    if input.extension().unwrap() == "mp4" {
        cmd.args(["-ignore_editlist", "1"]);
    }
    let out = cmd
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,sample_rate,channels:packet=size,data_hash",
            "-show_data_hash",
            "sha256",
            "-of",
            "json",
        ])
        .arg(input)
        .output()
        .unwrap();
    serde_json::from_slice(&checked(out)).unwrap()
}

fn decode(input: &Path) -> Output {
    let mut cmd = tool("ffmpeg");
    if input.extension().unwrap() == "mp4" {
        // Compare all access units, including the first Opus packet with pre-skip.
        cmd.args(["-ignore_editlist", "1"]);
    }
    cmd.args(["-v", "error", "-nostdin", "-xerror", "-i"])
        .arg(input)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .output()
        .unwrap()
}

fn file_hash(input: &Path) -> String {
    // Treat the whole file as uninterpreted data even on builds that cannot
    // demux the enhanced header. This equals sha256sum of the file.
    let out = tool("ffmpeg")
        .args(["-v", "error", "-nostdin", "-f", "data", "-i"])
        .arg(input)
        .args([
            "-map", "0:0", "-c", "copy", "-f", "hash", "-hash", "sha256", "pipe:1",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(checked(out)).unwrap();
    text.trim().strip_prefix("SHA256=").unwrap().to_owned()
}

#[test]
#[ignore = "requires FFmpeg and ffprobe, set YAMS_REQUIRE_ENHANCED_FLV=1 to require all codecs"]
fn ffmpeg_flv_audio_interop() {
    for name in ["ffprobe", "ffmpeg"] {
        let version = checked(tool(name).arg("-version").output().unwrap());
        println!(
            "{}",
            json!({"tool": name, "version": String::from_utf8_lossy(&version)})
        );
    }
    let require_all = env::var_os("YAMS_REQUIRE_ENHANCED_FLV").is_some_and(|value| value == "1");
    let dir = tempfile::tempdir().unwrap();
    let flv = dir.path().join("output.flv");
    let reference = dir.path().join("reference.mp4");
    let mut failures = Vec::new();
    let mut counts = BTreeMap::<_, usize>::new();
    for case in CASES {
        let audio = case.audio();
        fs::write(&flv, case.recording(&audio)).unwrap();
        let hash = file_hash(&flv);
        let mut mp4 = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut mp4);
        for frame in &audio {
            mux.write_frame(frame).unwrap();
        }
        mux.finish().unwrap();
        fs::write(&reference, mp4.into_inner()).unwrap();
        let expected = probe(&reference);
        let baseline = decode(&reference);
        let reference_ok = baseline.status.success()
            && !baseline.stdout.is_empty()
            && expected["streams"][0]["codec_name"] == case.codec
            && expected["packets"].as_array().is_some_and(|packets| {
                packets.len() == case.packets
                    && packets.iter().all(|p| {
                        p["data_hash"]
                            .as_str()
                            .is_some_and(|h| h.starts_with("SHA256:"))
                    })
            });
        let actual = probe(&flv);
        let got = &actual["streams"][0];
        let pcm = decode(&flv);
        let decoded = pcm.status.success() && !pcm.stdout.is_empty();
        let status = match got["codec_name"].as_str() {
            _ if hash != case.sha256 => "fixture_mismatch",
            _ if !reference_ok => "reference_unavailable",
            _ if decoded && pcm.stdout != baseline.stdout => "pcm_mismatch",
            None | Some("unknown") => "unknown_audio",
            Some(codec)
                if codec != case.codec
                    || got["channels"] != case.channels
                    || got["sample_rate"] != "48000" =>
            {
                "stream_mismatch"
            }
            _ if actual["packets"] != expected["packets"] => "packet_mismatch",
            _ if !decoded => "decode_failed",
            _ => "passed",
        };
        *counts.entry(status).or_default() += 1;
        println!(
            "{}",
            json!({"codec": case.codec, "mode": format!("{:?}", case.mode),
                "sha256": hash, "status": status, "stream": got,
                "packets": actual["packets"].as_array().map(Vec::len), "pcm_bytes": pcm.stdout.len(),
                "decoder_error": String::from_utf8_lossy(&pcm.stderr),
                "reference_error": String::from_utf8_lossy(&baseline.stderr)})
        );
        // Old readers can see H.264 plus an unknown audio stream. This is a
        // capability observation only after both the file hash and reference
        // decoder have passed. A recognized but broken stream always fails.
        let unsupported = status == "unknown_audio" && case.mode == Enhanced && !require_all;
        if status != "passed" && !unsupported {
            failures.push((case.codec, case.mode, status, hash));
        }
    }
    println!(
        "{}",
        json!({"counts": counts, "require_enhanced": require_all})
    );
    assert!(
        failures.is_empty(),
        "unexpected hashes or interop results: {failures:#?}"
    );
}
