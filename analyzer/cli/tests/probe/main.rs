//! Public CLI contract. Invoke the real executable so exit status, stderr,
//! format negotiation and argument conflicts are part of each assertion.
use std::process::Command;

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
    let out = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(status), "{args:?} {stderr}");
    assert!(!stderr.contains("PRIVATE"), "{stderr}");
    if status == 0 {
        assert!(stderr.is_empty(), "{stderr}");
    }
    String::from_utf8(out.stdout).unwrap()
}

fn json_status(args: &[&str], status: i32) -> Value {
    let mut args = args.to_vec();
    args.extend(["--format", "json"]);
    serde_json::from_str(&probe(&args, status)).unwrap()
}

fn report(args: &[&str]) -> Value {
    json_status(args, 0)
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
mod video;
mod vvc_metadata;
mod whep_mkv_ogg;
