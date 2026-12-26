use std::process::Command;

use super::report;

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run_ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn probe_diagnoses_and_decodes_ffmpeg_mkv_webm_and_ogg() {
    if !ffmpeg_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("sample.mkv");
    let mkv_bframes = dir.path().join("bframes.mkv");
    let webm = dir.path().join("sample.webm");
    let webm_vp9 = dir.path().join("sample_vp9.webm");
    let ogg = dir.path().join("sample.ogg");

    run_ffmpeg(&[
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
        mkv.to_str().unwrap(),
    ]);
    // B-frame H.264 MKV (Main profile, -bf 2) must NOT trigger false DTS_ROLLBACK errors.
    run_ffmpeg(&[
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
        mkv_bframes.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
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
        webm.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=25:duration=0.4",
        "-c:v",
        "libvpx-vp9",
        "-b:v",
        "200k",
        webm_vp9.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=0.4",
        "-c:a",
        "libopus",
        "-ac",
        "2",
        ogg.to_str().unwrap(),
    ]);

    for (path, expected_format) in [
        (&mkv, "Matroska"),
        (&mkv_bframes, "Matroska"),
        (&webm, "Matroska"),
        (&webm_vp9, "Matroska"),
        (&ogg, "Ogg"),
    ] {
        let info = report(&["info", path.to_str().unwrap()]);
        assert_eq!(
            info["source"]["format"].as_str(),
            Some(expected_format),
            "{path:?}: {info}"
        );
        #[cfg(feature = "deep-analysis")]
        {
            let doctor = report(&[
                "doctor",
                path.to_str().unwrap(),
                "--decode",
                "--fail-on",
                "error",
            ]);
            assert_eq!(
                doctor["summary"]["error_count"].as_u64(),
                Some(0),
                "{doctor}"
            );
        }
        #[cfg(not(feature = "deep-analysis"))]
        {
            let doctor = report(&["doctor", path.to_str().unwrap(), "--fail-on", "error"]);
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
