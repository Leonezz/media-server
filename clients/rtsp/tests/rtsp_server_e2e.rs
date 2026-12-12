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

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use client_utils::{
    sink::{ClientControl, FuturesMpscMediaSink, SequencedMediaFrame},
    tap::WireTap,
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use futures::{StreamExt, channel::mpsc::Receiver};
use rtsp_client::{
    client::{RtspClient, RtspSessionReport},
    errors::RtspClientResult,
};
use rtsp_server::{config::RtspServerConfig, server::RtspServer};
use server_utils::auth::SharedAuthMiddleware;
use stream_center::{
    errors::StreamCenterError,
    events::{StreamCenterEvent, StreamDescription},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::StreamIdentifier,
};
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

type SessionTask = JoinHandle<RtspClientResult<RtspSessionReport>>;

struct TestRtspEnv {
    addr: SocketAddr,
    sc_tx: mpsc::UnboundedSender<StreamCenterEvent>,
}

impl TestRtspEnv {
    async fn start_with_auth(auth: Option<SharedAuthMiddleware>) -> Self {
        let mut stream_center = StreamCenter::new();
        let sc_tx = stream_center.get_event_sender();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut srv = RtspServer::new(
            sc_tx.clone(),
            RtspServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: addr.port(),
            },
        );
        if let Some(auth_mw) = auth {
            srv = srv.with_auth(auth_mw);
        }
        tokio::spawn(async move {
            let _ = srv.serve_with_listener(listener).await;
        });

        Self { addr, sc_tx }
    }

    // SETUP registers the stream before the first packets expose the codec
    // configuration used by DESCRIBE. PLAY creates the subscription later.
    async fn wait_for(&self, name: &str, ready: fn(&StreamDescription) -> bool) {
        let id = StreamIdentifier {
            app: "live".into(),
            stream_name: name.into(),
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match StreamCenter::describe(&self.sc_tx, &id).await {
                    Ok(description) if ready(&description) => return,
                    Ok(_) | Err(StreamCenterError::StreamNotFound(_)) => {}
                    Err(error) => panic!("failed to describe {id}: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {id}"));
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
        commands: impl IntoIterator<Item = ClientControl>,
    ) {
        let (pub_control, pub_rx) = mpsc::channel(4);
        let (frames, publishing) = start_publisher(url, publisher, Some(pub_rx));
        let mut sequence = fixtures::build_codec_opus_sequence(codec);
        let trailing = sequence.split_off(4);
        send_frames(&frames, sequence).await;
        self.wait_for(stream, both_tracks).await;

        let (play_control, play_rx) = mpsc::channel(4);
        let (mut received, playing) = start_player(url, player, Some(play_rx));
        self.wait_for(stream, subscribed).await;
        send_frames(&frames, trailing).await;
        wait_for_video_and_opus(&mut received, codec).await;

        for command in commands {
            play_control.send(command).await.unwrap();
        }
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
    let (mut sink, rx) = FuturesMpscMediaSink::channel(64);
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
async fn wait_for_video_and_opus(rx: &mut Receiver<SequencedMediaFrame>, codec: VideoCodecCommon) {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mut video, mut opus) = (false, false);
        while let Some(item) = rx.next().await {
            video |= item.frame.is_video_key_frame() && item.frame.video_codec_id() == Some(codec);
            opus |= item.frame.audio_codec_id() == Some(AudioCodecCommon::OPUS);
            if video && opus {
                return;
            }
        }
        panic!("RTSP session ended before receiving both {codec:?} and Opus");
    })
    .await
    .expect("timed out waiting for RTSP playback");
}
