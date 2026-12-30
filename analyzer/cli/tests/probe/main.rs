//! Public CLI contract. Invoke the real executable so exit status, stderr,
//! format negotiation and argument conflicts are part of each assertion.
use std::{io::ErrorKind, path::Path, process::Command};

use serde_json::{Value, json};

const TRAIN: &str = "../../landing/media/analyzer/train-passage.mp4";
const VP9: &str = "../decode/tests/vp9-refs.ivf";
const HEVC: &str = "../decode/tests/translation.h265";
const RAW: &str = "../decode/tests/changing.h264";

fn reordered_vvc_ols() -> Vec<u8> {
    let mut bytes = std::fs::read("../../codec/vvc/tests/vtm-ols.vvc").unwrap();
    // Increase both reorder limits to delay the first display.
    for offset in [48, 407] {
        assert_eq!(bytes[offset], 0x5f);
        bytes[offset] = 0xd7;
    }
    bytes
}

fn probe(args: &[&str], status: i32) -> String {
    probe_in(None, args, status)
}

fn probe_in(dir: Option<&Path>, args: &[&str], status: i32) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_yams-probe"));
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let out = cmd.args(args).output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(status), "{args:?} {stderr}");
    assert!(!stderr.contains("PRIVATE"), "{stderr}");
    if status == 0 {
        assert!(stderr.is_empty(), "{stderr}");
    }
    String::from_utf8(out.stdout).unwrap()
}

fn json_status(args: &[&str], status: i32) -> Value {
    json_in(None, args, status)
}

fn json_in(dir: Option<&Path>, args: &[&str], status: i32) -> Value {
    let mut args = args.to_vec();
    args.extend(["--format", "json"]);
    serde_json::from_str(&probe_in(dir, &args, status)).unwrap()
}

fn report(args: &[&str]) -> Value {
    json_status(args, 0)
}

// Run both programs in the fixture directory. Only relative sample names
// reach their argument lists, error messages and probe reports.
struct FfmpegFixtures(tempfile::TempDir);

impl FfmpegFixtures {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn generate(&self, name: &'static str, args: &[&str]) -> &'static str {
        // The actual encode exercises lavfi, the encoders and the muxer.
        // A successful version check would establish none of these.
        let out = Command::new("ffmpeg")
            .current_dir(self.0.path())
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .arg(name)
            .output()
            .unwrap_or_else(|err| match err.kind() {
                ErrorKind::NotFound => {
                    panic!("FFmpeg required for {name}: ffmpeg not found on PATH")
                }
                _ => panic!("could not run FFmpeg for {name}: {err}"),
            });
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr
                .lines()
                .take(6)
                .map(|line| {
                    if line.contains(['/', '\\']) {
                        "[line containing a path omitted]"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            panic!(
                "FFmpeg failed generating {name} from lavfi ({}), stderr: {detail:.1024}",
                out.status
            );
        }
        name
    }

    fn report(&self, args: &[&str]) -> Value {
        json_in(Some(self.0.path()), args, 0)
    }
}

mod audio;
mod capture;
mod compare;
mod diagnosis;
mod inspect;
mod mp4_edits;
mod mpegts;
mod plan;
mod query;
mod tap;
mod video;
mod vvc_metadata;
mod whep_mkv_ogg;
