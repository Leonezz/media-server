//! Independent QUIC relay and subscriber from meetecho/imquic at
//! 134ccba28182456d3a2ee999b3b73733da76f2cb. All traffic stays on loopback.
//! The demos use the native publish-namespace flow. Their REQUEST_OK for PUBLISH echoes
//! LARGEST_OBJECT even though MOQT-23 §9.19.17 disallows it on that response.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

use super::{VideoFetch, assert_video_fetch, tapped_media};
use base64::{Engine, engine::general_purpose::STANDARD};
use client_utils::{
    sink::{ClientControl, SessionOptions},
    tap::{MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapSignalingEvent},
};
use media_core::MediaFrame;
use moq_client::{
    client::{MoqClient, MoqClientConfig},
    engine::MoqPublishMode,
};
use mp4_adapter::{demux::Mp4Demuxer, mux::Mp4Muxer};
use server_utils::tls::ValidatedCertBundle;
use tokio::{
    process::{Child, Command},
    sync::mpsc,
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(8), async {
        while !ready() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for {what}"));
}

async fn tool(dir: &Path, name: &str, args: &str) -> Vec<u8> {
    let output = Command::new(name)
        .current_dir(dir)
        .args(args.split_ascii_whitespace())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{name} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn source(dir: &Path) -> Vec<MediaFrame> {
    tool(
        dir,
        "ffmpeg",
        "-nostdin -v error -f lavfi -i testsrc2=size=160x96:rate=25 \
         -f lavfi -i sine=frequency=440:sample_rate=48000 -t 3 \
         -c:v libx264 -threads 1 -g 10 -bf 0 -sc_threshold 0 -preset veryfast -pix_fmt yuv420p \
         -c:a libopus -ac 2 -b:a 48k -frame_duration 20 -use_editlist 0 input.mp4",
    )
    .await;
    let mut demux = Mp4Demuxer::open(
        File::open(dir.join("input.mp4")).unwrap(),
        Default::default(),
    )
    .unwrap();
    std::iter::from_fn(|| demux.next_frame().unwrap()).collect()
}

async fn check_decode(dir: &Path, frames: Vec<MediaFrame>) {
    let mut mux = Mp4Muxer::new(File::create(dir.join("received.mp4")).unwrap());
    for frame in &frames {
        mux.write_frame(frame).unwrap();
    }
    let stats = mux.finish().unwrap();
    let output = tool(
        dir,
        "ffprobe",
        "-v error -select_streams v:0 -show_frames \
        -show_entries frame=width,height,best_effort_timestamp_time -of json received.mp4",
    )
    .await;
    let probe: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let video = probe["frames"].as_array().unwrap();
    assert_eq!(video.len(), 75);
    assert_eq!(stats.video_frames, video.len() as u64);
    let pts: Vec<f64> = video
        .iter()
        .map(|frame| {
            assert_eq!(frame["width"], 160);
            assert_eq!(frame["height"], 96);
            frame["best_effort_timestamp_time"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    // The first sample can include the Opus pre-skip offset in this input MP4.
    assert!(pts[1] > pts[0]);
    assert!(
        pts[1..]
            .windows(2)
            .all(|p| (p[1] - p[0] - 0.04).abs() < 0.001)
    );
    let pcm = tool(
        dir,
        "ffmpeg",
        "-nostdin -v error -xerror -i received.mp4 -map 0:a:0 -ar 48000 -ac 2 -f s16le -",
    )
    .await;
    let reference = tool(
        dir,
        "ffmpeg",
        "-nostdin -v error -xerror -i input.mp4 -map 0:a:0 -ar 48000 -ac 2 -f s16le -",
    )
    .await;
    let samples = pcm.len() / 4;
    assert!(samples >= 2 * 48_000 && pcm.iter().any(|&byte| byte != 0));
    assert!(pcm == reference, "decoded Opus PCM differs from the input");
    eprintln!(
        "FFmpeg decoded {} AVC frames (160x96, PTS {:.3}..{:.3} s) and {samples} stereo PCM samples at 48 kHz",
        video.len(),
        pts[0],
        pts.last().unwrap()
    );
}

fn demo(examples: &Path, dir: &Path, name: &str) -> Command {
    let mut cmd = Command::new(examples.join(format!("imquic-moq-{name}")));
    cmd.current_dir(dir)
        .args(["-M", "23", "-q", "-b", "127.0.0.1", "-d", "5"])
        .stdout(File::create(dir.join(name)).unwrap())
        .kill_on_drop(true);
    cmd
}

async fn start_relay(examples: &Path, dir: &Path) -> (Child, String, MoqClientConfig) {
    // Match the server's explicit ring provider without installing a process default.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let cert = ValidatedCertBundle::generate_ephemeral(&provider, "MoQ interop", &[], 1).unwrap();
    let key = cert.dtls_certificate().private_key;
    let pem = |label: &str, bytes: &[u8]| {
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            STANDARD.encode(bytes)
        )
    };
    fs::write(dir.join("relay.crt"), pem("CERTIFICATE", &cert.leaf_der)).unwrap();
    let key_file = tempfile::NamedTempFile::new_in(dir).unwrap();
    fs::write(key_file.path(), pem("PRIVATE KEY", &key)).unwrap();
    let mut relay = demo(examples, dir, "relay")
        .args(["-Z", "-c", "relay.crt", "-k"])
        .arg(key_file.path())
        .spawn()
        .unwrap();
    let log = dir.join("relay");
    until("imquic listener", || {
        assert!(relay.try_wait().unwrap().is_none(), "imquic relay exited");
        fs::read_to_string(&log)
            .unwrap()
            .contains("Starting server")
    })
    .await;
    let port = fs::read_to_string(log)
        .unwrap()
        .lines()
        .find_map(|line| {
            line.split_once("Bound to 127.0.0.1:")?
                .1
                .trim()
                .parse::<u16>()
                .ok()
        })
        .unwrap();
    let config = MoqClientConfig {
        session: SessionOptions::ordered(),
        ..MoqClientConfig::default()
    }
    .with_pinned_sha256_hashes(vec![cert.sha256_hex]);
    (relay, port.to_string(), config)
}

fn controls(tap: &MemoryTap, name: &'static str, dir: TapDir) -> usize {
    tap.snapshot()
        .into_iter()
        .filter(|(_, event)| match event {
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                msg_kind,
                ..
            }) => *direction == dir && *msg_kind == name,
            _ => false,
        })
        .count()
}

// The demo logs the LOC properties first and prints the payload one byte at a
// time. Count only complete lines from the same object callback, even when a
// read ends exactly after the last hex digit but before the newline.
fn complete_loc_payloads(log: &str) -> impl Iterator<Item = &str> {
    log.split("Incoming object: ").skip(1).filter_map(|block| {
        let (header, body) = block.split_once('\n')?;
        let bytes = header
            .split_once("payload=")?
            .1
            .split_once(' ')?
            .0
            .parse::<usize>()
            .ok()?;
        if bytes == 0 || !body.contains("LOC Timestamp") {
            return None;
        }
        let digits = bytes.checked_mul(2)?;
        body.split_inclusive('\n').find_map(|line| {
            let hex = line.strip_prefix("  -- ")?.strip_suffix('\n')?;
            (hex.len() == digits && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
        })
    })
}

#[test]
fn observer_progress_requires_the_complete_loc_payload_in_the_same_callback() {
    let prefix = "Incoming object: payload=2 bytes\n  >> Property '16' (LOC Timestamp) = 0\n  -- ";
    for partial in ["", "ab", "ab\n", "abcd", "abxy\n"] {
        let log = format!("{prefix}{partial}");
        assert_eq!(complete_loc_payloads(&log).count(), 0);
    }
    let log = format!(
        "{prefix}abcd\nIncoming object: payload=2 bytes\n  -- 0123\n\
         Incoming object: payload=0 bytes\n{prefix}abcd\n"
    );
    assert_eq!(
        complete_loc_payloads(&log).collect::<Vec<_>>(),
        ["abcd", "abcd"]
    );
}

pub(super) async fn run() {
    let dir = tempfile::tempdir().unwrap();
    let examples = PathBuf::from(std::env::var_os("IMQUIC_EXAMPLES").expect("set IMQUIC_EXAMPLES"))
        .canonicalize()
        .unwrap();
    let frames = source(dir.path()).await;
    let (mut relay, port, config) = start_relay(&examples, dir.path()).await;
    let url = format!("moqt://127.0.0.1:{port}/moq/live/interop");
    let sent = MemoryTap::new();
    let mut publish_config = config.clone();
    publish_config.publish_mode = MoqPublishMode::PublishNamespace;
    let publisher = MoqClient::new(publish_config).with_tap(sent.clone());
    let mut tasks = JoinSet::new();
    let (tx, rx) = mpsc::channel(32);
    let (stop, control) = mpsc::channel(1);
    let push_url = url.clone();
    tasks.spawn(async move { publisher.push(&push_url, rx, Some(control)).await });
    until("PUBLISH_NAMESPACE acknowledgement", || {
        controls(&sent, "REQUEST_OK", TapDir::Rx) == 1
    })
    .await;

    // This version of the demo relay does not ask its upstream publisher
    // for a catalog fill. Subscribe first, then publish the initial catalog.
    let mut observer = demo(&examples, dir.path(), "sub")
        .args([
            "-r",
            "127.0.0.1",
            "-R",
            &port,
            "-S",
            "localhost",
            "-H",
            "/moq",
        ])
        .args(["-n", "yams", "-n", "live", "-n", "interop"])
        .args(["-N", "catalog", "-N", "video", "-N", "audio"])
        .args(["-f", "ascending", "-j", "0", "-t", "hex"])
        .spawn()
        .unwrap();
    until("upstream subscriptions", || {
        controls(&sent, "SUBSCRIBE_OK", TapDir::Tx) == 3
    })
    .await;

    let split = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f, MediaFrame::Video { .. }))
        .nth(4)
        .unwrap()
        .0
        + 1;
    let (history, live) = frames.split_at(split);
    let count = |frames: &[MediaFrame]| {
        frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. } | MediaFrame::Audio { .. }))
            .count()
    };
    for frame in history {
        tx.send(frame.clone()).await.unwrap();
    }
    let received_log = || fs::read_to_string(dir.path().join("sub")).unwrap();
    until("cached LOC samples", || {
        complete_loc_payloads(&received_log()).count() >= count(history)
    })
    .await;
    assert_video_fetch(config.clone(), &url, &sent, VideoFetch::OpenPrefix(3)).await;

    // A second, late subscriber must finish the three independent fills
    // before the first live sample arrives. Do not use a timed startup guess.
    let received = MemoryTap::new();
    let subscriber = MoqClient::new(config).with_tap(received.clone());
    let (sink, mut playback) = mpsc::channel(512);
    tasks.spawn(async move { subscriber.pull(&url, sink, None).await });
    until("three late-join fills", || {
        tapped_media(&received).len() >= count(history)
    })
    .await;
    let start = Instant::now();
    let first = live[0].get_decode_timestamp_ns();
    let mut total = count(history);
    // Keep less than one GOP in flight. A delayed wakeup must not turn this
    // interoperability check into a burst or a live queue eviction test.
    for chunk in live.chunks(12) {
        for frame in chunk {
            let elapsed =
                Duration::from_nanos(frame.get_decode_timestamp_ns().saturating_sub(first));
            sleep_until(start + elapsed).await;
            tx.send(frame.clone()).await.unwrap();
        }
        total += count(chunk);
        until("live delivery to both subscribers", || {
            if let Some(exit) = tasks.try_join_next() {
                panic!("MoQ client exited before delivery of object {total}: {exit:?}");
            }
            tapped_media(&received).len() >= total
                && complete_loc_payloads(&received_log()).count() >= total
        })
        .await;
    }
    stop.send(ClientControl::Stop).await.unwrap();
    while let Some(result) = tasks.join_next().await {
        result.unwrap().unwrap();
    }
    observer.kill().await.unwrap();
    relay.kill().await.unwrap();
    for tap in [&sent, &received] {
        assert!(tap.snapshot().into_iter().any(|(_, event)| match event {
            TapEvent::Handshake(TapHandshakeEvent::QuicEstablished { alpn, .. }) =>
                alpn == "moqt-23",
            _ => false,
        }));
    }
    assert_eq!(controls(&received, "SUBSCRIBE_OK", TapDir::Rx), 3);
    assert_eq!(controls(&received, "PUBLISH_DONE", TapDir::Rx), 3);
    let log = received_log();
    let mut independent: Vec<_> = complete_loc_payloads(&log).collect();
    let published = tapped_media(&sent);
    let subscribed = tapped_media(&received);
    assert_eq!((published.len(), subscribed.len()), (total, total));
    assert_eq!(independent.len(), total);
    let mut expected: Vec<_> = published
        .iter()
        .map(|(_, _, body)| format!("{body:x}"))
        .collect();
    independent.sort_unstable();
    expected.sort_unstable();
    assert!(
        independent == expected,
        "imquic received different media payloads"
    );
    let received_set: BTreeSet<_> = subscribed.into_iter().collect();
    assert_eq!(received_set.len(), total);
    assert!(
        published.into_iter().collect::<BTreeSet<_>>() == received_set,
        "the relay changed media locations, LOC properties or payloads"
    );
    eprintln!(
        "imquic moqt-23 verified {total} LOC objects, catalog and media fill, live and standalone FETCH"
    );
    let mut output = Vec::new();
    while let Some(frame) = playback.recv().await {
        output.push(frame);
    }
    check_decode(dir.path(), output).await;
}
