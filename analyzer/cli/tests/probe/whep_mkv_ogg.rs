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

#[cfg(feature = "deep-analysis")]
#[test]
fn webm_pixel_and_png_alpha_match_the_independent_libvpx_decoder() {
    if !ffmpeg_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for codec in ["libvpx", "libvpx-vp9"] {
        let path = dir.path().join(format!("{codec}.webm"));
        let input = path.to_str().unwrap();
        let raw = dir.path().join("reference.yuva");
        let png = dir.path().join(format!("{codec}.png"));
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=2:d=1,format=yuva420p,geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='mod(3*X+Y+33*N,256)'",
            "-c:v",
            codec,
            "-threads",
            "1",
            "-auto-alt-ref",
            "0",
            "-lag-in-frames",
            "0",
            "-pix_fmt",
            "yuva420p",
            input,
        ]);
        run_ffmpeg(&[
            "-c:v",
            codec,
            "-i",
            input,
            "-pix_fmt",
            "yuva420p",
            "-f",
            "rawvideo",
            raw.to_str().unwrap(),
        ]);
        let reference = std::fs::read(raw).unwrap();
        const PIXELS: usize = 64 * 48;
        assert_eq!(reference.len(), PIXELS * 5);
        let alpha = &reference[PIXELS * 4..];
        assert_ne!(alpha[0], alpha[63]);
        let point = &report(&["video", "pixel", input, "--record", "1", "--xy", "20,30"])["data"];
        assert_eq!(point["samples"]["alpha"]["bit_depth"], 8);
        assert_eq!(point["samples"]["alpha"]["value"], alpha[30 * 64 + 20]);
        assert_eq!(point["preview"]["alpha"], alpha[30 * 64 + 20]);
        report(&[
            "video",
            "frame",
            input,
            "--record",
            "1",
            "-o",
            png.to_str().unwrap(),
        ]);
        let output = image::open(png).unwrap().into_rgba8();
        assert_eq!(output.dimensions(), (64, 48));
        assert!(
            output.pixels().map(|p| p.0[3]).eq(alpha.iter().copied()),
            "{codec}"
        );
    }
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
