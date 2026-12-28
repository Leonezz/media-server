use std::{error::Error, io, net::SocketAddr, sync::Arc, time::Duration};

use http_server::{
    config::{MonitoringEndpointsInfo, MoqEndpointInfo, ProtocolEndpointInfo, ServerProtocolsInfo},
    node::NodeEvents,
    server::{HttpServer, NodeWatchDrain},
};
use media_event_dispatch::StateWriter;
use media_events::ServerState;
use observability::ObservabilityHub;
use rtsp_server::server::RtspServer;
use stream_center::stream_center::StreamCenter;
use stream_relay::{RelayListener, RelayService};
use tokio::{
    net::TcpListener,
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

pub mod cli;
pub mod config;
pub mod errors;
mod relay;
mod state;
pub use relay::relay_playback;
pub use state::ServerReader;

use config::AppConfig;
use errors::{AppError, AppResult};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const NODE_WATCH_GRACE: Duration = Duration::from_millis(250);
// Included in each stage's budget so aborting never grants a fresh deadline.
const REAP_RESERVE: Duration = Duration::from_millis(100);

/// Run until the host requests shutdown or a required service exits.
/// A failed stop source also triggers cleanup and is returned as the primary error.
pub async fn app_run(
    config: AppConfig,
    shutdown: impl Future<Output = io::Result<()>>,
) -> AppResult<()> {
    let obs_hub = ObservabilityHub::with_defaults();
    app_run_with_observability(config, obs_hub, shutdown).await
}

/// Like [`app_run`], using the host's observability hub.
pub async fn app_run_with_observability(
    config: AppConfig,
    obs_hub: ObservabilityHub,
    shutdown: impl Future<Output = io::Result<()>>,
) -> AppResult<()> {
    let _telemetry = observability::TelemetryRuntime::start(&obs_hub);
    tokio::pin!(shutdown);
    // Dropping the startup future releases any resources acquired so far.
    let app = tokio::select! {
        biased;
        signal = &mut shutdown => return signal.at(AppError::Signal),
        prepared = Application::start(config, obs_hub) => prepared?,
    };
    app.run_until(shutdown).await
}

type Services = JoinSet<AppResult<&'static str>>;

// The center must remain available while the protocol tasks close their sessions.
struct Application {
    lifecycle: StateWriter<ServerState>,
    node_watch_drain: Option<NodeWatchDrain>,
    protocols: Services,
    center: Services,
    stop_protocols: CancellationToken,
    stop_center: CancellationToken,
    discovery: watch::Sender<ServerProtocolsInfo>,
    cmaf_packager: Option<http_server::sessions::cmaf_packager::CmafPackagerManager>,
    cert_rotations: Vec<tokio::task::AbortHandle>,
}

async fn bind_tcp(
    name: &'static str,
    endpoint: &config::Service<SocketAddr>,
    adopted: Option<TcpListener>,
) -> AppResult<(Option<TcpListener>, ProtocolEndpointInfo)> {
    let enabled = endpoint.enable;
    if !enabled {
        return Ok((
            None,
            ProtocolEndpointInfo {
                enabled,
                port: endpoint.config.port(),
            },
        ));
    }
    let listener = match adopted {
        Some(listener) => listener,
        None => TcpListener::bind(endpoint.config)
            .await
            .map_err(|error| AppError::service(name, "bind", error))?,
    };
    let port = listener
        .local_addr()
        .map_err(|error| AppError::service(name, "local_address", error))?
        .port();
    Ok((Some(listener), ProtocolEndpointInfo { enabled, port }))
}

/// First take ownership of all prepared resources. Then start drivers together
/// and wait for each to reach its event loop before publishing discovery.
#[derive(Default)]
struct Startup {
    open: CancellationToken,
    ready: Vec<tokio::sync::oneshot::Receiver<()>>,
    running: Vec<tokio::sync::oneshot::Receiver<()>>,
}
impl Startup {
    fn spawn<E: Error + Diagnostic + Send + Sync + 'static>(
        &mut self,
        services: &mut Services,
        name: &'static str,
        serve: impl Future<Output = Result<(), E>> + Send + 'static,
    ) {
        let (ready, ack) = tokio::sync::oneshot::channel();
        self.ready.push(ack);
        let (started, running) = tokio::sync::oneshot::channel();
        self.running.push(running);
        let open = self.open.clone();
        services.spawn(async move {
            ready.send(()).map_err(|_| AppError::UnexpectedExit(name))?;
            open.cancelled().await;
            tokio::pin!(serve);
            let mut first_poll = Some(started);
            std::future::poll_fn(|cx| {
                let result = serve.as_mut().poll(cx);
                if result.is_pending()
                    && let Some(ack) = first_poll.take()
                {
                    // A closed receiver means startup itself was cancelled.
                    let _ = ack.send(());
                }
                result
            })
            .await
            .map_err(|error| AppError::service(name, "run", error))?;
            Ok(name)
        });
    }
    async fn release(self, app: &mut Application, info: ServerProtocolsInfo) -> AppResult<()> {
        Self::wait_for(app, self.ready).await?;
        self.open.cancel();
        Self::wait_for(app, self.running).await?;
        app.discovery.send_replace(info);
        app.transition(ServerState::Ready);
        Ok(())
    }
    async fn wait_for(
        app: &mut Application,
        acknowledgements: Vec<tokio::sync::oneshot::Receiver<()>>,
    ) -> AppResult<()> {
        for ack in acknowledgements {
            let exit = app.next_exit();
            tokio::pin!(exit);
            tokio::select! {
                biased;
                error = &mut exit => return Err(error),
                result = ack => {
                    // The only sender belongs to a supervised task. On failure
                    // it can drop before JoinSet publishes the task's result.
                    if result.is_err() {
                        return Err(exit.await);
                    }
                }
            }
        }
        Ok(())
    }
}

async fn prepare_tls(
    name: &'static str,
    source: &server_utils::tls::CertificateSource,
    alpn: Vec<Vec<u8>>,
) -> AppResult<server_utils::tls::ServerTlsAcceptor> {
    server_utils::tls::ServerTlsConfig::new(source.clone())
        .with_alpn(alpn)
        .with_san_names(vec!["localhost".to_owned()])
        .prepare()
        .await
        .map_err(|error| AppError::service(name, "tls_prepare", error))
}

fn withdraw(info: &mut ServerProtocolsInfo) {
    info.http.enabled = false;
    info.https.enabled = false;
    info.http3.enabled = false;
    info.rtmp.enabled = false;
    info.rtmps.enabled = false;
    info.rtsp.enabled = false;
    info.rtsps.enabled = false;
    info.webrtc_udp.enabled = false;
    info.moq.enabled = false;
    info.moq.object_relay_port = None;
    info.moq.cert_sha256_hashes.clear();
    info.srt.enabled = false;
    info.rist.enabled = false;
    info.gb28181.enabled = false;
}

impl Drop for Application {
    fn drop(&mut self) {
        self.discovery.send_modify(withdraw);
        for abort in &self.cert_rotations {
            abort.abort();
        }
        if let Some(packager) = &self.cmaf_packager {
            packager.shutdown();
        }
        self.stop_protocols.cancel();
        self.stop_center.cancel();
    }
}

