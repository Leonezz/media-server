//! Opus loopback fixtures. Complete each DTLS handshake before measuring
//! delivery so signaling failures cannot look like missing audio.
use std::time::{Duration, Instant};

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapEvent, TapHandshakeEvent, WireTap},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use stream_center::gop::MediaFrame;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time,
};
use webrtc_client::{
    client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WhepSignalingMode},
    errors::WebRtcClientResult,
};

use super::services;

fn make_test_opus_frame(ts_ms: u64, payload: &[u8]) -> stream_center::gop::MediaFrame {
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    // Code 0, stereo, 20 ms at 48 kHz. The rest is a transport marker.
    let mut packet = vec![0xfc];
    packet.extend_from_slice(payload);
    stream_center::gop::MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: packet.into(),
    }
}

struct HandshakeTap {
    events: MemoryTap,
    ready: Option<oneshot::Sender<()>>,
}

impl WireTap for HandshakeTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if matches!(
            event,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished { .. })
        ) && let Some(ready) = self.ready.take()
        {
            let _ = ready.send(());
        }
        self.events.on_event(now, event);
    }
}

struct Peer {
    events: MemoryTap,
    control: mpsc::Sender<ClientControl>,
    task: JoinHandle<WebRtcClientResult<webrtc_client::WebRtcSessionReport>>,
}

impl Peer {
    async fn connect<F>(
        role: &str,
        run: impl FnOnce(HandshakeTap, mpsc::Receiver<ClientControl>) -> F,
    ) -> Self
    where
        F: Future<Output = WebRtcClientResult<webrtc_client::WebRtcSessionReport>> + Send + 'static,
    {
        let events = MemoryTap::new();
        let (ready, established) = oneshot::channel();
        let (control, rx) = mpsc::channel(4);
        let tap = HandshakeTap {
            events: events.clone(),
            ready: Some(ready),
        };
        let mut task = tokio::spawn(run(tap, rx));
        tokio::select! {
            result = &mut task => panic!("{role} ended before DTLS: {result:?}"),
            result = established => {
                if result.is_err() {
                    panic!("{role} handshake failed: {:?}", task.await);
                }
            }
            _ = time::sleep(Duration::from_secs(10)) => panic!("{role} DTLS timed out"),
        }
        Self {
            events,
            control,
            task,
        }
    }

    async fn stop(self) {
        self.control.send(ClientControl::Stop).await.unwrap();
        time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("peer did not stop")
            .unwrap()
            .unwrap();
    }
}

pub(super) enum Output {
    FuturesSink,
    TokioChannel,
}

pub(super) struct Loopback {
    services: services::Services,
    pub http_port: u16,
    publisher: Peer,
    player: Peer,
    input: mpsc::Sender<MediaFrame>,
    output: BoxStream<'static, MediaFrame>,
}

impl Loopback {
    pub async fn start(
        stream: &str,
        transport_policy: IceTransportPolicy,
        whep_mode: WhepSignalingMode,
        output: Output,
    ) -> Self {
        Self::connect(
            services::start().await,
            stream,
            WebRtcClientConfig {
                transport_policy,
                ..Default::default()
            },
            WebRtcClientConfig {
                whep_mode,
                ..Default::default()
            },
            output,
        )
        .await
    }

    pub(super) async fn connect(
        services: services::Services,
        stream: &str,
        publisher_config: WebRtcClientConfig,
        player_config: WebRtcClientConfig,
        output: Output,
    ) -> Self {
        let http_port = services.port;
        let url = |role| format!("http://127.0.0.1:{http_port}/webrtc/v1/{role}/live/{stream}");
        let whip = url("whip");
        let (input, frames) = mpsc::channel(64);
        input.send(make_test_opus_frame(0, b"SEED")).await.unwrap();
        let publisher = Peer::connect("WHIP", |tap, rx| async move {
            WebRtcClient::new(publisher_config)
                .with_tap(tap)
                .push(&whip, frames, Some(rx))
                .await
        })
        .await;

        // WHIP is registered now. A WHEP 404 is a real failure.
        let whep = url("whep");
        let client = WebRtcClient::new(player_config);
        let (player, output) = match output {
            Output::FuturesSink => {
                let (mut sink, frames) = frame_channel(64);
                let player = Peer::connect("WHEP", |tap, rx| async move {
                    client
                        .with_tap(tap)
                        .pull_into_sink(&whep, &mut sink, Some(rx))
                        .await
                })
                .await;
                (player, frames.map(|item| item.frame).boxed())
            }
            Output::TokioChannel => {
                let (tx, mut frames) = mpsc::channel(64);
                let player = Peer::connect("WHEP", |tap, rx| async move {
                    client.with_tap(tap).pull(&whep, tx, Some(rx)).await
                })
                .await;
                (
                    player,
                    stream::poll_fn(move |cx| frames.poll_recv(cx)).boxed(),
                )
            }
        };
        Self {
            services,
            http_port,
            publisher,
            player,
            input,
            output,
        }
    }

    pub async fn expect_opus(&mut self, payload: &[u8]) {
        let mut ts_ms = 0;
        let mut tick = time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        time::timeout(Duration::from_secs(6), async {
            loop {
                tokio::select! {
                    item = self.output.next() => {
                        if let MediaFrame::Audio { payload: audio, .. } = item.expect("WHEP ended before Opus")
                            && audio.strip_prefix(&[0xfc]) == Some(payload)
                        {
                            return;
                        }
                    }
                    _ = tick.tick() => {
                        ts_ms += 20;
                        self.input.try_send(make_test_opus_frame(ts_ms, payload)).expect("WHIP stopped consuming Opus");
                    }
                }
            }
        }).await.expect("no matching Opus after DTLS");
    }

    pub fn publisher_tap(&self) -> &MemoryTap {
        &self.publisher.events
    }

    pub fn player_tap(&self) -> &MemoryTap {
        &self.player.events
    }

    pub async fn stop(self) {
        self.player.stop().await;
        self.publisher.stop().await;
        self.services.tasks.shutdown().await;
    }
}
