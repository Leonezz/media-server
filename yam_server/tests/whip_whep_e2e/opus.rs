//! Opus loopback fixtures. Complete each DTLS handshake before measuring
//! delivery so signaling failures cannot look like missing audio.
use std::{
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, FuturesMpscMediaSink},
    tap::{MemoryTap, TapEvent, TapHandshakeEvent, WireTap},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use http_server::{config::HttpServerConfig, server::HttpServer};
use observability::ObservabilityHub;
use server_utils::service_bus::ServiceBus;
use stream_center::{gop::MediaFrame, stream_center::StreamCenter};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use webrtc_client::{
    client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WhepSignalingMode},
    errors::WebRtcClientResult,
};
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

use super::make_test_opus_frame;

async fn start_services() -> u16 {
    let (hub, _layer) = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let sc_tx = center.get_event_sender();
    tokio::spawn(async move { center.run().await.unwrap() });
    let bus = ServiceBus::new();
    let server = WebRtcServer::new(
        WebRtcServerConfig {
            enable: true,
            address: "127.0.0.1".into(),
            port: 0,
            candidate_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            enable_tcp: true,
            ice_timeout_ms: 10_000,
            ..Default::default()
        },
        sc_tx.clone(),
        bus.clone(),
    )
    .unwrap()
    .with_observability(hub.clone())
    .prepare()
    .await
    .unwrap();
    tokio::spawn(server.run_until(CancellationToken::new()));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let http = HttpServer::new(
        HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            workers: 2,
        },
        sc_tx,
        bus,
    )
    .with_observability(hub);
    tokio::spawn(async move { http.serve_with_listener(listener).await.unwrap() });
    port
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
    task: JoinHandle<WebRtcClientResult<()>>,
}

impl Peer {
    async fn connect<F>(
        role: &str,
        run: impl FnOnce(HandshakeTap, mpsc::Receiver<ClientControl>) -> F,
    ) -> Self
    where
        F: Future<Output = WebRtcClientResult<()>> + Send + 'static,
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
        let http_port = start_services().await;
        let url = |role| format!("http://127.0.0.1:{http_port}/webrtc/v1/{role}/live/{stream}");
        let whip = url("whip");
        let (input, frames) = mpsc::channel(64);
        input.send(make_test_opus_frame(0, b"SEED")).await.unwrap();
        let publisher = Peer::connect("WHIP", |tap, rx| async move {
            WebRtcClient::new(WebRtcClientConfig {
                transport_policy,
                ..Default::default()
            })
            .with_tap(tap)
            .push(&whip, frames, Some(rx))
            .await
        })
        .await;

        // WHIP is registered now. A WHEP 404 is a real failure.
        let whep = url("whep");
        let client = WebRtcClient::new(WebRtcClientConfig {
            whep_mode,
            ..Default::default()
        });
        let (player, output) = match output {
            Output::FuturesSink => {
                let (mut sink, frames) = FuturesMpscMediaSink::channel(64);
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
                            && audio.as_ref() == payload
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
    }
}
