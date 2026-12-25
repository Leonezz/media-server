use std::{fs, path::Path, time::Duration};

use clap::Parser;
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_adapter::{FlvMuxOptions, FlvMuxState};
use flv_formats::header::FLVHeader;
use media_core::{MediaFrame, StreamMetadata};
use observability::{EventQuery, NodeLifecycle};
use rtp_formats::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use webrtc_client::errors::WebRtcClientError;
use wire_codec::WireEncode;
use yam_client::{
    cli::{ClientCli, Command, SyntheticArgs},
    commands,
    errors::{ClientError, ClientResult},
    pipeline::{PipelineReport, sources::synthetic::spawn_synthetic_source},
};

use super::TestServer;

const AUDIO: RtpCodec = RtpCodec::Audio(RtpAudioCodec::Opus);
const VIDEO: RtpCodec = RtpCodec::Video(RtpVideoCodec::H264);

// Retain one actual configuration and an independently decodable sample per track.
async fn tracks() -> ([MediaFrame; 2], [MediaFrame; 2]) {
    let stop = CancellationToken::new();
    let mut source = spawn_synthetic_source(
        SyntheticArgs {
            size: (160, 96),
            ..Default::default()
        },
        stop.clone(),
    )
    .unwrap();
    let (mut audio, mut video) = (Vec::new(), Vec::new());
    for _ in 0..4 {
        let frame = timeout(Duration::from_secs(3), source.rx.recv())
            .await
            .unwrap()
            .unwrap();
        if frame.is_audio() {
            audio.push(frame);
        } else if frame.is_video() {
            video.push(frame);
        }
    }
    stop.cancel();
    drop(source.rx);
    source.task.await.unwrap().unwrap();
    (audio.try_into().unwrap(), video.try_into().unwrap())
}

fn input(
    first: &[MediaFrame; 2],
    companion: Option<&[MediaFrame; 2]>,
    announce_both: bool,
) -> Vec<u8> {
    let mut bytes = FLVHeader::new(
        companion.is_some() || first[0].is_audio(),
        companion.is_some() || first[0].is_video(),
    )
    .encode_to_bytes()
    .unwrap()
    .to_vec();
    bytes.extend(0u32.to_be_bytes());
    let mut mux = FlvMuxState::default();
    let mut append = |frame: &MediaFrame, timestamp| {
        let mut tag = mux
            .mux(frame, FlvMuxOptions::enhanced(false))
            .unwrap()
            .unwrap();
        tag.tag_header.timestamp = timestamp;
        let tag = tag.encode_to_bytes().unwrap();
        bytes.extend_from_slice(&tag);
        bytes.extend((tag.len() as u32).to_be_bytes());
    };
    if announce_both {
        append(
            &MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(StreamMetadata {
                    audio_codec: Some(AudioCodecCommon::OPUS),
                    video_codec: Some(VideoCodecCommon::AVC),
                    ..Default::default()
                }),
            },
            0,
        );
    }
    append(&first[0], 0);
    append(&first[1], 0);
    if let Some(companion) = companion {
        // Only samples are paced. Delay delivery of the second configuration
        // behind a real sample, well beyond the 40 ms probe window.
        append(&first[1], 500);
        for frame in companion {
            append(frame, 500);
        }
        // On failure the source must be stopped while still waiting, before EOF.
        append(&first[1], 30_000);
    }
    bytes
}

async fn run(
    server: &TestServer,
    stream: &str,
    path: &Path,
    recording: Option<&Path>,
    pace: &str,
) -> ClientResult<PipelineReport> {
    let target = format!("{}/webrtc/v1/whip/live/{stream}", server.http_base());
    let mut args = if let Some(out) = recording {
        vec![
            "pipe",
            "-o",
            out.to_str().unwrap(),
            "-o",
            &target,
            "--out-protocol",
            "whip",
        ]
    } else {
        vec!["push", &target, "--protocol", "whip", "--source", "flv"]
    };
    args.extend(["-i", path.to_str().unwrap(), "--pace", pace]);
    let cli = ClientCli::try_parse_from(std::iter::once("yam_client").chain(args)).unwrap();
    timeout(Duration::from_secs(8), async {
        match cli.command {
            Command::Push(args) => commands::push::execute(cli.global, args).await,
            Command::Pipe(args) => commands::pipe::execute(cli.global, args).await,
            _ => unreachable!(),
        }
    })
    .await
    .expect("the command must reap the source and all outputs without waiting for EOF")
}

