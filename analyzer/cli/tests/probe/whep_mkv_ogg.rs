use std::process::Command;

use super::FfmpegFixtures;

#[test]
#[ignore = "requires FFmpeg with lavfi, libx264, libvpx, libvpx-vp9 and libopus"]
fn probe_diagnoses_and_decodes_ffmpeg_mkv_webm_and_ogg() {
    let fixtures = FfmpegFixtures::new();
    let mkv = fixtures.generate(
        "sample.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25:duration=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-profile:v",
            "baseline",
            "-g",
            "10",
            "-c:a",
            "libopus",
            "-ac",
            "2",
        ],
    );
    // B-frame H.264 MKV (Main profile, -bf 2) must NOT trigger false DTS_ROLLBACK errors.
    let mkv_bframes = fixtures.generate(
        "bframes.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25:duration=0.6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "2",
            "-g",
            "10",
        ],
    );
    let webm = fixtures.generate(
        "sample.webm",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25:duration=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.4",
            "-c:v",
            "libvpx",
            "-b:v",
            "200k",
            "-c:a",
            "libopus",
            "-ac",
            "2",
        ],
    );
    let webm_vp9 = fixtures.generate(
        "sample_vp9.webm",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25:duration=0.4",
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "200k",
        ],
    );
    let ogg = fixtures.generate(
        "sample.ogg",
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=0.4",
            "-c:a",
            "libopus",
            "-ac",
            "2",
        ],
    );

    for (path, expected_format) in [
        (mkv, "Matroska"),
        (mkv_bframes, "Matroska"),
        (webm, "Matroska"),
        (webm_vp9, "Matroska"),
        (ogg, "Ogg"),
    ] {
        let info = fixtures.report(&["info", path]);
        assert_eq!(
            info["source"]["format"].as_str(),
            Some(expected_format),
            "{path:?}: {info}"
        );
        #[cfg(feature = "deep-analysis")]
        {
            let doctor = fixtures.report(&["doctor", path, "--decode", "--fail-on", "error"]);
            assert_eq!(
                doctor["summary"]["error_count"].as_u64(),
                Some(0),
                "{doctor}"
            );
        }
        #[cfg(not(feature = "deep-analysis"))]
        {
            let doctor = fixtures.report(&["doctor", path, "--fail-on", "error"]);
            assert_eq!(
                doctor["summary"]["error_count"].as_u64(),
                Some(0),
                "{doctor}"
            );
        }
    }
}

#[test]
fn probe_capture_rejects_ice_server_on_non_whep_without_leaking_secret() {
    let err_out = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args([
            "capture",
            "http://127.0.0.1:9/live.flv",
            "--protocol",
            "httpflv",
            "--ice-server",
            "turn:PRIVATE:SECRET@127.0.0.1:3478",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(err_out.status.code(), Some(2));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&err_out.stdout),
        String::from_utf8_lossy(&err_out.stderr)
    );
    assert!(
        !combined.contains("PRIVATE") && !combined.contains("SECRET"),
        "{combined}"
    );
}
