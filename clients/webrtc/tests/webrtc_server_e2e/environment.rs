//! Shared loopback services and session setup for the WebRTC integration suite.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use client_utils::{http::HttpClientBackend, sink::ClientControl, tap::WireTap};
use codec_common::video::VideoCodecCommon;
use futures::future::BoxFuture;
use http_server::{config::HttpServerConfig, server::HttpServer};
use media_core::MediaFrame;
use observability::ObservabilityHub;
use server_utils::{
    auth::SharedAuthMiddleware,
    contracts::webrtc::{IceMode, IceServerConfig},
    service_bus::ServiceBus,
};
use stream_center::{
    errors::StreamCenterError,
    stream_center::{StreamCenter, StreamCenterHandle},
};
use stream_types::StreamIdentifier;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::sleep};
use tokio_util::sync::CancellationToken;
use webrtc_client::{
    client::WebRtcClient,
    errors::{WebRtcClientError, WebRtcClientResult},
};
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

use super::media::{build_video_opus_generator, make_opus_frame};

pub(super) struct TestWebRtcEnv {
    pub(super) http_port: u16,
    center: StreamCenterHandle,
}

impl TestWebRtcEnv {
    pub(super) async fn start(
        ice_mode: IceMode,
        enable_tcp: bool,
        ice_servers: Vec<IceServerConfig>,
        auth: Option<SharedAuthMiddleware>,
    ) -> Self {
        let hub = ObservabilityHub::noop();
        let mut stream_center = StreamCenter::with_observability(hub.clone());
        let sc_tx = stream_center.handle();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let service_bus = ServiceBus::new();
        let webrtc_server = WebRtcServer::new(
            WebRtcServerConfig {
                enable: true,
                address: "127.0.0.1".to_owned(),
                port: 0,
                candidate_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ice_mode,
                enable_tcp,
                ice_servers: ice_servers.clone(),
                ice_timeout_ms: 15_000,
                ..Default::default()
            },
            sc_tx.clone(),
            service_bus.clone(),
        )
        .unwrap()
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
        tokio::spawn(webrtc_server.run_until(CancellationToken::new()));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let http_port = listener.local_addr().unwrap().port();
        let mut http_server = HttpServer::new(
            HttpServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: http_port,
                workers: 2,
            },
            sc_tx.clone(),
            service_bus,
        )
        .with_observability(hub)
        .with_ice_servers(ice_servers);
        if let Some(auth_mw) = auth {
            http_server = http_server.with_auth(auth_mw);
        }
        tokio::spawn(async move {
            let _ = http_server.serve_with_listener(listener).await;
        });

        Self {
            http_port,
            center: sc_tx,
        }
    }

    pub(super) async fn wait_for_publication(&self, app: &str, name: &str) {
        let stream = StreamIdentifier::new(app.to_owned(), name.to_owned()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match self.center.describe(&stream).await {
                    Ok(description) => {
                        assert!(description.has_audio && description.has_video);
                        return;
                    }
                    Err(StreamCenterError::StreamNotFound(_)) => {
                        sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("failed to describe WHIP publication: {error}"),
                }
            }
        })
        .await
        .expect("WHIP publication was not registered");
    }

    pub(super) fn whip_url(&self, app: &str, stream: &str) -> String {
        format!(
            "http://127.0.0.1:{}/webrtc/v1/whip/{app}/{stream}",
            self.http_port
        )
    }

    pub(super) fn whep_url(&self, app: &str, stream: &str) -> String {
        format!(
            "http://127.0.0.1:{}/webrtc/v1/whep/{app}/{stream}",
            self.http_port
        )
    }
}

/// A single video track and Opus, initially primed with both configs and frames.
pub(super) struct Publisher {
    input: mpsc::Sender<MediaFrame>,
    control: mpsc::Sender<ClientControl>,
    task: JoinHandle<WebRtcClientResult<()>>,
    keyframe: Box<dyn Fn(u64) -> MediaFrame + Send>,
}

impl Publisher {
    pub(super) async fn start<B: HttpClientBackend, T: WireTap>(
        client: WebRtcClient<B, T>,
        url: String,
        codec: VideoCodecCommon,
        capacity: usize,
    ) -> Self {
        let (input, frames) = mpsc::channel(capacity);
        let (control, commands) = mpsc::channel(4);
        let (initial, keyframe) = build_video_opus_generator(codec);
        for frame in initial {
            input.send(frame).await.unwrap();
        }
        let task = tokio::spawn(async move { client.push(&url, frames, Some(commands)).await });
        Self {
            input,
            control,
            task,
            keyframe,
        }
    }

    pub(super) fn tick(&self, timestamp_ms: u64, opus_tag: u8) {
        let _ = self.input.try_send((self.keyframe)(timestamp_ms));
        let _ = self.input.try_send(make_opus_frame(timestamp_ms, opus_tag));
    }

    pub(super) async fn stop(self) {
        let _ = self.control.send(ClientControl::Stop).await;
        drop(self.input);
        self.task.await.unwrap().unwrap();
    }
}

/// WHEP may race the WHIP POST. Each retry consumes its own receiver, so
/// commands must go to the sender for the attempt that delivered the frame.
pub(super) struct Player<C> {
    control: Arc<Mutex<Option<mpsc::Sender<C>>>>,
    task: JoinHandle<WebRtcClientResult<()>>,
}

impl<C: Send + 'static> Player<C> {
    pub(super) fn start<B: HttpClientBackend, T: WireTap, S: Send + 'static>(
        client: WebRtcClient<B, T>,
        url: String,
        mut sink: S,
        capacity: usize,
        pull: impl for<'a> Fn(
            &'a WebRtcClient<B, T>,
            &'a str,
            &'a mut S,
            mpsc::Receiver<C>,
        ) -> BoxFuture<'a, WebRtcClientResult<()>>
        + Send
        + 'static,
    ) -> Self {
        let control = Arc::new(Mutex::new(None));
        let current = control.clone();
        let task = tokio::spawn(async move {
            let mut retries = 79;
            loop {
                let (tx, rx) = mpsc::channel(capacity);
                *current.lock().unwrap() = Some(tx);
                match pull(&client, &url, &mut sink, rx).await {
                    Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                        if retries > 0 =>
                    {
                        retries -= 1;
                        sleep(Duration::from_millis(15)).await;
                    }
                    result => return result,
                }
            }
        });
        Self { control, task }
    }

    pub(super) fn control(&self) -> mpsc::Sender<C> {
        self.control
            .lock()
            .unwrap()
            .clone()
            .expect("active WHEP control channel")
    }

    pub(super) async fn join(self) {
        self.task.await.unwrap().unwrap();
    }
}