fn assert_closed(server: &TestServer, stream: &str, codecs: &[RtpCodec]) {
    let hub = &server.observability;
    let offers = hub.read_events(&EventQuery {
        kind: Some("signaling.offer_accepted".into()),
        stream: Some(format!("live/{stream}")),
        ..Default::default()
    });
    assert_eq!(offers.events.len(), 1, "one-shot WHIP must not retry");
    let node = offers.events[0].node.as_deref().unwrap();
    let deletes = hub.read_events(&EventQuery {
        kind: Some("signaling.deleted".into()),
        node: Some(node.into()),
        ..Default::default()
    });
    assert_eq!(
        deletes.events.len(),
        1,
        "DELETE must complete before return"
    );
    let session = hub.get_node(Some("webrtc_session"), node, true).unwrap();
    assert!(matches!(session.lifecycle, NodeLifecycle::Closed { .. }));
    let signaling = &session.snapshot["signaling"];
    for (field, codec) in [("audio_codec", AUDIO), ("video_codec", VIDEO)] {
        assert_eq!(
            signaling[field].as_str(),
            codecs.contains(&codec).then(|| codec.as_sdp_name())
        );
    }
}

#[tokio::test]
async fn auto_probe_ignores_stale_metadata_for_single_track_push_and_pipe() {
    let server = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("single.flv");
    let output = dir.path().join("recording.flv");
    let (audio, video) = tracks().await;
    for (first, codec) in [(&audio, AUDIO), (&video, VIDEO)] {
        for announce_both in [false, true] {
            fs::write(&path, input(first, None, announce_both)).unwrap();
            for recording in [None, Some(output.as_path())] {
                let stream = format!(
                    "single_{}_{announce_both}_{}",
                    codec.as_sdp_name(),
                    recording.is_some()
                );
                let report = run(&server, &stream, &path, recording, "realtime")
                    .await
                    .unwrap();
                assert_eq!(report.frames_forwarded, 1);
                assert!(report.sinks.iter().all(|sink| sink.frames_consumed == 1));
                assert_closed(&server, &stream, &[codec]);
            }
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn auto_probe_stops_push_and_pipe_on_late_audio_or_video() {
    let server = TestServer::start().await;
    let (audio, video) = tracks().await;
    for (first, companion, initial, late) in [
        (&audio, &video, AUDIO, VIDEO),
        (&video, &audio, VIDEO, AUDIO),
    ] {
        for pipe in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("PRIVATE.flv");
            let output = dir.path().join("recording.flv");
            let recording = pipe.then_some(output.as_path());
            fs::write(&path, input(first, Some(companion), true)).unwrap();
            // Identical timestamps without a delivery delay must negotiate both tracks.
            let stream = format!("PRIVATE_{}_{pipe}", late.as_sdp_name());
            let fast = format!("{stream}_asap");
            let report = run(&server, &fast, &path, recording, "asap").await.unwrap();
            assert_eq!(report.frames_forwarded, 4);
            assert!(report.sinks.iter().all(|sink| sink.frames_consumed == 4));
            assert_closed(&server, &fast, &[AUDIO, VIDEO]);

            if pipe {
                fs::write(&output, b"previous recording").unwrap();
            }
            let error = run(&server, &stream, &path, recording, "realtime")
                .await
                .unwrap_err();
            let message = error.public_message();
            assert!(
                matches!(
                    error,
                    ClientError::WebRtc(WebRtcClientError::WhipTracksChanged(codec)) if codec == late
                ),
                "{error:?}"
            );
            assert!(message.contains("webrtc.whip_tracks_changed"), "{message}");
            assert!(message.contains(late.as_sdp_name()), "{message}");
            assert!(!message.contains("PRIVATE"), "{message}");
            assert_closed(&server, &stream, &[initial]);
            if pipe {
                assert_eq!(fs::read(&output).unwrap(), b"previous recording");
                assert_eq!(
                    fs::read_dir(dir.path()).unwrap().count(),
                    2,
                    "staging files leaked"
                );
            }
        }
    }
    server.shutdown().await;
}
