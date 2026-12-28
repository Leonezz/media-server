//! CLI & FFmpeg interop checks for MPEG-TS files and `.ts` HLS playlists.

use super::FfmpegFixtures;

#[test]
#[ignore = "requires FFmpeg with lavfi, libx264, AAC and the MPEG-TS and HLS muxers"]
fn ffmpeg_mpegts_and_ts_hls_roundtrip_through_yams_probe() {
    let fixtures = FfmpegFixtures::new();
    let ts = fixtures.generate(
        "sample.ts",
        &[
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
        ],
    );

    let info = fixtures.report(&["info", ts]);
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
        let doctor = fixtures.report(&["doctor", ts, "--decode", "--fail-on", "error"]);
        assert_eq!(doctor["summary"]["error_count"], 0, "{doctor}");
    }

    // Generate a real .ts HLS VOD directory with ffmpeg and open it via yams-probe.
    let playlist = fixtures.generate(
        "index.m3u8",
        &[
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
            "seg_%03d.ts",
        ],
    );

    let hls_info = fixtures.report(&["info", playlist]);
    assert_eq!(hls_info["source"]["format"], "MpegTs");
    assert!(hls_info["data"]["counts"]["records"].as_u64().unwrap() > 0);
    #[cfg(feature = "deep-analysis")]
    {
        let hls_doctor = fixtures.report(&["doctor", playlist, "--decode", "--fail-on", "error"]);
        assert_eq!(hls_doctor["summary"]["error_count"], 0, "{hls_doctor}");
    }
}
