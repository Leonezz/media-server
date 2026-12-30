//! End-to-end `rtsp-client` (`push` + `pull`) <-> `rtsp-server` <-> `StreamCenter` closed-loop tests.
//!
//! Verifies:
//! 1. TCP Interleaved (`$channel`) `H.264 + AAC` with a 9,000-byte IDR keyframe fragmented across
//!    7 RTP FU-A packets (`MTU = 1400`) and exact N-packet-to-1-frame `TapQosEvent::FrameLineage`
//!    (`units.len() >= 6`) on both publisher (`Tx`) and player (`Rx`) `WireTap`s.
//! 2. UDP Unicast (`RTP/AVP;unicast;client_port=...;server_port=...`) multi-codec closed loop across
//!    `HEVC + Opus`, `AV1 + Opus`, `VP9 + Opus`, and `VP8 + Opus`.
//! 3. `401 Unauthorized` RFC 7616 SHA-256 Digest challenge-response authentication on `ANNOUNCE`,
//!    `DESCRIBE`, and `PLAY`, plus `ClientControl::RequestKeyFrame` (RTCP `PLI`) and `ClientControl::Stop` (`TEARDOWN`).
//! 4. `rtsps://` TLS 1.3 encrypted RTSP + interleaved RTP/RTCP push & pull over `RustlsClientStream`.
//! 5. A 461 on the second SETUP retries only the audio track over TCP and preserves UDP video.

use std::{net::SocketAddr, time::Duration};

