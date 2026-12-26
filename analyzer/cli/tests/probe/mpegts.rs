//! CLI & FFmpeg interop checks for MPEG-TS files and `.ts` HLS playlists.

use std::io;
use std::process::Command;

use serde_json::Value;

use super::{probe, report};

fn ffmpeg_available() -> Option<Command> {
    let mut cmd = Command::new("ffmpeg");
    match Command::new("ffmpeg").arg("-version").output() {
        Ok(out) if out.status.success() => {
            let _ = &mut cmd;
            Some(cmd)
        }
        Ok(out) => panic!(
            "ffmpeg failed with status {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => panic!("failed to invoke ffmpeg: {err}"),
    }
}

#[test]
fn ffmpeg_mpegts_and_ts_hls_roundtrip_through_yams_probe() {
    let Some(mut ffmpeg) = ffmpeg_available() else {
        eprintln!("skipping ffmpeg interop test: ffmpeg not found");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ts_path = dir.path().join("sample.ts");
    let status = ffmpeg
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "0.4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "2",
            "-g",
            "10",
            "-c:a",
            "aac",
            "-f",
            "mpegts",
        ])
        .arg(&ts_path)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg failed generating sample.ts");

    let ts_str = ts_path.to_str().unwrap();
    let info = report(&["info", ts_str]);
    assert_eq!(info["source"]["format"], "MpegTs");
    let tracks = info["data"]["tracks"].as_array().unwrap();
    assert!(tracks.len() >= 2, "expected video + audio tracks: {info}");
    let video = tracks
        .iter()
        .find(|t| t["kind"] == "Video")
        .expect("video track in probe info");
    assert_eq!(video["width"].as_u64(), Some(160), "{info}");
    assert_eq!(video["height"].as_u64(), Some(120), "{info}");

    #[cfg(feature = "deep-analysis")]
    {
        let doctor = report(&["doctor", ts_str, "--decode", "--fail-on", "error"]);
        assert_eq!(doctor["summary"]["error_count"], 0, "{doctor}");
    }

    // Generate a real .ts HLS VOD directory with ffmpeg and open it via yams-probe.
    let hls_dir = dir.path().join("hls");
    std::fs::create_dir_all(&hls_dir).unwrap();
    let m3u8_path = hls_dir.join("index.m3u8");
    let seg_pattern = hls_dir.join("seg_%03d.ts");
    let mut ffmpeg_hls = Command::new("ffmpeg");
    let status = ffmpeg_hls
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "0.6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "5",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "0.2",
            "-hls_list_size",
            "0",
            "-hls_segment_type",
            "mpegts",
            "-hls_segment_filename",
        ])
        .arg(&seg_pattern)
        .arg(&m3u8_path)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg failed generating .ts HLS");

    let m3u8_str = m3u8_path.to_str().unwrap();
    let hls_info: Value =
        serde_json::from_str(&probe(&["info", m3u8_str, "--format", "json"], 0)).unwrap();
    assert_eq!(hls_info["source"]["format"], "MpegTs");
    assert!(hls_info["data"]["counts"]["records"].as_u64().unwrap() > 0);
    #[cfg(feature = "deep-analysis")]
    {
        let hls_doctor = report(&["doctor", m3u8_str, "--decode", "--fail-on", "error"]);
        assert_eq!(hls_doctor["summary"]["error_count"], 0, "{hls_doctor}");
    }
}