impl Application {
    async fn start(mut config: AppConfig, obs_hub: ObservabilityHub) -> AppResult<Self> {
        let started_at = std::time::SystemTime::now();
        let node_events = (config.http_server.enable || config.https_server.enable)
            .then(|| NodeEvents::register(&mut config.media_events));
        let mut stream_center = StreamCenter::with_observability(obs_hub.clone())
            .with_media_events(config.media_events.clone());
        let tx = stream_center.handle();

        let auth = config.admission()?;

        // Every explicitly enabled endpoint is required. Keep the bound handles local until
        // preparation succeeds, so any early return rolls the whole startup back.
        let (rtmp_listener, rtmp) = bind_tcp(
            "RTMP",
            &config.rtmp_server,
            config.listeners.remove(&config::TcpEndpoint::Rtmp),
        )
        .await?;
        let rtmps_ep = config::Service {
            enable: config.rtmps_server.enable,
            config: config.rtmps_server.config.addr,
        };
        let (rtmps_listener, rtmps) = bind_tcp(
            "RTMPS",
            &rtmps_ep,
            config.listeners.remove(&config::TcpEndpoint::Rtmps),
        )
        .await?;
        let (rtsp_listener, rtsp) = bind_tcp(
            "RTSP",
            &config.rtsp_server,
            config.listeners.remove(&config::TcpEndpoint::Rtsp),
        )
        .await?;
        let rtsps_ep = config::Service {
            enable: config.rtsps_server.enable,
            config: config.rtsps_server.config.addr,
        };
        let (rtsps_listener, rtsps) = bind_tcp(
            "RTSPS",
            &rtsps_ep,
            config.listeners.remove(&config::TcpEndpoint::Rtsps),
        )
        .await?;
        let (http_listener, http) = bind_tcp(
            "HTTP",
            &config.http_server,
            config.listeners.remove(&config::TcpEndpoint::Http),
        )
        .await?;
        let https_ep = config::Service {
            enable: config.https_server.enable,
            config: config.https_server.config.addr,
        };
        let (https_listener, https) = bind_tcp(
            "HTTPS",
            &https_ep,
            config.listeners.remove(&config::TcpEndpoint::Https),
        )
        .await?;

        for listener in [
            &rtmp_listener,
            &rtmps_listener,
            &rtsp_listener,
            &rtsps_listener,
            &http_listener,
            &https_listener,
        ]
        .into_iter()
        .flatten()
        {
            config.check_relay_listener(RelayListener::Tcp(
                listener
                    .local_addr()
                    .map_err(|error| AppError::service("TCP", "local_address", error))?,
            ))?;
        }
        let rtmps_tls = if rtmps_listener.is_some() {
            Some(prepare_tls("RTMPS", &config.rtmps_server.config.certificate, Vec::new()).await?)
        } else {
            None
        };
        let rtsps_tls = if rtsps_listener.is_some() {
            Some(prepare_tls("RTSPS", &config.rtsps_server.config.certificate, Vec::new()).await?)
        } else {
            None
        };
        let https_tls = if https_listener.is_some() {
            Some(
                prepare_tls(
                    "HTTPS",
                    &config.https_server.config.certificate,
                    vec![b"h2".to_vec(), b"http/1.1".to_vec()],
                )
                .await?,
            )
        } else {
            None
        };
        let http3_socket = if https_tls.is_some() && config.https_server.config.http3_enable {
            let ip = https_listener
                .as_ref()
                .expect("https listener")
                .local_addr()
                .map_err(|error| AppError::service("HTTPS", "local_address", error))?
                .ip();
            let sock = tokio::net::UdpSocket::bind(SocketAddr::new(ip, https.port))
                .await
                .map_err(|error| AppError::service("HTTP3", "bind", error))?;
            Some(sock)
        } else {
            None
        };
        let http3 = ProtocolEndpointInfo {
            enabled: http3_socket.is_some(),
            port: https.port,
        };
        let moq = if let Some(cfg) = config.moq() {
            let startup = CancellationToken::new();
            let server = moq_server::server::MoqServer::new(cfg.clone(), tx.clone(), auth.clone())
                .with_observability(obs_hub.clone())
                .prepare(&startup)
                .await
                .map_err(|error| AppError::service("MoQ", "prepare", error))?;
            config.check_moq_listeners(
                cfg.address,
                server.bound_port(),
                server.object_relay_port(),
            )?;
            Some(server)
        } else {
            None
        };

        let webrtc = if config.webrtc_server.enable {
            let mut webrtc_cfg = config.webrtc_server.config.clone();
            webrtc_cfg.ice_tls = config.prepare_webrtc_ice_tls().await?;
            Some(
                webrtc_server::server::WebRtcServer::new(webrtc_cfg, tx.clone())
                    .with_observability(obs_hub.clone())
                    .prepare()
                    .await
                    .map_err(|error| AppError::service("WebRTC", "prepare", error))?,
            )
        } else {
            None
        };
        let gb28181 = if config.gb28181_server.enable {
            Some(
                gb28181_server::Gb28181Server::new(
                    config.gb28181_server.config.clone(),
                    tx.clone(),
                    auth.clone(),
                )
                .with_observability(obs_hub.clone())
                .prepare()
                .await
                .map_err(|error| AppError::service("GB28181", "prepare", error))?,
            )
        } else {
            None
        };

        let srt = if let Some(cfg) = config.srt() {
            let server = srt_server::PreparedSrtServer::bind(
                cfg.clone(),
                tx.clone(),
                auth.clone(),
                Some(obs_hub.clone()),
            )
            .await
            .map_err(|error| AppError::service("SRT", "prepare", error))?;
            config.check_relay_listener(RelayListener::Srt(server.local_addr()))?;
            Some(server)
        } else {
            None
        };

        let rist = if let Some(cfg) = config.rist() {
            let server = rist_server::PreparedRistServer::bind(
                cfg.clone(),
                tx.clone(),
                auth.clone(),
                Some(obs_hub.clone()),
            )
            .await
            .map_err(|error| AppError::service("RIST", "prepare", error))?;
            config.check_relay_listener(RelayListener::Rist(server.local_addr()))?;
            if let Some(rtcp_addr) = server.rtcp_local_addr() {
                config.check_relay_listener(RelayListener::Rist(rtcp_addr))?;
            }
            Some(server)
        } else {
            None
        };

        let hashes = moq.as_ref().map(|s| s.cert_hashes_handle());
        let info = ServerProtocolsInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            rtmp,
            rtmps,
            rtsp,
            rtsps,
            http,
            https,
            http3,
            webrtc_udp: ProtocolEndpointInfo {
                enabled: webrtc.is_some(),
                port: webrtc
                    .as_ref()
                    .map_or(config.webrtc_server.config.port, |s| s.bound_port()),
            },
            moq: MoqEndpointInfo {
                enabled: moq.is_some(),
                port: moq
                    .as_ref()
                    .map_or(config.moq_server.config.port, |s| s.bound_port()),
                object_relay_port: moq.as_ref().and_then(|s| s.object_relay_port()),
                webtransport_path: config.moq_server.config.webtransport_path,
                cert_sha256_hashes: hashes
                    .as_ref()
                    .map_or_else(Vec::new, |h| h.current_sha256_hashes()),
            },
            srt: ProtocolEndpointInfo {
                enabled: srt.is_some(),
                port: srt
                    .as_ref()
                    .map_or(config.srt_server.config.port, |s| s.bound_port()),
            },
            rist: ProtocolEndpointInfo {
                enabled: rist.is_some(),
                port: rist
                    .as_ref()
                    .map_or(config.rist_server.config.port, |s| s.bound_port()),
            },
            gb28181: ProtocolEndpointInfo {
                enabled: gb28181.is_some(),
                port: gb28181
                    .as_ref()
                    .map_or(config.gb28181_server.config.sip_port, |s| {
                        s.bound_sip_port()
                    }),
            },
            monitoring: Some(MonitoringEndpointsInfo {
                service_name: config.observability.otlp.service_name,
                otlp_enable: config.observability.otlp.enabled,
                otlp_endpoint: config.observability.otlp.endpoint.public_url().to_owned(),
                prometheus_url: config.observability.prometheus_url,
                grafana_url: config.observability.grafana_url,
                grafana_embed_url: config.observability.grafana_embed_url,
                jaeger_url: config.observability.jaeger_url,
            }),
        };
        let mut starting = info.clone();
        withdraw(&mut starting);
        let (discovery, endpoints) = watch::channel(starting);
        let mut startup = Startup::default();
        let mut http_server = http_listener
            .map(|listener| {
                HttpServer::try_new(
                    listener,
                    tx.clone(),
                    webrtc.as_ref().map(|s| s.signaling()),
                    auth.clone(),
                )
                .map_err(|error| AppError::service("HTTP", "prepare", error))
            })
            .transpose()?;
        let mut https_server = https_listener
            .zip(https_tls)
            .map(|(listener, acceptor)| {
                let h3_resolver = acceptor.resolver().clone();
                HttpServer::try_new(
                    listener,
                    tx.clone(),
                    webrtc.as_ref().map(|s| s.signaling()),
                    auth.clone(),
                )
                .map(|s| (s.with_tls(acceptor), h3_resolver))
                .map_err(|error| AppError::service("HTTPS", "prepare", error))
            })
            .transpose()?;
        let shared_packager = (http_server.is_some() || https_server.is_some()).then(|| {
            http_server::sessions::cmaf_packager::CmafPackagerManager::new(
                config.cmaf_packager.clone(),
            )
        });
        let shared_vod_archive = if http_server.is_some() || https_server.is_some() {
            let vod_service = if http_server.is_some() {
                "HTTP"
            } else {
                "HTTPS"
            };
            config
                .vod_archive
                .map(http_server::sessions::vod::VodArchiveManager::try_new)
                .transpose()
                .map_err(|error| AppError::service(vod_service, "prepare_vod", error))?
                .map(Arc::new)
        } else {
            None
        };
        let shared_capacity = HttpServer::default_capacity();
        let mut app = Self {
            lifecycle: StateWriter::new(ServerState::Starting, config.media_events.clone()),
            node_watch_drain: node_events
                .as_ref()
                .map(|_| shared_capacity.node_watch_drain()),
            protocols: JoinSet::new(),
            center: JoinSet::new(),
            stop_protocols: CancellationToken::new(),
            stop_center: CancellationToken::new(),
            discovery,
            cmaf_packager: shared_packager.clone(),
            cert_rotations: Vec::new(),
        };
        for acceptor in [&rtmps_tls, &rtsps_tls].into_iter().flatten() {
            if let Some(handle) = acceptor
                .resolver()
                .spawn_ephemeral_rotation(app.stop_protocols.clone())
            {
                app.cert_rotations.push(handle.abort_handle());
            }
        }
        if let Some((_, h3_resolver)) = &https_server
            && let Some(handle) = h3_resolver
                .clone()
                .spawn_ephemeral_rotation(app.stop_protocols.clone())
        {
            app.cert_rotations.push(handle.abort_handle());
        }

