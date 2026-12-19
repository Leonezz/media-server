//! Native libraries write to real file descriptors outside Rust's test capture.
use std::{io, process::Command};

fn pipe(output: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_yam_client"));
    command.args([
        "--format",
        "json",
        "pipe",
        "-i",
        "synthetic",
        "--max-frames",
        "12",
        "-o",
        output,
    ]);
    command
}

#[test]
fn encoder_startup_does_not_pollute_the_report_or_media_stream() {
    let output = pipe("-").output().unwrap();
    assert!(output.status.success());
    assert_eq!(&output.stdout[4..8], b"ftyp");
    assert!(output.stdout.windows(4).any(|data| data == b"mdat"));
    let report: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(report["frames_forwarded"], 12);
    assert_eq!(report["sinks"][0]["bytes_sent"], output.stdout.len());
}

#[test]
fn closed_report_pipes_return_failure_without_panicking() {
    for destination in ["stats", "-"] {
        let (read, write) = io::pipe().unwrap();
        drop(read);
        let mut command = pipe(destination);
        if destination == "-" {
            command.stderr(write);
        } else {
            command.stdout(write);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        if destination == "-" {
            assert!(output.stdout.windows(4).any(|bytes| bytes == b"mdat"));
        } else {
            let err = String::from_utf8(output.stderr).unwrap();
            for field in [
                "io.broken_pipe",
                "client.write_report",
                "command=pipe",
                "stream=stdout",
            ] {
                assert!(err.contains(field), "{err}");
            }
        }
    }
}