use client_utils::{
    sink::{ClientControl, SequencedMediaFrame, frame_channel},
    tap::WireTap,
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use futures::{StreamExt, channel::mpsc::Receiver};
use rtp_formats::codec::vvc::VvcSendMode;
use rtsp_client::{
    client::{RtspClient, RtspSessionReport},
    errors::RtspClientResult,
};
use rtsp_server::server::RtspServer;
use server_utils::auth::AdmissionService;
use stream_center::{
    errors::StreamCenterError,
    events::StreamDescription,
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
};
use stream_types::StreamIdentifier;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

#[path = "rtsp_server_e2e/auth.rs"]
mod auth;
#[path = "rtsp_server_e2e/fallback.rs"]
mod fallback;
#[path = "rtsp_server_e2e/fixtures.rs"]
mod fixtures;
#[path = "rtsp_server_e2e/tls.rs"]
mod tls;
#[path = "rtsp_server_e2e/transports.rs"]
mod transports;
#[path = "rtsp_server_e2e/vvc.rs"]
mod vvc;

type SessionTask = JoinHandle<RtspClientResult<RtspSessionReport>>;

struct TestRtspEnv {
    addr: SocketAddr,
    sc_tx: StreamCenterHandle,
}

impl TestRtspEnv {
    async fn start_with_auth(auth: Option<AdmissionService>) -> Self {
        Self::start_with_options(auth, VvcSendMode::IN_ORDER).await
    }

    async fn start_with_options(
        auth: Option<AdmissionService>,
        vvc_send_mode: VvcSendMode,
    ) -> Self {
        let mut stream_center = StreamCenter::new();
        let sc_tx = stream_center.handle();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = RtspServer::new(
            listener,
            sc_tx.clone(),
            auth.unwrap_or_else(AdmissionService::local_development),
        )
        .with_vvc_send_mode(vvc_send_mode);

        tokio::spawn(async move {
            let _ = srv.run_until(Default::default()).await;
        });

        Self { addr, sc_tx }
    }

    // SETUP registers the stream before the first packets expose the codec
    // configuration used by DESCRIBE. PLAY creates the subscription later.
    async fn wait_for(&self, name: &str, ready: fn(&StreamDescription) -> bool) {
        let id = StreamIdentifier::new("live".into(), name.into()).unwrap();
        let mut state = None;
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match self.sc_tx.describe(&id).await {
                    Ok(description) if ready(&description) => return,
                    Ok(description) => {
                        state = Some((
                            description.video_config.is_some(),
                            description.audio_config.is_some(),
                            description.subscribers.len(),
                        ))
                    }
                    Err(StreamCenterError::StreamNotFound(_)) => state = None,
                    Err(error) => panic!("failed to describe {id}: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("timed out waiting for {id}, (video, audio, subscribers)={state:?}")
        });
    }

    async fn start() -> Self {
        Self::start_with_auth(None).await
    }

    async fn controlled_playback(
        &self,
        url: &str,
        stream: &str,
        codec: VideoCodecCommon,
        publisher: RtspClient<impl WireTap>,
        player: RtspClient<impl WireTap>,
        on_playing: impl AsyncFnOnce(&mpsc::Sender<ClientControl>),
    ) {
        let (pub_control, pub_rx) = mpsc::channel(4);
        let (frames, publishing) = start_publisher(url, publisher, Some(pub_rx));
        let mut sequence = fixtures::build_codec_opus_sequence(codec);
        let trailing = sequence.split_off(4);
        send_frames(&frames, sequence).await;
        self.wait_for(stream, both_tracks).await;

        let (play_control, play_rx) = mpsc::channel(4);
        let (mut received, mut playing) = start_player(url, player, Some(play_rx));
        self.wait_for(stream, subscribed).await;
        wait_for_video_and_opus(&mut received, codec, &mut playing).await;

        // A live keyframe satisfies any PLI pending during the startup
        // cooldown. Hold it until the control round trip has completed,
        // then verify that the player receives the second keyframe too.
        on_playing(&play_control).await;
        send_frames(&frames, trailing).await;
        wait_for_video_and_opus(&mut received, codec, &mut playing).await;
        play_control.send(ClientControl::Stop).await.unwrap();
        assert!(finish(playing).await.frames_received >= 3);
        pub_control.send(ClientControl::Stop).await.unwrap();
        assert!(finish(publishing).await.frames_published >= 4);
    }
}

fn start_publisher(
    url: &str,
    client: RtspClient<impl WireTap>,
    mut controls: Option<mpsc::Receiver<ClientControl>>,
) -> (mpsc::Sender<MediaFrame>, SessionTask) {
    let (tx, mut rx) = mpsc::channel(32);
    let url = url.to_owned();
    let task = tokio::spawn(async move { client.push(&url, &mut rx, controls.as_mut()).await });
    (tx, task)
}

fn start_player(
    url: &str,
    client: RtspClient<impl WireTap>,
    mut controls: Option<mpsc::Receiver<ClientControl>>,
) -> (Receiver<SequencedMediaFrame>, SessionTask) {
    let (mut sink, rx) = frame_channel(64);
    let url = url.to_owned();
    let task = tokio::spawn(async move {
        match controls.as_mut() {
            Some(ctrl) => client.pull(&url, &mut sink, Some(ctrl)).await,
            None => client.pull_into_sink(&url, &mut sink).await,
        }
    });
    (rx, task)
}

async fn send_frames(tx: &mpsc::Sender<MediaFrame>, frames: Vec<MediaFrame>) {
    for frame in frames {
        tx.send(frame).await.unwrap();
    }
}

async fn finish(task: SessionTask) -> RtspSessionReport {
    tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .expect("RTSP client timed out")
        .expect("RTSP client task panicked")
        .expect("RTSP session failed")
}

fn both_tracks(stream: &StreamDescription) -> bool {
    stream.video_config.is_some() && stream.audio_config.is_some()
}

fn subscribed(stream: &StreamDescription) -> bool {
    !stream.subscribers.is_empty()
}

// Replay can deliver a keyframe before the audio packet arrives. Only stop the
// clients after the receiver has observed both negotiated tracks.
async fn wait_for_video_and_opus(
    rx: &mut Receiver<SequencedMediaFrame>,
    codec: VideoCodecCommon,
    playing: &mut SessionTask,
) {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mut video, mut opus) = (false, false);
        while let Some(item) = rx.next().await {
            video |= item.frame.is_video_key_frame() && item.frame.video_codec_id() == Some(codec);
            opus |= item.frame.audio_codec_id() == Some(AudioCodecCommon::OPUS);
            if video && opus {
                return;
            }
        }
        let result = playing.await.expect("RTSP player task panicked");
        let report = result.unwrap_or_else(|err| {
            panic!("RTSP player for {codec:?} failed: {}", yams_diagnostics::DiagnosticReport::capture(&err))
        });
        panic!("RTSP {codec:?} session ended early, video={video}, opus={opus}, RTP packets={}, frames={}", report.rtp_packets_received, report.frames_received);
    })
    .await
    .expect("timed out waiting for RTSP playback");
}

#[path = "../../utils/tests/support/blocked.rs"]
mod blocked;

#[tokio::test]
async fn stop_interrupts_a_blocked_rtsp_sink() {
    let env = TestRtspEnv::start().await;
    let url = format!("rtsp://{}/live/blocked", env.addr);
    let (frames, publisher) = start_publisher(&url, RtspClient::default(), None);
    let mut seq = fixtures::build_codec_opus_sequence(VideoCodecCommon::VP8);
    let tail = seq.split_off(4);
    send_frames(&frames, seq).await;
    env.wait_for("blocked", both_tracks).await;
    let (mut sink, started) = blocked::blocked_sink();
    let (stop, mut commands) = mpsc::channel(1);
    let player = tokio::spawn(async move {
        RtspClient::default()
            .pull(&url, &mut sink, Some(&mut commands))
            .await
    });
    env.wait_for("blocked", subscribed).await;
    send_frames(&frames, tail).await;
    tokio::time::timeout(Duration::from_secs(4), started)
        .await
        .unwrap()
        .unwrap();
    stop.send(ClientControl::Stop).await.unwrap();
    finish(player).await;
    drop(frames);
    finish(publisher).await;
}