        let stop = app.stop_center.clone();
        startup.spawn(&mut app.center, "StreamCenter", async move {
            stream_center.run_until(stop.cancelled()).await
        });

        let relay_count = config.relays.len();
        let relay = (relay_count > 0).then(|| {
            RelayService::with_media_events(tx.clone(), config.relays, config.media_events)
        });
        let listeners = state::listeners(&info);
        let reader = ServerReader {
            streams: tx.reader(),
            relays: relay.as_ref().map(|service| service.handle().reader()),
            instance_id: uuid::Uuid::now_v7(),
            started_at,
            listeners: listeners.clone(),
            lifecycle: app.lifecycle.reader(),
        };
        if let Some(events) = node_events {
            let node = events.endpoint(reader.clone());
            http_server = http_server.map(|server| server.with_node(node.clone()));
            https_server =
                https_server.map(|(server, h3_resolver)| (server.with_node(node), h3_resolver));
        }
        let reader = config.state_reader.map(|sender| (sender, reader));
        let playback = relay.as_ref().map(relay_playback).unwrap_or_default();
        if let Some(service) = relay {
            let management = std::sync::Arc::new(relay::Management(service.handle()));
            http_server =
                http_server.map(|server| server.with_relay_management(management.clone()));
            https_server = https_server.map(|(server, h3_resolver)| {
                (server.with_relay_management(management), h3_resolver)
            });
            let stop = app.stop_protocols.clone();
            let mut ready = app.discovery.subscribe();
            startup.spawn(&mut app.protocols, "Relay", async move {
                // Delay external side effects until all listeners and the center
                // have acknowledged startup and discovery is published.
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(()),
                    result = ready.changed() => {
                        if result.is_err() {
                            return Ok(());
                        }
                    }
                }
                service.run_until(stop).await
            });
        }

        if let Some(listener) = rtmp_listener {
            let server = rtmp_server::server::RtmpServer::new(
                listener,
                config.rtmp_session.clone(),
                tx.clone(),
                auth.clone(),
            )
            .with_playback(playback.clone())
            .with_observability(obs_hub.clone());
            startup.spawn(
                &mut app.protocols,
                "RTMP",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some((listener, acceptor)) = rtmps_listener.zip(rtmps_tls) {
            let server = rtmp_server::server::RtmpServer::new(
                listener,
                config.rtmp_session,
                tx.clone(),
                auth.clone(),
            )
            .with_playback(playback.clone())
            .with_tls(acceptor)
            .with_observability(obs_hub.clone());
            startup.spawn(
                &mut app.protocols,
                "RTMPS",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        // Both listeners share admission, playback and diagnostics. Only a
        // plain listener can SETUP an IPv4 multicast group (RTSPS returns 461).
        let rtsp_service = |listener| {
            RtspServer::new(listener, tx.clone(), auth.clone())
                .with_playback(playback.clone())
                .with_observability(obs_hub.clone())
        };
        if let Some(listener) = rtsp_listener {
            let mut server = rtsp_service(listener);
            if let Some(multicast) = config.rtsp_multicast {
                server = server.with_multicast(multicast);
            }
            startup.spawn(
                &mut app.protocols,
                "RTSP",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some((listener, acceptor)) = rtsps_listener.zip(rtsps_tls) {
            let server = rtsp_service(listener).with_tls(acceptor);
            startup.spawn(
                &mut app.protocols,
                "RTSPS",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = moq {
            startup.spawn(
                &mut app.protocols,
                "MoQ",
                server
                    .with_playback(playback.clone())
                    .run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = srt {
            startup.spawn(
                &mut app.protocols,
                "SRT",
                server
                    .with_playback(playback.clone())
                    .run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = rist {
            startup.spawn(
                &mut app.protocols,
                "RIST",
                server
                    .with_playback(playback.clone())
                    .run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = webrtc {
            startup.spawn(
                &mut app.protocols,
                "WebRTC",
                server
                    .with_playback(playback.clone())
                    .run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = gb28181 {
            startup.spawn(
                &mut app.protocols,
                "GB28181",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = http_server {
            let mut server = server
                .with_shared_cmaf_packager(
                    shared_packager
                        .clone()
                        .expect("shared packager created when HTTP enabled"),
                )
                .with_capacity(shared_capacity.clone())
                .with_playback(playback.clone())
                .with_httpfmp4_config(config.httpfmp4_config)
                .with_protocols_watch(endpoints.clone())
                .with_observability(obs_hub.clone());
            if let Some(vod) = &shared_vod_archive {
                server = server.with_shared_vod_archive(vod.clone());
            }
            if let Some(handle) = &hashes {
                let handle = handle.clone();
                server = server
                    .with_moq_cert_hashes_getter(Arc::new(move || handle.current_sha256_hashes()));
            }
            startup.spawn(
                &mut app.protocols,
                "HTTP",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some((server, h3_resolver)) = https_server {
            let mut server = server
                .with_shared_cmaf_packager(
                    shared_packager
                        .clone()
                        .expect("shared packager created when HTTPS enabled"),
                )
                .with_capacity(shared_capacity.clone())
                .with_playback(playback)
                .with_httpfmp4_config(config.httpfmp4_config)
                .with_protocols_watch(endpoints)
                .with_observability(obs_hub);
            if let Some(vod) = shared_vod_archive {
                server = server.with_shared_vod_archive(vod);
            }
            if let Some(handle) = hashes {
                server = server
                    .with_moq_cert_hashes_getter(Arc::new(move || handle.current_sha256_hashes()));
            }
            if let Some(udp_sock) = http3_socket {
                let h3 = http_server::h3::PreparedHttp3Server::from_resolver(
                    udp_sock,
                    h3_resolver,
                    server.context().clone(),
                )
                .map_err(|error| AppError::service("HTTP3", "prepare", error))?
                .with_capacity(shared_capacity);
                startup.spawn(
                    &mut app.protocols,
                    "HTTP3",
                    h3.run_until(app.stop_protocols.clone()),
                );
            }
            startup.spawn(
                &mut app.protocols,
                "HTTPS",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        startup.release(&mut app, info).await?;
        if let Some((sender, reader)) = reader {
            let _ = sender.send(reader);
        }
        let endpoints = listeners
            .iter()
            .map(state::announcement)
            .chain((relay_count > 0).then(|| format!("relay jobs {relay_count}")))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!(%endpoints, "enabled services ready");
        announce_ready(io::stdout().lock(), &endpoints);
        Ok(app)
    }

    async fn next_exit(&mut self) -> AppError {
        tokio::select! {
            Some(exit) = self.protocols.join_next() => unexpected_exit(exit),
            Some(exit) = self.center.join_next() => unexpected_exit(exit),
            else => AppError::UnexpectedExit("all services"),
        }
    }

    async fn run_until(mut self, stop: impl Future<Output = io::Result<()>>) -> AppResult<()> {
        let mut result = tokio::select! {
            signal = stop => signal.at(AppError::Signal),
            error = self.next_exit() => Err(error),
        };

        let started = Instant::now();
        self.discovery.send_modify(withdraw);
        self.transition(ServerState::Draining);
        // Reserve the final second for the center even when a protocol
        // cannot drain. Never wait unboundedly for a cancelled task to join.
        let deadline = started + SHUTDOWN_TIMEOUT;
        let protocol_deadline = deadline - SHUTDOWN_TIMEOUT / 5;
        // Give already authorized watchers a chance to hand the terminal
        // event to their transports. Never wait for a remote acknowledgement
        // or grant a fresh shutdown budget after the handoff.
        if result.is_ok()
            && let Some(watches) = self.node_watch_drain.take()
        {
            watches
                .drain_until((started + NODE_WATCH_GRACE).min(protocol_deadline))
                .await;
        }
        self.stop_protocols.cancel();
        if let Some(packager) = &self.cmaf_packager {
            packager.shutdown();
        }
        drain(
            &mut self.protocols,
            protocol_deadline,
            "protocols",
            &mut result,
        )
        .await;
        for abort in self.cert_rotations.drain(..) {
            abort.abort();
        }
        if let Some(packager) = self.cmaf_packager.take() {
            packager.shutdown_and_wait().await;
        }
        self.stop_center.cancel();
        drain(&mut self.center, deadline, "center", &mut result).await;

        // A protocol may still have been shutting down when the center took
        // over. Confirm outstanding joins against the original deadline.
        for (tasks, stage) in [
            (&mut self.protocols, "protocols"),
            (&mut self.center, "center"),
        ] {
            if !tasks.is_empty()
                && let Err(error) = join_until(tasks, deadline, stage, &mut result, true).await
            {
                log_failure!(
                    ERROR,
                    "server.reap",
                    &error,
                    error.reason(),
                    "Service shutdown ended with unconfirmed tasks"
                );
            }
        }
        self.transition(if result.is_ok() {
            ServerState::Stopped
        } else {
            ServerState::Failed
        });
        result
    }
}

// Discovery is already published. A closed status pipe must not tear down
// live services or bypass the normal shutdown path.
fn announce_ready(mut output: impl io::Write, endpoints: &str) {
    if let Err(error) = writeln!(output, "YAMS ready ({endpoints})") {
        log_failure!(
            WARN,
            "server.write_ready",
            &error,
            error.diagnostic_or("server.ready_output"),
            "Could not write the readiness message",
            stream = "stdout"
        );
    }
}

// Only the owner of the application result reports the first error. Later
// failures must remain visible even when shutdown was triggered by a failure.
fn record_shutdown_error(result: &mut AppResult<()>, stage: &'static str, error: AppError) {
    if result.is_ok() {
        *result = Err(error);
    } else if !error.already_reported() {
        log_failure!(
            WARN,
            "server.shutdown",
            &error,
            error.reason(),
            "Additional failure during shutdown",
            stage = stage
        );
    }
}

async fn drain(
    tasks: &mut Services,
    deadline: Instant,
    stage: &'static str,
    result: &mut AppResult<()>,
) {
    let graceful = deadline - REAP_RESERVE;
    if let Err(error) = join_until(tasks, graceful, stage, result, false).await {
        record_shutdown_error(result, stage, error);
        tasks.abort_all();
        // The final pass in run_until retains responsibility for any
        // unconfirmed tasks while the next stage makes progress.
        if join_until(tasks, deadline, stage, result, true)
            .await
            .is_err()
        {
            tracing::debug!(
                operation = "server.drain",
                stage,
                remaining = tasks.len(),
                "Aborted workers still under supervision"
            );
        }
    }
}

async fn join_until(
    tasks: &mut Services,
    deadline: Instant,
    stage: &'static str,
    result: &mut AppResult<()>,
    aborting: bool,
) -> AppResult<()> {
    timeout_at(deadline, async {
        while let Some(exit) = tasks.join_next().await {
            match exit {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => record_shutdown_error(result, stage, error),
                Err(join) if aborting && join.is_cancelled() => {}
                Err(join) => record_shutdown_error(result, stage, join.into()),
            }
        }
    })
    .await
    .ctx(AppError::ShutdownTimeout, |_| {
        frame!("server.drain", stage, aborting, remaining = tasks.len())
    })
}

#[track_caller]
fn unexpected_exit(exit: Result<AppResult<&'static str>, tokio::task::JoinError>) -> AppError {
    match exit {
        Err(err) => AppError::from(err),
        Ok(Err(err)) => err,
        Ok(Ok(name)) => AppError::UnexpectedExit(name),
    }
}

#[cfg(test)]
mod tests {
    mod node_http;

    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpStream, UdpSocket},
        time::timeout,
    };

    const LOCAL: &str = "127.0.0.1";

    fn local_config() -> AppConfig {
        AppConfig::load_with_env(Default::default(), |key| match key {
            "YAM_ACCESS_MODE" => Some("local-development".into()),
            "YAM_MOQ_ENABLE" | "YAM_WEBRTC_ENABLE" => Some("true".into()),
            "YAM_WEBRTC_CANDIDATE_IPS" => Some(LOCAL.into()),
            "YAM_MOQ_OBJECT_RELAY_PORT" => None,
            _ if key.ends_with("_ADDRESS") => Some(LOCAL.into()),
            _ if key.ends_with("_PORT") => Some("0".into()),
            _ => None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn host_stop_failure_preempts_startup_and_keeps_its_source() {
        let (sender, reader) = tokio::sync::oneshot::channel();
        let stop = async { Err(io::Error::from(io::ErrorKind::PermissionDenied)) };
        let error = app_run(local_config().with_state_reader(sender), stop)
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Signal(_)));
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&error)
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(reader.await.is_err());
    }

    #[tokio::test]
    async fn embedded_host_can_stop_a_ready_server_without_process_signals() {
        let (sender, ready) = tokio::sync::oneshot::channel();
        let config = local_config().with_state_reader(sender);
        let mut reader = None;
        let stop = async {
            let state = ready.await.unwrap();
            assert_eq!(state.server().unwrap().state.value, ServerState::Ready);
            reader = Some(state);
            Ok(())
        };
        timeout(Duration::from_secs(5), app_run(config, stop))
            .await
            .unwrap()
            .unwrap();
        let stopped = reader.unwrap().server().unwrap();
        assert_eq!(stopped.state.value, ServerState::Stopped);
        assert!(stopped.listeners.is_empty());
    }

    #[tokio::test]
    async fn missing_policy_invalid_topology_and_external_development_fail_before_bind() {
        let missing = AppConfig::load_with_env(Default::default(), |_| None).unwrap();
        let mut all_off = local_config();
        all_off.rtmp_server.enable = false;
        all_off.rtsp_server.enable = false;
        all_off.http_server.enable = false;
        all_off.webrtc_server.enable = false;
        all_off.moq_server.enable = false;
        let mut no_signaling = local_config();
        no_signaling.http_server.enable = false;
        let mut public = local_config();
        public.http_server.config.set_ip("0.0.0.0".parse().unwrap());
        for config in [missing, all_off, no_signaling, public] {
            let (sender, reader) = tokio::sync::oneshot::channel();
            assert!(matches!(
                Application::start(config.with_state_reader(sender), ObservabilityHub::noop())
                    .await,
                Err(AppError::InvalidConfig { .. })
            ));
            assert!(reader.await.is_err());
        }
    }
    #[tokio::test]
    async fn relay_rechecks_adopted_ports_and_releases_the_listener_on_rejection() {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let jobs = format!(
            r#"[{{"id":"self","direction":"pull","app":"live","stream":"copy","url":"rtmp://{addr}/live/in"}}]"#
        );
        let config = AppConfig::load_with_env(Default::default(), |key| match key {
            "YAM_ACCESS_MODE" => Some("local-development".into()),
            "YAM_RELAY_JOBS" => Some(jobs.clone().into()),
            "YAM_RTMP_PORT" => Some("0".into()),
            "YAM_HTTP_ENABLE" | "YAM_RTSP_ENABLE" => Some("false".into()),
            _ => None,
        })
        .unwrap()
        .with_tcp_listener(config::TcpEndpoint::Rtmp, listener)
        .unwrap();
        let result = Application::start(config, ObservabilityHub::noop()).await;
        assert!(
            matches!(result, Err(AppError::InvalidConfig { ref field, origin: "environment", .. }) if field == "relay.jobs")
        );
        TcpListener::bind(addr).await.unwrap();
    }

    #[tokio::test]
    async fn relay_only_host_cancels_stalled_http_before_shutting_down_the_center() {
        let upstream = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let addr = upstream.local_addr().unwrap();
        let jobs = format!(
            r#"[{{"id":"input","direction":"pull","app":"live","stream":"copy","url":"http://{addr}/live.flv"}}]"#
        );
        let config = AppConfig::load_with_env(Default::default(), |key| match key {
            "YAM_ACCESS_MODE" => Some("local-development".into()),
            "YAM_RELAY_JOBS" => Some(jobs.clone().into()),
            "YAM_RTMP_ENABLE" | "YAM_HTTP_ENABLE" | "YAM_RTSP_ENABLE" => Some("false".into()),
            _ => None,
        })
        .unwrap();
        let (sender, reader) = tokio::sync::oneshot::channel();
        drop(reader);
        let app = Application::start(config.with_state_reader(sender), ObservabilityHub::noop())
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            let (mut connection, _) = upstream.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(connection.read_buf(&mut request).await.unwrap() > 0);
            }
            app.run_until(async { Ok(()) }).await.unwrap();
            assert_eq!(connection.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_application_withdraws_discovery() {
        let (sender, state) = tokio::sync::oneshot::channel();
        let app = Application::start(
            local_config().with_state_reader(sender),
            ObservabilityHub::noop(),
        )
        .await
        .unwrap();
        let info = app.discovery.subscribe();
        let reader = state.await.unwrap();
        assert_eq!(reader.server().unwrap().state.value, ServerState::Ready);
        assert!(info.borrow().http.enabled);
        assert_eq!(info.borrow().moq.object_relay_port, None);
        drop(app);
        assert!(reader.server().is_none());
        assert!(!info.borrow().http.enabled);
        assert!(info.borrow().moq.cert_sha256_hashes.is_empty());
    }
    #[tokio::test]
    async fn adopted_http_reports_actual_port_and_drop_withdraws_it() {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = local_config();
        config.webrtc_server.enable = false;
        let (sender, state) = tokio::sync::oneshot::channel();
        let config = config
            .with_tcp_listener(config::TcpEndpoint::Http, listener)
            .unwrap()
            .with_state_reader(sender);
        let mut app = Application::start(config, ObservabilityHub::noop())
            .await
            .unwrap();
        assert_eq!(app.discovery.borrow().http.port, addr.port());
        let reader = state.await.unwrap();
        let ready = reader.server().unwrap();
        assert_eq!(ready.state.revision.0, 1);
        assert_eq!(ready.state.value, ServerState::Ready);
        assert!(ready.listeners.iter().any(|entry| entry.protocol
            == media_events::ListenerProtocol::Http
            && entry.port.get() == addr.port()));
        assert!(
            !ready
                .listeners
                .iter()
                .any(|entry| entry.protocol == media_events::ListenerProtocol::WebRtcUdp)
        );
        assert!(reader.relays.is_none());
        assert!(
            reader
                .streams
                .publications()
                .await
                .unwrap()
                .value
                .is_empty()
        );
        let capacity = reader.streams.capacity().await.unwrap();
        assert_eq!(capacity.publications.available, capacity.publications.limit);
        let response = request(addr.port(), "POST /webrtc/v1/whip/live/p").await;
        assert!(response.starts_with("HTTP/1.1 404"));
        // Hold one protocol until the read side has observed withdrawal.
        let draining = app.stop_protocols.clone();
        let (release, hold) = tokio::sync::oneshot::channel();
        app.protocols.spawn(async move {
            hold.await.unwrap();
            Ok("held protocol")
        });
        let (result, ()) = tokio::join!(app.run_until(async { Ok(()) }), async {
            draining.cancelled().await;
            let snapshot = reader.server().unwrap();
            assert_eq!(snapshot.state.revision.0, 2);
            assert_eq!(snapshot.state.value, ServerState::Draining);
            assert!(snapshot.listeners.is_empty());
            release.send(()).unwrap();
        });
        result.unwrap();
        let stopped = reader.server().unwrap();
        assert_eq!(stopped.instance_id, ready.instance_id);
        assert_eq!(stopped.started_at, ready.started_at);
        assert_eq!(stopped.state.revision.0, 3);
        assert_eq!(stopped.state.value, ServerState::Stopped);
        assert!(stopped.listeners.is_empty());
        assert!(matches!(
            reader.streams.capacity().await,
            Err(stream_center::errors::StreamCenterError::Closed)
        ));
        TcpListener::bind(addr).await.unwrap();
        let mismatch = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
        assert!(
            local_config()
                .with_tcp_listener(config::TcpEndpoint::Http, mismatch)
                .is_err()
        );
    }

    fn starting_app() -> (
        Application,
        watch::Receiver<ServerProtocolsInfo>,
        ServerProtocolsInfo,
    ) {
        let info = ServerProtocolsInfo::from_http_port(1234);
        let mut initial = info.clone();
        withdraw(&mut initial);
        let (discovery, read) = watch::channel(initial);
        let app = Application {
            lifecycle: StateWriter::new(ServerState::Starting, Default::default()),
            node_watch_drain: None,
            protocols: JoinSet::new(),
            center: JoinSet::new(),
            stop_protocols: CancellationToken::new(),
            stop_center: CancellationToken::new(),
            discovery,
            cmaf_packager: None,
            cert_rotations: Vec::new(),
        };
        (app, read, info)
    }

    #[tokio::test]
    async fn startup_reports_the_service_reason_without_formatting_the_cause() {
        use stream_center::errors::StreamCenterError;

        let (mut app, read, info) = starting_app();
        let mut startup = Startup::default();
        startup.spawn(&mut app.center, "StreamCenter", async {
            Err(StreamCenterError::InvalidLayer("PRIVATE_RID".into()))
        });
        let error = startup.release(&mut app, info).await.unwrap_err();
        assert!(
            matches!(yams_diagnostics::find_source::<StreamCenterError>(&error),
            Some(StreamCenterError::InvalidLayer(rid)) if rid == "PRIVATE_RID")
        );
        assert_eq!(error.reason().code(), "stream.invalid_layer");
        let message = error.public_message();
        for value in ["stream.invalid_layer", "service=StreamCenter", "stage=run"] {
            assert!(message.contains(value), "{message}");
        }
        assert!(!format!("{error:?} {message}").contains("PRIVATE_"));
        assert!(!read.borrow().http.enabled);
    }

    #[tokio::test]
    async fn panic_before_startup_ack_preserves_the_join_error_without_its_payload() {
        let (mut app, read, info) = starting_app();
        let mut startup = Startup::default();
        startup.spawn(&mut app.center, "test", async {
            panic!("PRIVATE_STARTUP_PANIC");
            #[allow(unreachable_code)]
            Ok::<(), io::Error>(())
        });
        let error = startup.release(&mut app, info).await.unwrap_err();
        assert!(matches!(error, AppError::Task(_)));
        assert!(
            yams_diagnostics::find_source::<tokio::task::JoinError>(&error)
                .unwrap()
                .is_panic()
        );
        let output = error.public_message();
        assert!(output.contains("task.panicked") && !output.contains("PRIVATE_"));
        assert!(!read.borrow().http.enabled);
    }

    #[tokio::test]
    async fn stalled_last_owner_blocks_discovery_and_driver_work() {
        let (mut app, read, info) = starting_app();
        let mut startup = Startup::default();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        startup.spawn(&mut app.protocols, "test", async move {
            let _ = tx.send(());
            std::future::pending::<io::Result<()>>().await
        });
        let (last, ready) = tokio::sync::oneshot::channel();
        startup.ready.push(ready);
        let release = startup.release(&mut app, info);
        tokio::pin!(release);
        tokio::select! {_=tokio::task::yield_now()=>{},_=&mut release=>panic!("premature readiness")}
        assert!(!read.borrow().http.enabled);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        last.send(()).unwrap();
        release.await.unwrap();
        rx.await.unwrap();
        assert!(read.borrow().http.enabled);
    }

    #[tokio::test]
    async fn closed_startup_ack_waits_for_the_owner_error() {
        // Dropping the sender can wake the supervisor before JoinSet has
        // published the failed task. Force this ordering for both owners.
        for center in [false, true] {
            let (mut app, read, info) = starting_app();
            let mut startup = Startup::default();
            let (notify, receiver) = tokio::sync::oneshot::channel();
            startup.running.push(receiver);
            let (finish, finishing) = tokio::sync::oneshot::channel();
            let workers = if center {
                &mut app.center
            } else {
                &mut app.protocols
            };
            workers.spawn(async move {
                finishing.await.unwrap();
                Err(AppError::service(
                    "test",
                    "run",
                    io::Error::new(io::ErrorKind::PermissionDenied, "PRIVATE_STARTUP"),
                ))
            });
            drop(notify);
            let release = startup.release(&mut app, info);
            tokio::pin!(release);
            assert!(futures::poll!(&mut release).is_pending());
            assert!(!read.borrow().http.enabled);
            finish.send(()).unwrap();
            let error = release.await.unwrap_err();
            assert!(matches!(error, AppError::Service { name: "test", .. }));
            let message = error.public_message();
            assert!(message.contains("io.permission_denied") && !message.contains("PRIVATE_"));
            assert!(!read.borrow().http.enabled);
        }
    }

    #[tokio::test]
    async fn driver_failure_before_first_wait_never_publishes_discovery() {
        let (mut app, read, info) = starting_app();
        let mut dispatch = media_event_dispatch::Dispatch::new();
        let (tx, inbox) = tokio::sync::mpsc::channel(1);
        let loss = dispatch.register([media_events::EventKind::Server], tx);
        app.lifecycle = StateWriter::new(ServerState::Starting, dispatch.into_reporter());
        let mut startup = Startup::default();
        startup.spawn(&mut app.protocols, "failed", async {
            Err(io::Error::other("startup failed"))
        });
        let error = startup.release(&mut app, info).await.unwrap_err();
        assert!(matches!(error, AppError::Service { name: "failed", .. }));
        assert!(yams_diagnostics::find_source::<io::Error>(&error).is_some());
        assert!(!read.borrow().http.enabled);
        drop(app);
        assert!(inbox.is_closed() && inbox.is_empty());
        assert_eq!(loss.pending(), 0);
    }

    fn capture_shutdown_logs() -> (
        yams_diagnostics::testing::LogBuffer,
        tracing::subscriber::DefaultGuard,
    ) {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    #[test]
    fn relay_failure_is_preserved_without_reporting_it_again_at_shutdown() {
        use stream_center::errors::StreamCenterError;
        let relay_failure = || {
            AppError::service(
                "Relay",
                "run",
                stream_relay::ServiceError::Release {
                    job_id: "ingress".into(),
                    source: Box::new(stream_relay::RelayError::Close(StreamCenterError::Closed)),
                },
            )
        };
        let (logs, _guard) = capture_shutdown_logs();
        let mut result = Ok(());
        record_shutdown_error(&mut result, "protocols", relay_failure());
        record_shutdown_error(&mut result, "protocols", relay_failure());
        let error = result.unwrap_err();
        assert!(error.already_reported());
        assert!(yams_diagnostics::find_source::<StreamCenterError>(&error).is_some());
        assert!(logs.contents().is_empty());
        assert!(
            !AppError::service(
                "Relay",
                "start",
                io::Error::from(io::ErrorKind::PermissionDenied)
            )
            .already_reported()
        );
    }

    #[test]
    fn readiness_is_best_effort_after_discovery_is_published() {
        let (logs, _guard) = capture_shutdown_logs();
        let mut bytes = Vec::new();
        announce_ready(&mut bytes, "HTTP 1234");
        assert_eq!(bytes, b"YAMS ready (HTTP 1234)\n");
        assert!(logs.contents().is_empty());

        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        announce_ready(writer, "HTTP 1234");
        let output = logs.contents();
        assert_eq!(output.matches("server.write_ready").count(), 1, "{output}");
        assert!(output.contains("io.broken_pipe"), "{output}");
        assert!(output.contains("stream=\"stdout\""), "{output}");
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_blocking_worker_is_reported_only_at_final_deadline() {
        let (logs, _guard) = capture_shutdown_logs();
        let (mut app, _, _) = starting_app();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        app.protocols.spawn_blocking(move || {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok("blocked")
        });
        running.await.unwrap();
        let run = app.run_until(async { Ok(()) });
        tokio::pin!(run);
        assert!(futures::poll!(&mut run).is_pending());
        tokio::time::advance(SHUTDOWN_TIMEOUT - SHUTDOWN_TIMEOUT / 5).await;
        assert!(futures::poll!(&mut run).is_pending());
        assert!(!logs.contents().contains("server.reap"));
        tokio::time::advance(SHUTDOWN_TIMEOUT / 5).await;
        let error = run.await.unwrap_err();
        release.send(()).unwrap();
        assert!(matches!(error, AppError::ShutdownTimeout(_)));
        let output = logs.contents();
        assert_eq!(output.matches("server.reap").count(), 1, "{output}");
        for field in ["stage=protocols", "aborting=true", "remaining=1"] {
            assert!(output.contains(field), "{output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_signal_survives_a_service_failure_and_a_drain_timeout() {
        let (logs, _guard) = capture_shutdown_logs();
        let (mut app, _, _) = starting_app();
        let shutdown = app.stop_protocols.clone();
        app.protocols.spawn(async move {
            shutdown.cancelled().await;
            Err(AppError::service(
                "HTTP",
                "run",
                io::Error::other("PRIVATE_CLEANUP"),
            ))
        });
        app.center.spawn(std::future::pending());
        let error = app
            .run_until(async {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "PRIVATE_SIGNAL",
                ))
            })
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Signal(_)));
        assert_eq!(error.reason().code(), "io.permission_denied");
        assert!(!format!("{error:?} {}", error.public_message()).contains("PRIVATE_"));
        let output = logs.contents();
        assert_eq!(
            output.matches("operation=\"server.shutdown\"").count(),
            2,
            "{output}"
        );
        assert!(output.contains("stage=center"), "{output}");
        for forbidden in [
            "PRIVATE_",
            "task.cancelled",
            "io.permission_denied",
            "server.reap",
        ] {
            assert!(!output.contains(forbidden), "{output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn early_protocol_shutdown_leaves_the_rest_of_the_deadline_for_the_center() {
        let (mut app, _, _) = starting_app();
        let stop = app.stop_center.clone();
        app.center.spawn(async move {
            stop.cancelled().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok("center")
        });
        app.run_until(async { Ok(()) }).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn slow_protocol_cannot_consume_the_centers_deadline() {
        let (mut app, _, _) = starting_app();
        let stop = app.stop_center.clone();
        let (drained, done) = tokio::sync::oneshot::channel();
        app.center.spawn(async move {
            stop.cancelled().await;
            drained.send(()).unwrap();
            Ok("center")
        });
        let blocked = app.protocols.spawn(std::future::pending());
        let started = Instant::now();
        let error = app.run_until(async { Ok(()) }).await.unwrap_err();
        assert!(matches!(error, AppError::ShutdownTimeout(_)));
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());
        let message = error.public_message();
        for field in ["server.shutdown_timeout", "stage=protocols", "remaining=1"] {
            assert!(message.contains(field), "{message}");
        }
        assert!(blocked.is_finished());
        assert!(started.elapsed() <= SHUTDOWN_TIMEOUT);
        done.await.unwrap();
    }

    async fn request(port: u16, request_line: &str) -> String {
        timeout(Duration::from_secs(3), async {
            let mut conn = TcpStream::connect((LOCAL, port)).await.unwrap();
            conn.write_all(format!("{request_line} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).await.unwrap();
            response
        }).await.expect("request did not complete")
    }

    #[tokio::test]
    async fn manual_relay_requires_opt_in_and_checks_the_revision_before_cleanup() {
        async fn call(
            port: u16,
            method: &str,
            path: &str,
            body: &str,
            revision: Option<&str>,
            status: u16,
        ) -> serde_json::Value {
            let mut conn = TcpStream::connect((LOCAL, port)).await.unwrap();
            let condition = revision
                .map(|v| format!("If-Match: \"{v}\"\r\n"))
                .unwrap_or_default();
            let req = format!(
                "{method} /rest/v1/relays{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\n{condition}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
            assert!(!response.contains("sensitive") && !response.contains("127.0.0.1"));
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            if body.is_empty() {
                return serde_json::Value::Null;
            }
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("cache-control: no-store")
            );
            serde_json::from_str(body).unwrap()
        }

        let upstream = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let jobs = ["camera", "alternate"].map(|template| serde_json::json!({
            "id": template, "activation":"manual", "direction":"pull", "app":"live", "stream":"out",
            "url":format!("http://{}/sensitive/{template}?token=sensitive",upstream.local_addr().unwrap())
        }));
        let jobs = serde_json::Value::Array(jobs.into());
        let new = r#"{"id":"demo","template":"camera"}"#;
        for enabled in [false, true] {
            let cfg = AppConfig::load_with_env(Default::default(), |k| match k {
                "YAM_ACCESS_MODE" => Some("local-development".into()),
                "YAM_ACCESS_LOCAL_RELAY_CONTROL" if enabled => Some("true".into()),
                "YAM_HTTP_PORT" => Some("0".into()),
                "YAM_RTMP_ENABLE" | "YAM_RTSP_ENABLE" => Some("false".into()),
                "YAM_RELAY_JOBS" => Some(jobs.to_string().into()),
                _ => None,
            })
            .unwrap();
            let app = Application::start(cfg, ObservabilityHub::noop())
                .await
                .unwrap();
            let port = app.discovery.borrow().http.port;
            timeout(Duration::from_secs(10), async {
                assert_eq!(
                    call(port, "GET", "", "", None, 200).await,
                    serde_json::json!([])
                );
                if !enabled {
                    call(port, "POST", "", new, None, 403).await;
                    return;
                }
                call(
                    port,
                    "POST",
                    "",
                    r#"{"id":"bad","template":"camera","url":"http://sensitive"}"#,
                    None,
                    400,
                )
                .await;
                call(
                    port,
                    "POST",
                    "",
                    r#"{"id":"bad","template":"absent"}"#,
                    None,
                    404,
                )
                .await;
                call(port, "POST", "", &"x".repeat(513), None, 413).await;
                assert!(
                    timeout(Duration::from_millis(50), upstream.accept())
                        .await
                        .is_err()
                );
                let mut node = node_http::watch(port, vec![]).await;
                let snapshot = node.expect("snapshot").await;
                assert_eq!(snapshot["relays"]["items"], serde_json::json!([]));
                node.expect("synced").await;
                let created = call(port, "POST", "", new, None, 200).await;
                assert_eq!(created["managed"], true);
                assert_eq!(created["template"], "camera");
                let original = created["revision"].as_str().unwrap();
                let added = node.expect_relay(original, "pending").await;
                assert_eq!(added["job"]["id"], "demo");
                assert_eq!(added["job"]["admitted_at"], 1);
                let (mut peer, _) = upstream.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(peer.read_buf(&mut header).await.unwrap() > 0);
                }
                assert_eq!(
                    call(port, "POST", "", new, None, 200).await["revision"],
                    original
                );
                // The two routes share all public media fields. A controller
                // that lost its POST reply must be able to reconcile by GET.
                call(
                    port,
                    "POST",
                    "",
                    r#"{"id":"demo","template":"alternate"}"#,
                    None,
                    409,
                )
                .await;
                let found = call(port, "GET", "/demo", "", None, 200).await;
                assert_eq!(found["revision"], original);
                assert_eq!(found["template"], "camera");
                assert_eq!(
                    call(port, "GET", "", "", None, 200).await[0]["template"],
                    "camera"
                );
                call(port, "POST", "/demo/stop", "", None, 428).await;
                call(port, "DELETE", "/demo", "", Some("not-a-revision"), 400).await;
                let stopped = call(port, "POST", "/demo/stop", "", Some(original), 200).await;
                assert_eq!(stopped["phase"], "stopped");
                assert_eq!(
                    peer.read_u8().await.unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof
                );
                node.expect_relay(original, "stopped").await;
                let restarted = call(port, "POST", "/demo/start", "", Some(original), 200).await;
                assert_eq!(restarted["template"], "camera");
                let current = restarted["revision"].as_str().unwrap();
                assert_ne!(original, current);
                let replacement = node.expect_relay(current, "pending").await;
                assert_eq!(replacement["job"]["admitted_at"], 2);
                call(port, "DELETE", "/demo", "", Some(original), 412).await;
                call(port, "DELETE", "/demo", "", Some(current), 204).await;
                node.expect_relay(current, "stopped").await;
                assert_eq!(
                    node.expect("relay_removed").await,
                    serde_json::json!({"id":"demo","revision":current,"catalog_revision":3})
                );
                call(port, "DELETE", "/demo", "", Some(current), 404).await;
                assert_eq!(
                    call(port, "GET", "", "", None, 200).await,
                    serde_json::json!([])
                );
            })
            .await
            .unwrap();
            app.run_until(async { Ok(()) }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn relay_status_is_live_and_redacted_even_without_telemetry() {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let jobs = serde_json::json!([
            {"id":"camera","direction":"pull","app":"live","stream":"camera",
             "url":format!("http://{addr}/private-input?token=private-key")},
            {"id":"distribution","direction":"push","app":"live","stream":"camera",
             "url":"rtmp://127.0.0.1:1/live/private-output?token=private-push-key"}
        ]);
        let config = AppConfig::load_with_env(Default::default(), |key| match key {
            "YAM_ACCESS_MODE" => Some("local-development".into()),
            "YAM_RELAY_JOBS" => Some(jobs.to_string().into()),
            "YAM_HTTP_PORT" => Some("0".into()),
            "YAM_RTMP_ENABLE" | "YAM_RTSP_ENABLE" => Some("false".into()),
            _ => None,
        })
        .unwrap();
        use media_events::{EventKind, MediaEvent, relay::JobPhase};
        let mut dispatch = media_event_dispatch::Dispatch::new();
        let (tx, mut inbox) = tokio::sync::mpsc::channel(32);
        let loss = dispatch.register([EventKind::Server, EventKind::Relay], tx);
        let (sender, state) = tokio::sync::oneshot::channel();
        let config = config
            .with_media_events(dispatch.into_reporter())
            .with_state_reader(sender);
        let app = Application::start(config, ObservabilityHub::noop())
            .await
            .unwrap();
        let reader = state.await.unwrap();
        let jobs = reader.relays.as_ref().unwrap();
        assert_eq!(jobs.jobs().value.len(), 2);
        assert_eq!(jobs.jobs().revision.0, 0);
        assert!(!jobs.is_closed());
        let port = app.discovery.borrow().http.port;
        let get = || async {
            let text = request(port, "GET /rest/v1/relays").await;
            assert!(text.starts_with("HTTP/1.1 200"));
            assert!(
                text.to_ascii_lowercase()
                    .contains("cache-control: no-store")
            );
            for private in ["private", "token=", "127.0.0.1", "http://", "rtmp://"] {
                assert!(
                    !text.contains(private),
                    "sensitive data in management response"
                );
            }
            let (_, body) = text.split_once("\r\n\r\n").unwrap();
            serde_json::from_str::<Vec<serde_json::Value>>(body).unwrap()
        };
        timeout(Duration::from_secs(4), async {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                assert!(connection.read_buf(&mut buf).await.unwrap() > 0);
            }
            let initial = get().await;
            assert_eq!(initial.len(), 2);
            assert_eq!(initial[0]["id"], "camera");
            assert_eq!(initial[0]["managed"], false);
            assert_eq!(initial[0].get("template"), Some(&serde_json::Value::Null));
            assert_eq!(initial[0]["direction"], "pull");
            assert_eq!(initial[0]["protocol"], "httpflv");
            assert_eq!(initial[0]["phase"], "connecting");
            assert_eq!(initial[0]["attempts"], 1);
            assert!(initial[0]["session_id"].is_string());
            assert!(initial[0]["publication_id"].is_null());
            assert_eq!(initial[1]["direction"], "push");
            assert_eq!(initial[1]["phase"], "waiting");
            assert_eq!(initial[1]["attempts"], 0);
            connection
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            loop {
                let current = get().await;
                if current[0]["phase"] == "failed" {
                    assert_eq!(current[0]["session_id"], initial[0]["session_id"]);
                    assert_eq!(current[0]["last_error"], "http.status");
                    assert_eq!(current[0]["retries"], 0);
                    assert!(current[0]["retry_in_ms"].is_null());
                    assert_eq!(current[1]["attempts"], 0);
                    break;
                }
                tokio::task::yield_now().await;
            }
            app.run_until(async { Ok(()) }).await.unwrap();
        })
        .await
        .unwrap();

        assert!(jobs.is_closed());
        assert_eq!(reader.server().unwrap().state.value, ServerState::Stopped);
        assert_eq!(
            jobs.watch("camera").unwrap().state().value.phase,
            JobPhase::Failed
        );
        assert_eq!(
            jobs.watch("distribution").unwrap().state().value.phase,
            JobPhase::Stopped
        );
        let mut lifecycle = Vec::new();
        let mut failed = false;
        let mut stopped = false;
        while let Ok(event) = inbox.try_recv() {
            let debug = format!("{event:?}");
            for secret in ["private", "token=", "127.0.0.1", "http://", "rtmp://"] {
                assert!(!debug.contains(secret));
            }
            match &*event {
                MediaEvent::Server(state) => lifecycle.push(state.value),
                MediaEvent::RelayChanged { job, state, .. }
                    if job.id == "camera" && state.phase == JobPhase::Failed =>
                {
                    assert_eq!(state.last_error, Some("http.status"));
                    assert!(state.session_id.is_some());
                    assert!(!failed);
                    failed = true;
                }
                MediaEvent::RelayChanged { job, state, .. }
                    if job.id == "distribution" && state.phase == JobPhase::Stopped =>
                {
                    assert!(state.session_id.is_none());
                    assert!(state.publication.is_none());
                    assert!(!stopped);
                    stopped = true;
                }
                _ => {}
            }
        }
        assert!(stopped && failed);
        assert_eq!(
            lifecycle,
            [
                ServerState::Ready,
                ServerState::Draining,
                ServerState::Stopped
            ]
        );
        assert_eq!(loss.pending(), 0);
    }

    #[tokio::test]
    async fn ephemeral_endpoints_are_ready_and_shutdown_releases_sessions_and_listeners() {
        let hub = ObservabilityHub::with_defaults();
        let mut config = local_config();
        config.moq_server.config.object_relay_port = Some(0);
        let (sender, reader) = tokio::sync::oneshot::channel();
        let app = Application::start(config.with_state_reader(sender), hub)
            .await
            .unwrap();
        let reader = reader.await.unwrap();
        let state = app.discovery.subscribe();
        let actual = state.borrow().clone();
        let port = actual.http.port;
        // No sleep or readiness polling. A missing stream proves the WHEP handler ran.
        let answer = request(port, "POST /webrtc/v1/whep/live/missing").await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        let response = request(port, "GET /rest/v1/server-info").await;
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        let info: ServerProtocolsInfo = serde_json::from_str(body).unwrap();
        assert_eq!(info.http.port, port);
        assert!(!info.moq.cert_sha256_hashes.is_empty());
        for endpoint in [info.http, info.rtsp, info.rtmp, info.webrtc_udp] {
            assert!(endpoint.enabled && endpoint.port > 0);
        }
        assert!(info.moq.enabled && info.moq.port > 0);
        let relay_port = info.moq.object_relay_port.unwrap();
        assert_ne!(relay_port, 0);
        assert_ne!(relay_port, info.moq.port);
        assert_eq!(actual.moq.object_relay_port, Some(relay_port));
        assert!(
            reader
                .server()
                .unwrap()
                .listeners
                .iter()
                .any(
                    |entry| entry.protocol == media_events::ListenerProtocol::MoqObjectRelayUdp
                        && entry.port.get() == relay_port
                )
        );
        node_http::assert_moq_listeners(port, info.moq.port, relay_port).await;
        let response = request(port, "GET /rest/v1/moq-endpoint").await;
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        let public: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(public["port"], info.moq.port);
        assert!(public.get("object_relay_port").is_none());
        assert!(
            UdpSocket::bind((LOCAL, info.webrtc_udp.port))
                .await
                .is_err()
        );
        assert!(UdpSocket::bind((LOCAL, info.moq.port)).await.is_err());
        assert!(UdpSocket::bind((LOCAL, relay_port)).await.is_err());

        let mut rtmp = TcpStream::connect((LOCAL, info.rtmp.port)).await.unwrap();
        let mut rtsp = TcpStream::connect((LOCAL, info.rtsp.port)).await.unwrap();
        let mut sse = TcpStream::connect((LOCAL, port)).await.unwrap();
        sse.write_all(b"GET /rest/v1/events/stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0; 12];
        timeout(Duration::from_secs(3), sse.read_exact(&mut first))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&first, b"HTTP/1.1 200");
        timeout(Duration::from_secs(3), app.run_until(async { Ok(()) }))
            .await
            .unwrap()
            .unwrap();
        assert!(!state.borrow().webrtc_udp.enabled);
        assert!(!state.borrow().http.enabled);
        assert_eq!(state.borrow().moq.object_relay_port, None);
        assert!(reader.server().unwrap().listeners.is_empty());

        for conn in [&mut rtmp, &mut rtsp, &mut sse] {
            let result = timeout(Duration::from_secs(1), conn.read_to_end(&mut Vec::new()))
                .await
                .unwrap();
            assert!(result.is_ok() || result.unwrap_err().kind() == io::ErrorKind::ConnectionReset);
        }
        for port in [port, info.rtmp.port, info.rtsp.port] {
            TcpListener::bind((LOCAL, port)).await.unwrap();
        }
        for port in [info.webrtc_udp.port, info.moq.port, relay_port] {
            UdpSocket::bind((LOCAL, port)).await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_bind_rolls_back_previously_prepared_listeners() {
        let reserved = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let mut config = local_config();
        config
            .http_server
            .config
            .set_port(reserved.local_addr().unwrap().port());
        let first = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let rtmp_port = first.local_addr().unwrap().port();
        config.rtmp_server.config.set_port(rtmp_port);
        drop(first);
        let result = Application::start(config, ObservabilityHub::noop()).await;
        let error = result.err().expect("occupied HTTP port must fail");
        assert!(matches!(error, AppError::Service { name: "HTTP", .. }));
        let io = yams_diagnostics::find_source::<io::Error>(&error).unwrap();
        assert_eq!(io.kind(), io::ErrorKind::AddrInUse);
        let message = error.public_message();
        for token in ["io.address_in_use", "service=HTTP", "stage=bind", "lib.rs"] {
            assert!(message.contains(token), "{message}");
        }
        TcpListener::bind((LOCAL, rtmp_port)).await.unwrap();
    }

    #[tokio::test]
    async fn failed_webrtc_preparation_releases_moq_and_tcp_endpoints() {
        let occupied = UdpSocket::bind((LOCAL, 0)).await.unwrap();
        let moq = UdpSocket::bind((LOCAL, 0)).await.unwrap();
        let relay = UdpSocket::bind((LOCAL, 0)).await.unwrap();
        let http = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let moq_addr = moq.local_addr().unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let http_addr = http.local_addr().unwrap();
        let mut config = local_config();
        config.webrtc_server.config.port = occupied.local_addr().unwrap().port();
        config.moq_server.config.port = moq_addr.port();
        config.moq_server.config.object_relay_port = Some(relay_addr.port());
        config.http_server.config = http_addr;
        drop((moq, relay, http));

        assert!(matches!(
            Application::start(config, ObservabilityHub::noop()).await,
            Err(AppError::Service { name: "WebRTC", .. })
        ));
        UdpSocket::bind(moq_addr).await.unwrap();
        UdpSocket::bind(relay_addr).await.unwrap();
        TcpListener::bind(http_addr).await.unwrap();
    }

    #[tokio::test]
    async fn service_exit_stops_other_listeners_and_clears_discovery() {
        let mut dispatch = media_event_dispatch::Dispatch::new();
        let (tx, mut inbox) = tokio::sync::mpsc::channel(3);
        let loss = dispatch.register([media_events::EventKind::Server], tx);
        let (sender, snapshot) = tokio::sync::oneshot::channel();
        let config = local_config()
            .with_media_events(dispatch.into_reporter())
            .with_state_reader(sender);
        let mut app = Application::start(config, ObservabilityHub::noop())
            .await
            .unwrap();
        let state = app.discovery.subscribe();
        let port = state.borrow().http.port;
        app.protocols.spawn(async { Ok("test service") });
        let result = timeout(
            Duration::from_secs(3),
            app.run_until(std::future::pending()),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(AppError::UnexpectedExit("test service"))
        ));
        assert!(!state.borrow().rtmp.enabled);
        let failed = snapshot.await.unwrap().server().unwrap();
        assert_eq!(failed.state.value, ServerState::Failed);
        assert_eq!(failed.state.revision.0, 3);
        assert!(failed.listeners.is_empty());
        for (index, state) in [
            ServerState::Ready,
            ServerState::Draining,
            ServerState::Failed,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                *inbox.try_recv().unwrap(),
                media_events::MediaEvent::Server(media_events::Versioned {
                    revision: media_events::StateRevision(index as u64 + 1),
                    value: state
                })
            );
        }
        assert_eq!(loss.pending(), 0);
        TcpListener::bind((LOCAL, port)).await.unwrap();
    }

    #[tokio::test]
    async fn dropping_prepared_server_closes_its_signaling() {
        let center = StreamCenter::new();
        let tx = center.handle();
        let build = || {
            webrtc_server::server::WebRtcServer::new(
                webrtc_server::config::WebRtcServerConfig {
                    address: "127.0.0.1".parse().unwrap(),
                    candidate_ips: "127.0.0.1".parse().unwrap(),
                    port: 0,
                    ..Default::default()
                },
                tx.clone(),
            )
        };
        let prepared = build().prepare().await.unwrap();
        let signaling = prepared.signaling();
        assert!(!signaling.is_closed());
        drop(prepared);
        assert!(signaling.is_closed());
    }
}
